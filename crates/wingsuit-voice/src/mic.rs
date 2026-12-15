//! Microphone capture: default input device, mixed to mono, resampled to 16 kHz.
//!
//! Capture runs on its own thread. Audio backends initialise COM (Windows) on
//! the thread that opens the device, in a mode that can clash with other
//! libraries on that thread (UI Automation), so it never touches the caller's.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use sherpa_onnx::LinearResampler;

use crate::SAMPLE_RATE;

/// A running microphone. Samples arrive on `rx`; dropping it stops capture.
pub struct Mic {
    pub rx: Receiver<Vec<f32>>,
    pub device: String,
    pub native_rate: u32,
    glitches: Arc<AtomicUsize>,
    _stop: Sender<()>,
}

impl Mic {
    /// Buffer underruns/overruns reported by the audio driver. Usually one at
    /// startup on USB mics; harmless unless it keeps climbing.
    pub fn glitches(&self) -> usize {
        self.glitches.load(Ordering::Relaxed)
    }
}

pub fn start() -> Result<Mic> {
    let (tx, rx) = channel::<Vec<f32>>();
    let (stop_tx, stop_rx) = channel::<()>();
    let (ready_tx, ready_rx) = channel::<Result<(String, u32)>>();
    let glitches = Arc::new(AtomicUsize::new(0));
    let g = glitches.clone();
    std::thread::Builder::new().name("wingsuit-mic".into()).spawn(move || {
        match open(tx, g) {
            Ok((stream, name, rate)) => {
                let _ = ready_tx.send(Ok((name, rate)));
                // Keep the stream alive until the Mic is dropped.
                let _ = stop_rx.recv();
                drop(stream);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        }
    })?;
    let (device, native_rate) = ready_rx.recv().context("microphone thread died")??;
    Ok(Mic { rx, device, native_rate, glitches, _stop: stop_tx })
}

fn open(tx: Sender<Vec<f32>>, glitches: Arc<AtomicUsize>) -> Result<(cpal::Stream, String, u32)> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or_else(|| anyhow!("no microphone found"))?;
    let name = device.description().map(|d| d.to_string()).unwrap_or_else(|_| "default input".into());
    let supported = device.default_input_config().context("reading microphone format")?;
    let channels = supported.channels() as usize;
    let rate = supported.sample_rate();
    let config = supported.config();
    let resampler = if rate as i32 == SAMPLE_RATE { None } else { LinearResampler::create(rate as i32, SAMPLE_RATE) };

    let mono = move |data: &[f32]| -> Vec<f32> {
        let m: Vec<f32> = data.chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32).collect();
        match &resampler {
            Some(r) => r.resample(&m, false),
            None => m,
        }
    };
    let err = move |e: cpal::Error| {
        if e.kind() == cpal::ErrorKind::Xrun {
            // Common on USB mics when the stream starts; audio keeps flowing.
            glitches.fetch_add(1, Ordering::Relaxed);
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
    Ok((stream, name, rate))
}
