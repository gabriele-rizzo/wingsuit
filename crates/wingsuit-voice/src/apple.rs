//! From samples to timed speech events: Apple's built-in recognizer (macOS).
//!
//! Unlike Parakeet, the recognizer streams: audio is fed as it arrives and
//! partial transcripts come back on their own, so ending a turn only waits for
//! the last bit of audio to be decoded.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use wingsuit_macos::speech::{self, Recognizer, Session};

use crate::vad::{Edge, EnergyVad};
use crate::{MAX_SPEECH, Mode, PipelineConfig, SAMPLE_RATE, VoiceEvent};

/// Words the recognizer should expect (the wake phrase).
const HINTS: &[&str] = &["Wingsuit", "Hey Wingsuit"];
/// Longest wait for the final transcript after the audio ends.
const FINAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Last ~0.4 s before speech was detected, so the first syllable isn't lost.
const PREROLL: usize = (SAMPLE_RATE as usize) * 2 / 5;
/// Loudest sample (-40 dBFS) below which a turn held no speech: the
/// recognizer makes up words for near-silence ("No" from a silent
/// push-to-talk turn), so it isn't asked.
const QUIET_PEAK: f32 = 0.01;

pub struct Pipeline {
    config: PipelineConfig,
    recognizer: Recognizer,
    vad: Option<EnergyVad>,
    session: Option<Session>,
    preroll: VecDeque<f32>,
    /// Samples in the current utterance.
    heard: usize,
    /// Its loudest sample.
    peak: f32,
    last_partial: Instant,
}

impl Pipeline {
    pub fn new(config: PipelineConfig) -> Result<Self> {
        speech::authorize()?;
        let recognizer = Recognizer::new(config.language.as_deref(), HINTS)?;
        let vad = (config.mode == Mode::Vad).then(|| EnergyVad::new(config.min_silence));
        // Warm up (the first request loads the on-device model) and fail now,
        // not on every utterance, if recognition can't work.
        recognizer.check()?;
        Ok(Self { config, recognizer, vad, session: None, preroll: VecDeque::with_capacity(PREROLL), heard: 0, peak: 0.0, last_partial: Instant::now() })
    }

    /// The recognizer's language, e.g. "en-US".
    pub fn language(&self) -> String {
        self.recognizer.language()
    }

    /// Feed 16 kHz mono samples; returns any events they produced.
    pub fn push(&mut self, samples: &[f32]) -> Vec<VoiceEvent> {
        let mut events = Vec::new();
        match &mut self.vad {
            None => {
                // Push-to-talk: everything fed belongs to the utterance.
                if self.session.is_none() {
                    self.begin(&mut events);
                }
                self.feed(samples);
            }
            Some(vad) => {
                let edges = vad.push(samples);
                if self.session.is_some() {
                    self.feed(samples);
                } else {
                    for &s in samples {
                        if self.preroll.len() == PREROLL {
                            self.preroll.pop_front();
                        }
                        self.preroll.push_back(s);
                    }
                }
                for edge in edges {
                    match edge {
                        Edge::Start if self.session.is_none() => {
                            self.begin(&mut events);
                            let pre: Vec<f32> = self.preroll.drain(..).collect();
                            self.feed(&pre);
                        }
                        Edge::End if self.session.is_some() => {
                            // The VAD ends an utterance after this much quiet.
                            events.extend(self.finish(self.config.min_silence));
                            return events;
                        }
                        _ => {}
                    }
                }
                let too_long = self.heard as f32 / SAMPLE_RATE as f32 >= MAX_SPEECH.as_secs_f32();
                if self.session.is_some() && too_long {
                    if let Some(vad) = &mut self.vad {
                        vad.force_end();
                    }
                    events.extend(self.finish(Duration::ZERO));
                    return events;
                }
            }
        }
        let every = self.config.partial_every;
        if !every.is_zero()
            && self.last_partial.elapsed() >= every
            && let Some(text) = self.session.as_mut().and_then(Session::partial)
        {
            self.last_partial = Instant::now();
            events.push(VoiceEvent::Partial { text, at: self.last_partial, decode: Duration::ZERO, pausing: false });
        }
        events
    }

    /// Parakeet only (its partials re-transcribe the utterance); Apple's
    /// recognizer streams, so partials cost nothing extra.
    pub fn set_partial_window(&mut self, _window: Option<Duration>) {}

    /// Parakeet only, like [`Self::set_partial_window`]: the streaming
    /// recognizer has already decoded the audio when the utterance ends.
    pub fn set_wake_check(&mut self, _check: Option<fn(&str) -> bool>) {}

    /// Forget the utterance in progress (after skipping audio the pipeline
    /// fell behind on).
    pub fn reset(&mut self) {
        self.session = None;
        self.heard = 0;
        self.preroll.clear();
        if let Some(vad) = &mut self.vad {
            vad.force_end();
        }
    }

    /// End the turn now (push-to-talk released). Returns the final transcript.
    pub fn end_turn(&mut self) -> Option<VoiceEvent> {
        if self.heard == 0 {
            self.session = None;
            return None;
        }
        self.finish(Duration::ZERO)
    }

    fn begin(&mut self, events: &mut Vec<VoiceEvent>) {
        self.session = Some(self.recognizer.start());
        self.heard = 0;
        self.peak = 0.0;
        self.last_partial = Instant::now();
        events.push(VoiceEvent::SpeechStart { at: Instant::now() });
    }

    fn feed(&mut self, samples: &[f32]) {
        if let Some(s) = &self.session {
            s.feed(samples);
            self.heard += samples.len();
            self.peak = samples.iter().fold(self.peak, |m, s| m.max(s.abs()));
        }
    }

    /// `quiet`: how long ago speech ended.
    fn finish(&mut self, quiet: Duration) -> Option<VoiceEvent> {
        let speech_end = Instant::now().checked_sub(quiet).unwrap_or_else(Instant::now);
        let session = self.session.take()?;
        let audio = Duration::from_secs_f32(self.heard as f32 / SAMPLE_RATE as f32);
        self.heard = 0;
        let t = Instant::now();
        let text = if self.peak < QUIET_PEAK {
            // Dropping the session cancels it.
            drop(session);
            String::new()
        } else {
            session.finish(FINAL_TIMEOUT).unwrap_or_else(|e| {
                eprintln!("{e}");
                String::new()
            })
        };
        Some(VoiceEvent::Final { text, at: Instant::now(), decode: t.elapsed(), audio, speech_end })
    }
}