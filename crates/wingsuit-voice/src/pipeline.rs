//! From samples to timed speech events: Parakeet + Silero VAD (Windows/Linux).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig, SileroVadModelConfig, VadModelConfig, VoiceActivityDetector,
};

use crate::{MAX_SPEECH, Mode, PipelineConfig, SAMPLE_RATE, VoiceEvent, models};

/// Parakeet speech-to-text.
pub struct Transcriber {
    recognizer: OfflineRecognizer,
}

impl Transcriber {
    pub fn new(paths: &models::ModelPaths, threads: i32) -> Result<Self> {
        let s = |p: &std::path::Path| Some(p.to_string_lossy().into_owned());
        let mut config = OfflineRecognizerConfig::default();
        config.model_config.transducer = OfflineTransducerModelConfig {
            encoder: s(&paths.encoder),
            decoder: s(&paths.decoder),
            joiner: s(&paths.joiner),
        };
        config.model_config.tokens = s(&paths.tokens);
        config.model_config.num_threads = threads;
        config.model_config.provider = Some("cpu".into());
        let recognizer = OfflineRecognizer::create(&config).context("loading Parakeet (run `wingsuit voice setup`?)")?;
        Ok(Self { recognizer })
    }

    /// Transcribe 16 kHz mono samples. Returns the text and how long decoding took.
    pub fn transcribe(&self, samples: &[f32]) -> (String, Duration) {
        let t = Instant::now();
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE, samples);
        self.recognizer.decode(&stream);
        let text = stream.get_result().map(|r| r.text.trim().to_string()).unwrap_or_default();
        (text, t.elapsed())
    }
}

/// Live partials of a long utterance only transcribe its last this-many
/// seconds, so their cost stays flat however long someone talks (each used
/// to re-decode the whole utterance and fell minutes behind on a video).
/// Shorter utterances, nearly every command, are decoded whole. The final
/// transcript always is. (Committing words from token timestamps and decoding
/// only the rest was tried: the cuts drifted and words came out twice or not
/// at all.)
const PARTIAL_SPAN: f32 = 4.5;

/// The last `span` of a transcript of trailing audio: its first word may be
/// cut in half, so it goes, and "…" says there is more before.
fn tail_text(text: &str) -> String {
    match text.split_once(' ') {
        Some((_, rest)) if !rest.trim().is_empty() => format!("…{}", rest.trim()),
        _ => text.to_string(),
    }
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
    /// The next partial is due once the utterance is this long (samples).
    next_partial_at: usize,
    /// Partials only transcribe this much of the start (samples).
    partial_window: Option<usize>,
    /// The speaker has been quiet for [`PAUSE`] mid-utterance (maybe the end).
    paused: bool,
    /// Recent loudness while talking (RMS), and quiet samples in a row.
    loud: f32,
    quiet: usize,
    /// The utterance's length when its last loud audio was added (samples).
    last_loud: usize,
    /// The latest partial taken while paused that covered the whole
    /// utterance, and the utterance's length then: the final transcript if
    /// nothing loud came after it (see [`reusable_partial`]).
    pause_partial: Option<(String, usize)>,
    /// Whether a transcript contains the wake phrase. Set, and with a partial
    /// window: the final transcript of speech nobody addressed is decoded only
    /// for that window, and in full only if its start says the wake phrase.
    wake_check: Option<fn(&str) -> bool>,
}

/// This much quiet in an utterance counts as a pause: longer than the gaps
/// between words, shorter than the VAD's end of utterance. (Silero's own
/// state stays "speech" until the utterance ends, so loudness decides.)
const PAUSE: f32 = 0.3;

const PREROLL: usize = (SAMPLE_RATE as usize) * 2 / 5;

/// A partial taken as the speaker paused can stand in for the final
/// transcript if it decoded the whole utterance and nothing loud came after
/// it: decoding the same words plus silence again only adds latency (about
/// 55 ms per second of speech).
fn reusable_partial(partial: Option<&(String, usize)>, last_loud: usize) -> Option<&str> {
    match partial {
        Some((text, len)) if !text.is_empty() && last_loud <= *len => Some(text),
        _ => None,
    }
}

