//! Voice input for Wingsuit, fully on-device.
//!
//! - [`models`]: downloads NVIDIA Parakeet TDT 0.6B v3 (25 European languages,
//!   int8, ~490 MB) and Silero VAD on first use.
//! - [`Transcriber`]: speech-to-text with Parakeet through sherpa-onnx (statically
//!   linked, no extra DLLs).
//! - [`Pipeline`]: turns a stream of 16 kHz samples into timed events: speech
//!   start, partial transcripts while you talk, and a final transcript when you
//!   stop (VAD) or release push-to-talk.
//! - [`mic`]: microphone capture resampled to 16 kHz mono.
//!
//! No audio ever leaves the machine.

pub mod mic;
pub mod models;
mod pipeline;

pub use pipeline::{Mode, Pipeline, PipelineConfig, VoiceEvent};

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig};

pub const SAMPLE_RATE: i32 = 16_000;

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
