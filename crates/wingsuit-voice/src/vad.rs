//! Energy-based voice activity detection: no model to download. Tracks the
//! background noise level and calls speech when the signal stays clearly above
//! it. Used with Apple's recognizer on macOS.

use std::time::Duration;

/// 20 ms at 16 kHz.
const FRAME: usize = 320;
/// Speech must stay loud this many frames (100 ms) before it counts.
const MIN_SPEECH_FRAMES: usize = 5;
/// Absolute floors (RMS): -42 dBFS to start, -46 dBFS to keep going.
const MIN_ON: f32 = 0.008;
const MIN_OFF: f32 = 0.005;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Start,
    End,
}

pub(crate) struct EnergyVad {
    frame: Vec<f32>,
    /// Background level (RMS), learned while nobody talks.
    noise: f32,
    /// Recent level while talking.
    level: f32,
    in_speech: bool,
    run: usize,
    min_silence: usize,
}

impl EnergyVad {
    pub(crate) fn new(min_silence: Duration) -> Self {
        Self {
            frame: Vec::with_capacity(FRAME),
            noise: 0.002,
            level: 0.0,
            in_speech: false,
            run: 0,
            min_silence: ((min_silence.as_millis() as usize) / 20).max(1),
        }
    }

    /// Feed 16 kHz samples; returns speech starts/ends they contained.
    pub(crate) fn push(&mut self, samples: &[f32]) -> Vec<Edge> {
        let mut edges = Vec::new();
        for &s in samples {
            self.frame.push(s);
            if self.frame.len() == FRAME {
                let rms = (self.frame.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
                self.frame.clear();
                if let Some(e) = self.step(rms) {
                    edges.push(e);
                }
            }
        }
        edges
    }

    fn step(&mut self, rms: f32) -> Option<Edge> {
        let on = (self.noise * 4.0).max(MIN_ON);
        let off = (self.noise * 2.5).max(MIN_OFF);
        if self.in_speech {
            self.level = self.level * 0.9 + rms * 0.1;
            self.run = if rms < off { self.run + 1 } else { 0 };
            if self.run >= self.min_silence {
                self.in_speech = false;
                self.run = 0;
                return Some(Edge::End);
            }
        } else if rms > on {
            self.run += 1;
            if self.run >= MIN_SPEECH_FRAMES {
                self.in_speech = true;
                self.run = 0;
                self.level = rms;
                return Some(Edge::Start);
            }
        } else {
            self.run = 0;
            self.noise = (self.noise * 0.95 + rms * 0.05).max(0.0005);
        }
        None
    }

    /// End the utterance now (it ran too long). If that was a steady noise
    /// rather than speech, treat it as the new background level.
    pub(crate) fn force_end(&mut self) {
        self.in_speech = false;
        self.run = 0;
        self.noise = self.noise.max(self.level * 0.5);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, amp: f32, seed: &mut u32) -> Vec<f32> {
        (0..n)
            .map(|_| {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (*seed as f32 / u32::MAX as f32 - 0.5) * 2.0 * amp
            })
            .collect()
    }

    fn voice(n: usize, amp: f32) -> Vec<f32> {
        (0..n).map(|i| amp * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / 16_000.0).sin()).collect()
    }

    #[test]
    fn finds_an_utterance_in_noise() {
        let mut seed = 7;
        let mut v = EnergyVad::new(Duration::from_millis(300));
        assert!(v.push(&noise(16_000, 0.004, &mut seed)).is_empty());
        let mut talk = voice(16_000, 0.1);
        talk.iter_mut().zip(noise(16_000, 0.004, &mut seed)).for_each(|(a, b)| *a += b);
        assert_eq!(v.push(&talk), vec![Edge::Start]);
        assert_eq!(v.push(&noise(8_000, 0.004, &mut seed)), vec![Edge::End]);
    }

    #[test]
    fn ignores_clicks_and_short_pauses() {
        let mut seed = 1;
        let mut v = EnergyVad::new(Duration::from_millis(300));
        v.push(&noise(8_000, 0.002, &mut seed));
        assert!(v.push(&voice(800, 0.2)).is_empty(), "a 50 ms click is not speech");
        v.push(&noise(8_000, 0.002, &mut seed));
        assert_eq!(v.push(&voice(8_000, 0.1)), vec![Edge::Start]);
        assert!(v.push(&noise(3_200, 0.002, &mut seed)).is_empty(), "200 ms pause keeps the utterance");
        assert!(v.push(&voice(8_000, 0.1)).is_empty());
        assert_eq!(v.push(&noise(8_000, 0.002, &mut seed)), vec![Edge::End]);
    }

    #[test]
    fn learns_a_steady_noise_after_a_forced_end() {
        let mut v = EnergyVad::new(Duration::from_millis(300));
        let fan = voice(16_000, 0.05);
        assert_eq!(v.push(&fan), vec![Edge::Start]);
        v.force_end();
        assert!(v.push(&fan).is_empty());
        assert_eq!(v.push(&voice(16_000, 0.3)), vec![Edge::Start]);
    }
}