//! From samples to timed speech events.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sherpa_onnx::{SileroVadModelConfig, VadModelConfig, VoiceActivityDetector};

use crate::{SAMPLE_RATE, Transcriber, models::ModelPaths};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Voice activity detection decides when you start and stop.
    Vad,
    /// Push-to-talk: the caller says when the turn ends (key released).
    PushToTalk,
}

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub mode: Mode,
    /// Re-transcribe the in-progress utterance this often (0 = no partials).
    pub partial_every: Duration,
    /// Silence that ends an utterance in VAD mode.
    pub min_silence: Duration,
    pub threads: i32,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self { mode: Mode::Vad, partial_every: Duration::from_millis(500), min_silence: Duration::from_millis(300), threads: 4 }
    }
}

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    SpeechStart { at: Instant },
    Partial { text: String, at: Instant, decode: Duration },
    Final { text: String, at: Instant, decode: Duration, audio: Duration },
}

pub struct Pipeline {
    config: PipelineConfig,
    transcriber: Transcriber,
    vad: Option<VoiceActivityDetector>,
    /// Audio of the current utterance.
    utterance: Vec<f32>,
    /// Last ~0.4 s before speech was detected, so the first syllable isn't lost.
    preroll: VecDeque<f32>,
    in_speech: bool,
    samples_at_last_partial: usize,
}

const PREROLL: usize = (SAMPLE_RATE as usize) * 2 / 5;

impl Pipeline {
    pub fn new(paths: &ModelPaths, config: PipelineConfig) -> Result<Self> {
        let transcriber = Transcriber::new(paths, config.threads)?;
        let vad = match config.mode {
            Mode::Vad => {
                let vad_config = VadModelConfig {
                    silero_vad: SileroVadModelConfig {
                        model: Some(paths.vad.to_string_lossy().into_owned()),
                        threshold: 0.5,
                        min_silence_duration: config.min_silence.as_secs_f32(),
                        min_speech_duration: 0.15,
                        window_size: 512,
                        max_speech_duration: 20.0,
                    },
                    sample_rate: SAMPLE_RATE,
                    num_threads: 1,
                    ..Default::default()
                };
                Some(VoiceActivityDetector::create(&vad_config, 30.0).context("loading Silero VAD")?)
            }
            Mode::PushToTalk => None,
        };
        let mut p = Self {
            config,
            transcriber,
            vad,
            utterance: Vec::new(),
            preroll: VecDeque::with_capacity(PREROLL),
            in_speech: false,
            samples_at_last_partial: 0,
        };
        // Warm up: the first decode is much slower (allocations, caches).
        let _ = p.transcriber.transcribe(&vec![0.0; SAMPLE_RATE as usize / 2]);
        p.utterance.clear();
        Ok(p)
    }

    pub fn transcriber(&self) -> &Transcriber {
        &self.transcriber
    }

    /// Feed 16 kHz mono samples; returns any events they produced.
    pub fn push(&mut self, samples: &[f32]) -> Vec<VoiceEvent> {
        let mut events = Vec::new();
        match &self.vad {
            None => {
                // Push-to-talk: everything fed belongs to the utterance.
                if !self.in_speech {
                    self.in_speech = true;
                    events.push(VoiceEvent::SpeechStart { at: Instant::now() });
                }
                self.utterance.extend_from_slice(samples);
            }
            Some(vad) => {
                vad.accept_waveform(samples);
                if !self.in_speech && vad.detected() {
                    self.in_speech = true;
                    self.utterance.clear();
                    self.utterance.extend(self.preroll.drain(..));
                    self.samples_at_last_partial = 0;
                    events.push(VoiceEvent::SpeechStart { at: Instant::now() });
                }
                if self.in_speech {
                    self.utterance.extend_from_slice(samples);
                } else {
                    for &s in samples {
                        if self.preroll.len() == PREROLL {
                            self.preroll.pop_front();
                        }
                        self.preroll.push_back(s);
                    }
                }
                // The VAD hands back a finished segment once it has heard min_silence.
                if let Some(segment) = vad.front() {
                    let audio: Vec<f32> = segment.samples().to_vec();
                    vad.pop();
                    if self.in_speech {
                        events.push(self.finish(&audio));
                    }
                    return events;
                }
            }
        }
        let every = (self.config.partial_every.as_secs_f32() * SAMPLE_RATE as f32) as usize;
        if self.in_speech && every > 0 && self.utterance.len() >= self.samples_at_last_partial + every {
            self.samples_at_last_partial = self.utterance.len();
            let (text, decode) = self.transcriber.transcribe(&self.utterance);
            if !text.is_empty() {
                events.push(VoiceEvent::Partial { text, at: Instant::now(), decode });
            }
        }
        events
    }

    /// End the turn now (push-to-talk released). Returns the final transcript.
    pub fn end_turn(&mut self) -> Option<VoiceEvent> {
        if !self.in_speech || self.utterance.is_empty() {
            return None;
        }
        let audio = std::mem::take(&mut self.utterance);
        Some(self.finish(&audio))
    }

    fn finish(&mut self, audio: &[f32]) -> VoiceEvent {
        self.in_speech = false;
        self.samples_at_last_partial = 0;
        self.utterance.clear();
        let (text, decode) = self.transcriber.transcribe(audio);
        VoiceEvent::Final {
            text,
            at: Instant::now(),
            decode,
            audio: Duration::from_secs_f32(audio.len() as f32 / SAMPLE_RATE as f32),
        }
    }
}
