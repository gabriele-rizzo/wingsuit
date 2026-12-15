//! Microphone capture: default input device, mixed to mono, resampled to 16 kHz.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use sherpa_onnx::LinearResampler;

use crate::SAMPLE_RATE;

/// A running microphone. Samples arrive on `rx`; dropping it stops capture.
pub struct Mic {
    _stream: cpal::Stream,
    pub rx: Receiver<Vec<f32>>,
    pub device: String,
    pub native_rate: u32,
    glitches: Arc<AtomicUsize>,
}

impl Mic {
    /// Buffer underruns/overruns reported by the audio driver. Usually one at
    /// startup on USB mics; harmless unless it keeps climbing.
    pub fn glitches(&self) -> usize {
        self.glitches.load(Ordering::Relaxed)
    }
}

pub fn start() -> Result<Mic> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or_else(|| anyhow!("no microphone found"))?;
    let name = device.description().map(|d| d.to_string()).unwrap_or_else(|_| "default input".into());
    let supported = device.default_input_config().context("reading microphone format")?;
    let channels = supported.channels() as usize;
    let rate = supported.sample_rate();
    let config = supported.config();
    let (tx, rx) = channel();
    let resampler = if rate as i32 == SAMPLE_RATE { None } else { LinearResampler::create(rate as i32, SAMPLE_RATE) };

    let mono = move |data: &[f32]| -> Vec<f32> {
        let m: Vec<f32> = data.chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32).collect();
        match &resampler {
            Some(r) => r.resample(&m, false),
            None => m,
        }
    };
    let glitches = Arc::new(AtomicUsize::new(0));
    let g = glitches.clone();
    let err = move |e: cpal::Error| {
        if e.kind() == cpal::ErrorKind::Xrun {
            // Common on USB mics when the stream starts; audio keeps flowing.
            g.fetch_add(1, Ordering::Relaxed);
        } else {
            eprintln!("microphone error: {e}");
        }
    };
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream::<f32, _, _>(config, move |d, _| { let _ = tx.send(mono(d)); }, err, None)?,
        cpal::SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
            config,
            move |d, _| {
                let f: Vec<f32> = d.iter().map(|s| *s as f32 / 32768.0).collect();
                let _ = tx.send(mono(&f));
            },
            err,
            None,
        )?,
        other => return Err(anyhow!("unsupported microphone sample format {other:?}")),
    };
    stream.play()?;
    Ok(Mic { _stream: stream, rx, device: name, native_rate: rate, glitches })
}
