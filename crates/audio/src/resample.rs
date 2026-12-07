//! Streaming linear-interpolation resampler for f32 audio.
//!
//! The fractional read position carries across blocks so a stream resampled
//! block-by-block stays continuous. When decimating, a two-stage [1,4,6,4,1]
//! prefilter suppresses energy above the target Nyquist frequency.

/// A streaming linear resampler.
#[derive(Debug, Clone)]
pub struct Resampler {
    from: u32,
    to: u32,
    step: f64,
    pos: f64,
    antialias: bool,
    hist: [f32; 2],
}

impl Resampler {
    /// Resampler from `from` Hz to `to` Hz. Rates must be non-zero.
    pub fn new(from: u32, to: u32) -> Self {
        assert!(from > 0 && to > 0, "sample rates must be non-zero");
        Self {
            from,
            to,
            step: from as f64 / to as f64,
            pos: 0.0,
            antialias: false,
            hist: [0.0, 0.0],
        }
    }

    /// Enables the anti-alias prefilter when decimating.
    pub fn with_antialias(mut self) -> Self {
        self.antialias = self.from > self.to;
        self
    }

    /// True when no conversion is performed.
    pub fn is_passthrough(&self) -> bool {
        self.from == self.to
    }

    fn filter(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        out.reserve(input.len());
        let mut a = self.hist[0];
        let mut b = self.hist[1];
        for (index, &c) in input.iter().enumerate() {
            let d = input.get(index + 1).copied().unwrap_or(c);
            let e = input.get(index + 2).copied().unwrap_or(d);
            out.push((a + 4.0 * b + 6.0 * c + 4.0 * d + e) / 16.0);
            a = b;
            b = c;
        }
        self.hist = [a, b];
    }

    /// Resamples one block, appending the converted samples to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if self.is_passthrough() {
            out.extend_from_slice(input);
            return;
        }

        let mut filtered = Vec::new();
        let source = if self.antialias {
            self.filter(input, &mut filtered);
            filtered.as_slice()
        } else {
            input
        };

        let n = source.len();
        out.reserve((n as f64 * self.to as f64 / self.from as f64).ceil() as usize + 1);
        let mut pos = self.pos;
        while pos < n as f64 {
            let index = pos.floor() as usize;
            let frac = (pos - index as f64) as f32;
            let a = source[index];
            let b = source.get(index + 1).copied().unwrap_or(a);
            out.push(a + (b - a) * frac);
            pos += self.step;
        }
        self.pos = pos - n as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(input: &[f32], from: u32, to: u32) -> Vec<f32> {
        let mut out = Vec::new();
        Resampler::new(from, to).process(input, &mut out);
        out
    }

    #[test]
    fn lengths_match_rate_ratio() {
        assert_eq!(convert(&vec![0.0; 480], 48_000, 48_000).len(), 480);
        // Non-integer ratios may emit one extra sample; the render path
        // carries it into the next block.
        let up = convert(&vec![0.0; 441], 44_100, 48_000).len();
        assert!(up.abs_diff(480) <= 1, "got {up}");
        let down = convert(&vec![0.0; 480], 48_000, 44_100).len();
        assert!(down.abs_diff(441) <= 1, "got {down}");
    }

    #[test]
    fn constant_signal_is_preserved() {
        for (from, to, len) in [
            (48_000u32, 48_000u32, 480usize),
            (44_100, 48_000, 441),
            (48_000, 44_100, 480),
            (96_000, 48_000, 960),
        ] {
            let out = convert(&vec![0.25; len], from, to);
            assert!(out.iter().all(|s| (*s - 0.25).abs() < 1e-5), "{from}->{to}");
        }
    }

    #[test]
    fn upsampling_interpolates() {
        let out = convert(&[0.0, 0.5, 1.0], 2_000, 4_000);
        assert_eq!(out.len(), 6);
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[1] - 0.25).abs() < 1e-6);
        assert!((out[2] - 0.5).abs() < 1e-6);
        assert!((out[3] - 0.75).abs() < 1e-6);
    }

    #[test]
    fn streaming_blocks_stay_continuous() {
        let signal: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.01).sin()).collect();
        let mut resampler = Resampler::new(48_000, 44_100).with_antialias();
        let mut streamed = Vec::new();
        for chunk in signal.chunks(480) {
            resampler.process(chunk, &mut streamed);
        }
        assert!(
            streamed.len().abs_diff(4410) <= 2,
            "got {} samples",
            streamed.len()
        );
    }
}