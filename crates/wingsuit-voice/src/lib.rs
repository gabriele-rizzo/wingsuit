//! Voice input for Wingsuit, fully on-device.
//!
//! - Windows/Linux: NVIDIA Parakeet TDT 0.6B v3 (25 European languages, detected
//!   automatically, int8, ~490 MB) and Silero VAD through sherpa-onnx
//!   (statically linked). [`models`] downloads them on first use.
//! - macOS: Apple's built-in recognizer (Speech framework, on-device only) and
//!   an energy-based voice activity detector. Nothing to download; the
//!   language is picked with [`PipelineConfig::language`] (default: the
//!   system language).
//! - [`Pipeline`]: turns a stream of 16 kHz samples into timed events: speech
//!   start, partial transcripts while you talk, and a final transcript when you
//!   stop (VAD) or release push-to-talk.
//! - [`mic`]: microphone capture resampled to 16 kHz mono.
//!
//! No audio ever leaves the machine.

pub mod mic;
#[cfg(not(target_os = "macos"))]
pub mod models;
#[cfg(not(target_os = "macos"))]
mod pipeline;
#[cfg(target_os = "macos")]
mod apple;
#[cfg(any(target_os = "macos", test))]
mod pick;
#[cfg(any(target_os = "macos", test))]
mod resample;
#[cfg(any(target_os = "macos", test))]
mod vad;

#[cfg(target_os = "macos")]
pub use apple::Pipeline;
#[cfg(not(target_os = "macos"))]
pub use pipeline::{Pipeline, Transcriber};

use std::time::{Duration, Instant};

pub const SAMPLE_RATE: i32 = 16_000;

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
    /// Partial transcripts at most this often (0 = no partials).
    pub partial_every: Duration,
    /// Silence that ends an utterance in VAD mode.
    pub min_silence: Duration,
    /// Decoder threads (Parakeet).
    pub threads: i32,
    /// Speech language as a BCP 47 tag or bare language ("it-IT", "it").
    /// macOS: `None` = the system language. Parakeet detects the language
    /// itself and ignores this.
    pub language: Option<String>,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Vad,
            partial_every: Duration::from_millis(500),
            min_silence: Duration::from_millis(300),
            threads: 4,
            language: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    SpeechStart { at: Instant },
    /// `pausing`: the speaker just went quiet (the utterance may be over;
    /// the final transcript follows if the silence lasts).
    Partial { text: String, at: Instant, decode: Duration, pausing: bool },
    /// `speech_end`: when the speaker stopped (the last loud audio; with
    /// push-to-talk, the end of the turn), before the silence that ended the
    /// utterance and the decode.
    Final { text: String, at: Instant, decode: Duration, audio: Duration, speech_end: Instant },
}

/// Longest utterance in VAD mode before it's cut and transcribed.
pub(crate) const MAX_SPEECH: Duration = Duration::from_secs(45);

/// Whether speech-to-text can run without setup: models downloaded
/// (Windows/Linux) or the speech recognition permission granted (macOS).
pub fn ready() -> bool {
    #[cfg(target_os = "macos")]
    return wingsuit_macos::speech::authorized();
    #[cfg(not(target_os = "macos"))]
    return models::paths().installed();
}

/// Resample a whole clip to 16 kHz.
pub fn resample(samples: &[f32], from_rate: u32) -> Vec<f32> {
    if from_rate as i32 == SAMPLE_RATE {
        return samples.to_vec();
    }
    match Resampler::new(from_rate) {
        Some(mut r) => r.process(samples, true),
        None => samples.to_vec(),
    }
}

/// Streaming resampler to 16 kHz: sherpa-onnx's where it's linked, a small
/// built-in one on macOS.
pub(crate) struct Resampler {
    #[cfg(not(target_os = "macos"))]
    inner: sherpa_onnx::LinearResampler,
    #[cfg(target_os = "macos")]
    inner: resample::Resampler,
}

impl Resampler {
    pub(crate) fn new(from_rate: u32) -> Option<Self> {
        #[cfg(not(target_os = "macos"))]
        return sherpa_onnx::LinearResampler::create(from_rate as i32, SAMPLE_RATE).map(|inner| Self { inner });
        #[cfg(target_os = "macos")]
        return resample::Resampler::new(from_rate, SAMPLE_RATE as u32).map(|inner| Self { inner });
    }

    pub(crate) fn process(&mut self, samples: &[f32], last: bool) -> Vec<f32> {
        self.inner.resample(samples, last)
    }
}