//! Speech pipeline helpers: loading the recognizer, WAV playback as a fake mic.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wingsuit_voice::{Mode, Pipeline, PipelineConfig, SAMPLE_RATE, VoiceEvent};

/// `language`: BCP 47 tag or bare language ("it-IT", "it"); `None` = automatic
/// (Parakeet) or the system language (macOS).
pub fn pipeline(mode: Mode, partial_ms: u64, silence_ms: u64, language: Option<&str>) -> Result<Pipeline> {
    let t = Instant::now();
    let p = Pipeline::new(PipelineConfig {
        mode,
        partial_every: Duration::from_millis(partial_ms),
        min_silence: Duration::from_millis(silence_ms),
        language: language.map(str::to_string),
        ..Default::default()
    })?;
    eprintln!("speech model loaded in {} ms", t.elapsed().as_millis());
    Ok(p)
}

/// A WAV as 16 kHz mono, plus where speech really ends (last loud sample).
pub fn load_wav(path: &std::path::Path) -> Result<(Vec<f32>, Duration)> {
    let mut wav = hound::WavReader::open(path).with_context(|| format!("reading {}", path.display()))?;
    let spec = wav.spec();
    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => wav.samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
            wav.samples::<i32>().map(|s| s.map(|s| s as f32 / scale)).collect::<Result<_, _>>()?
        }
    };
    let channels = spec.channels.max(1) as usize;
    let mono: Vec<f32> = raw.chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32).collect();
    let samples = wingsuit_voice::resample(&mono, spec.sample_rate);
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
