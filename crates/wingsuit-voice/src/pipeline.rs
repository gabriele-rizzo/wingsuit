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
}

const PREROLL: usize = (SAMPLE_RATE as usize) * 2 / 5;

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
        if self.in_speech && every > 0 && self.utterance.len() >= self.next_partial_at.max(every) {
            // Each partial re-transcribes the utterance from its start, so the
            // cost grows with its length: a video talking on without pauses
            // made decoding fall behind the microphone by minutes.
            let audio = match self.partial_window {
                Some(w) if self.utterance.len() > w => {
                    // Nothing new in the window since the last partial.
                    if self.next_partial_at > w {
                        return events;
                    }
                    &self.utterance[..w]
                }
                _ => &self.utterance[..],
            };
            let (text, decode) = self.transcriber.transcribe(audio);
            // Pace: wait at least twice as long as decoding took.
            let paced = (decode.as_secs_f32() * 2.0 * SAMPLE_RATE as f32) as usize;
            self.next_partial_at = self.utterance.len() + every.max(paced);
            if !text.is_empty() {
                events.push(VoiceEvent::Partial { text, at: Instant::now(), decode });
            }
        }
        events
    }

    /// Partials transcribe only the first `window` of an utterance (`None`:
    /// all of it). Enough to spot the wake phrase, which has to come first,
    /// at a fixed cost however long a video talks.
    pub fn set_partial_window(&mut self, window: Option<Duration>) {
        self.partial_window = window.map(|w| (w.as_secs_f32() * SAMPLE_RATE as f32) as usize);
    }

    /// Forget the utterance in progress and the VAD's state (after skipping
    /// audio the pipeline fell behind on).
    pub fn reset(&mut self) {
        self.in_speech = false;
        self.next_partial_at = 0;
        self.utterance.clear();
        self.preroll.clear();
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
        self.in_speech = false;
        self.next_partial_at = 0;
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
