//! A small streaming resampler (used where sherpa-onnx isn't linked, i.e. macOS):
//! a 4th-order Butterworth low-pass against aliasing when downsampling, then
//! linear interpolation.

pub(crate) struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Position of the next output sample, in input samples from the start of
    /// the next chunk (-1..0 means between the previous chunk's last sample and
    /// the next chunk's first).
    pos: f64,
    prev: f32,
    lowpass: Option<[Biquad; 2]>,
}

impl Resampler {
    pub(crate) fn new(from: u32, to: u32) -> Option<Self> {
        if from == 0 || to == 0 {
            return None;
        }
        // Cut a little below the new Nyquist frequency.
        let lowpass = (to < from).then(|| {
            let cutoff = 0.45 * to as f64;
            [Biquad::lowpass(cutoff, from as f64, 0.541_196), Biquad::lowpass(cutoff, from as f64, 1.306_563)]
        });
        Some(Self { step: from as f64 / to as f64, pos: 0.0, prev: 0.0, lowpass })
    }

    pub(crate) fn resample(&mut self, input: &[f32], _last: bool) -> Vec<f32> {
        if input.is_empty() {
            return Vec::new();
        }
        let x: Vec<f32> = match &mut self.lowpass {
            Some(filters) => input.iter().map(|&s| filters.iter_mut().fold(s as f64, |v, f| f.run(v)) as f32).collect(),
            None => input.to_vec(),
        };
        let n = x.len();
        let mut out = Vec::with_capacity((n as f64 / self.step) as usize + 2);
        while self.pos < (n - 1) as f64 {
            let i = self.pos.floor();
            let frac = (self.pos - i) as f32;
            let i = i as isize;
            let s0 = if i < 0 { self.prev } else { x[i as usize] };
            let s1 = x[(i + 1) as usize];
            out.push(s0 + (s1 - s0) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = x[n - 1];
        out
    }
}

/// RBJ biquad, transposed direct form II.
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    fn lowpass(cutoff: f64, rate: f64, q: f64) -> Self {
        let w = 2.0 * std::f64::consts::PI * cutoff / rate;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b1 = (1.0 - cos) / a0;
        Self { b: [b1 / 2.0, b1, b1 / 2.0], a: [-2.0 * cos / a0, (1.0 - alpha) / a0], z: [0.0; 2] }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

#[cfg(test)]
mod tests {
    use super::Resampler;

    fn sine(freq: f32, rate: u32, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize).map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin()).collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    /// Resample in uneven chunks, like a microphone delivers them.
    fn run(r: &mut Resampler, x: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        let mut i = 0;
        for (k, len) in [441usize, 480, 100, 1].iter().cycle().enumerate() {
            if i >= x.len() {
                break;
            }
            let end = (i + len + k % 3).min(x.len());
            out.extend(r.resample(&x[i..end], false));
            i = end;
        }
        out
    }

    #[test]
    fn keeps_speech_band_and_length() {
        for rate in [48_000, 44_100, 22_050] {
            let mut r = Resampler::new(rate, 16_000).unwrap();
            let out = run(&mut r, &sine(1000.0, rate, 1.0));
            assert!((out.len() as i64 - 16_000).abs() <= 2, "{rate}: {} samples", out.len());
            let level = rms(&out[1600..]);
            assert!((level - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.03, "{rate}: rms {level}");
        }
    }

    #[test]
    fn removes_what_would_alias() {
        let mut r = Resampler::new(48_000, 16_000).unwrap();
        let out = run(&mut r, &sine(12_000.0, 48_000, 0.5));
        assert!(rms(&out[800..]) < 0.05, "rms {}", rms(&out[800..]));
    }

    #[test]
    fn upsamples() {
        let mut r = Resampler::new(8_000, 16_000).unwrap();
        let out = run(&mut r, &sine(500.0, 8_000, 1.0));
        assert!((out.len() as i64 - 16_000).abs() <= 2);
    }
}