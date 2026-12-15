//! Speech pipeline helpers: model loading, WAV playback as a fake mic.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wingsuit_voice::{Mode, Pipeline, PipelineConfig, SAMPLE_RATE, VoiceEvent, models};

pub fn pipeline(mode: Mode, partial_ms: u64, silence_ms: u64) -> Result<Pipeline> {
    let paths = models::paths();
    if !paths.installed() {
        anyhow::bail!("speech models missing: run `wingsuit voice setup` first");
    }
    let t = Instant::now();
    let p = Pipeline::new(
        &paths,
        PipelineConfig {
            mode,
            partial_every: Duration::from_millis(partial_ms),
            min_silence: Duration::from_millis(silence_ms),
            ..Default::default()
        },
    )?;
    eprintln!("speech model loaded in {} ms", t.elapsed().as_millis());
    Ok(p)
}

/// A WAV as 16 kHz mono, plus where speech really ends (last loud sample).
pub fn load_wav(path: &std::path::Path) -> Result<(Vec<f32>, Duration)> {
    let wave = sherpa_onnx::Wave::read(&path.to_string_lossy()).context("reading WAV")?;
    let samples = if wave.sample_rate() == SAMPLE_RATE {
        wave.samples().to_vec()
    } else {
        sherpa_onnx::LinearResampler::create(wave.sample_rate(), SAMPLE_RATE)
            .context("resampler")?
            .resample(wave.samples(), true)
    };
    let last = samples.iter().rposition(|s| s.abs() > 0.02).unwrap_or(samples.len());
    Ok((samples, Duration::from_secs_f32(last as f32 / SAMPLE_RATE as f32)))
}

/// Feed audio in 20 ms chunks at real-time pace, like a microphone would.
/// Returns the wall-clock instant at which speech ended.
pub fn play_file(p: &mut Pipeline, samples: &[f32], speech_end: Duration, ptt: bool, on: &mut impl FnMut(VoiceEvent)) -> Instant {
    let chunk = SAMPLE_RATE as usize / 50;
    let start = Instant::now();
    let speech_end_at = start + speech_end;
    // PTT: you let go of the key ~100 ms after your last word.
    let release_at = speech_end + Duration::from_millis(100);
    let mut silence = vec![0.0f32; SAMPLE_RATE as usize * 3 / 2];
    let mut all: Vec<f32> = samples.to_vec();
    if !ptt {
        all.append(&mut silence);
    }
    for (i, c) in all.chunks(chunk).enumerate() {
        let offset = Duration::from_secs_f32((i * chunk) as f32 / SAMPLE_RATE as f32);
        if ptt && offset >= release_at {
            break;
        }
        if let Some(wait) = (start + offset).checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        for e in p.push(c) {
            let fin = matches!(e, VoiceEvent::Final { .. });
            on(e);
            if fin {
                return speech_end_at;
            }
        }
    }
    if ptt && let Some(e) = p.end_turn() {
        on(e);
    }
    speech_end_at
}