impl Pipeline {
    pub fn new(config: PipelineConfig) -> Result<Self> {
        let paths = models::paths();
        if !paths.installed() {
            bail!("speech models missing: run `wingsuit voice setup` first");
        }
        let transcriber = Transcriber::new(&paths, config.threads)?;
        let vad = match config.mode {
            Mode::Vad => {
                let vad_config = VadModelConfig {
                    silero_vad: SileroVadModelConfig {
                        model: Some(paths.vad.to_string_lossy().into_owned()),
                        threshold: 0.5,
                        min_silence_duration: config.min_silence.as_secs_f32(),
                        min_speech_duration: 0.15,
                        window_size: 512,
                        max_speech_duration: MAX_SPEECH.as_secs_f32(),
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
            next_partial_at: 0,
            partial_window: None,
            paused: false,
            loud: 0.02,
            quiet: 0,
            last_loud: 0,
            pause_partial: None,
            wake_check: None,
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
                    self.next_partial_at = 0;
                    self.last_loud = 0;
                    self.pause_partial = None;
                    events.push(VoiceEvent::SpeechStart { at: Instant::now() });
                }
                // The speaker just went quiet: a partial right away, marked, so
                // the agent can start on a complete-sounding instruction before
                // the silence is long enough to end the utterance.
                let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt();
                let loud = rms > (self.loud * 0.35).max(0.006);
                if loud {
                    self.loud = self.loud * 0.9 + rms * 0.1;
                    self.quiet = 0;
                    self.paused = false;
                } else {
                    self.quiet += samples.len();
                }
                let pause_started = self.in_speech && !self.paused && self.quiet as f32 >= PAUSE * SAMPLE_RATE as f32;
                if pause_started {
                    self.paused = true;
                    self.next_partial_at = 0;
                }
                if self.in_speech {
                    self.utterance.extend_from_slice(samples);
                    if loud {
                        self.last_loud = self.utterance.len();
                    }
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
        // Quiet since a partial that heard it all: another would decode the
        // same words plus silence, and delay the final it already is.
        if reusable_partial(self.pause_partial.as_ref(), self.last_loud).is_some() {
            return events;
        }
        if self.in_speech && every > 0 && (self.utterance.len() >= self.next_partial_at.max(every) || (self.paused && self.next_partial_at == 0)) {
            // Each partial re-transcribes the utterance from its start, so the
            // cost grows with its length: a video talking on without pauses
            // made decoding fall behind the microphone by minutes.
            let (text, decode, whole) = match self.partial_window {
                Some(w) => {
                    // Only listening for the wake phrase: the start is enough.
                    if self.utterance.len() > w && self.next_partial_at > w {
                        return events;
                    }
                    let (text, decode) = self.transcriber.transcribe(&self.utterance[..self.utterance.len().min(w)]);
                    (text, decode, self.utterance.len() <= w)
                }
                None => self.stream_partial(),
            };
            if self.paused && whole {
                self.pause_partial = Some((text.clone(), self.utterance.len()));
            }
            // Pace: wait at least twice as long as decoding took.
            let paced = (decode.as_secs_f32() * 2.0 * SAMPLE_RATE as f32) as usize;
            self.next_partial_at = self.utterance.len() + every.max(paced);
            if !text.is_empty() {
                events.push(VoiceEvent::Partial { text, at: Instant::now(), decode, pausing: self.paused });
            }
        }
        events
    }

    /// Live partial: the whole utterance while it's short, else its last
    /// [`PARTIAL_SPAN`] seconds. Also says whether it was the whole.
    fn stream_partial(&mut self) -> (String, Duration, bool) {
        let span = (PARTIAL_SPAN * SAMPLE_RATE as f32) as usize;
        if self.utterance.len() <= span {
            let (text, d) = self.transcriber.transcribe(&self.utterance);
            return (text, d, true);
        }
        let (text, d) = self.transcriber.transcribe(&self.utterance[self.utterance.len() - span..]);
        (tail_text(&text), d, false)
    }

    /// Partials transcribe only the first `window` of an utterance (`None`:
    /// all of it). Enough to spot the wake phrase, which has to come first,
    /// at a fixed cost however long a video talks.
    pub fn set_partial_window(&mut self, window: Option<Duration>) {
        self.partial_window = window.map(|w| (w.as_secs_f32() * SAMPLE_RATE as f32) as usize);
    }

    /// Parakeet takes no contextual phrases: nothing to collect for it.
    pub fn wants_vocabulary(&self) -> bool {
        false
    }

    /// Names to favour (macOS's recognizer): Parakeet ignores them.
    pub fn set_vocabulary(&mut self, _words: &[String]) {}

    /// With a partial window set, the final transcript too only decodes the
    /// window, unless `check` finds the wake phrase in it: background talk
    /// (up to 45 s a segment) used to get a full decode nobody needed, and
    /// the pipeline fell seconds behind the microphone. `None`: always all.
    pub fn set_wake_check(&mut self, check: Option<fn(&str) -> bool>) {
        self.wake_check = check;
    }

    /// Forget the utterance in progress and the VAD's state (after skipping
    /// audio the pipeline fell behind on).
    pub fn reset(&mut self) {
        self.in_speech = false;
        self.next_partial_at = 0;
        self.utterance.clear();
        self.preroll.clear();
        self.last_loud = 0;
        self.pause_partial = None;
        if let Some(vad) = &self.vad {
            vad.reset();
        }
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
        // Speech ended at the last loud audio (VAD: the quiet since then is
        // the silence that ended the utterance), or now (push-to-talk).
        let quiet = if self.vad.is_some() { Duration::from_secs_f32(self.quiet as f32 / SAMPLE_RATE as f32) } else { Duration::ZERO };
        let speech_end = Instant::now().checked_sub(quiet).unwrap_or_else(Instant::now);
        let reuse = reusable_partial(self.pause_partial.as_ref(), self.last_loud).map(str::to_string);
        self.in_speech = false;
        self.next_partial_at = 0;
        self.utterance.clear();
        self.last_loud = 0;
        self.pause_partial = None;
        let (text, decode) = match (reuse, self.partial_window, self.wake_check) {
            (Some(text), ..) => (text, Duration::ZERO),
            (None, Some(w), Some(check)) if audio.len() > w => {
                let (head, d) = self.transcriber.transcribe(&audio[..w]);
                if check(&head) {
                    let (all, d2) = self.transcriber.transcribe(audio);
                    (all, d + d2)
                } else {
                    (head, d)
                }
            }
            _ => self.transcriber.transcribe(audio),
        };
        VoiceEvent::Final {
            text,
            at: Instant::now(),
            decode,
            audio: Duration::from_secs_f32(audio.len() as f32 / SAMPLE_RATE as f32),
            speech_end,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tail_drops_its_cut_first_word() {
        assert_eq!(tail_text("ect the square above it"), "…the square above it");
        assert_eq!(tail_text("above"), "above");
        assert_eq!(tail_text("word "), "word ");
    }

    #[test]
    fn a_pausing_partial_is_the_final_only_if_nothing_loud_came_after() {
        let p = ("Open the settings.".to_string(), 32_000);
        assert_eq!(reusable_partial(Some(&p), 30_000), Some("Open the settings."));
        assert_eq!(reusable_partial(Some(&p), 32_000), Some("Open the settings."));
        // A word after the pause: decode again.
        assert_eq!(reusable_partial(Some(&p), 32_320), None);
        assert_eq!(reusable_partial(None, 0), None);
        // An empty partial (noise) says nothing.
        assert_eq!(reusable_partial(Some(&(String::new(), 32_000)), 0), None);
    }
}
