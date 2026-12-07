//! Level metering: RMS mapped to `0.0..=1.0`, shared atomically with the UI.
//!
//! [`LevelMeter`] applies a fast attack and slow release so a meter driven from
//! 10 ms audio frames does not flicker.

use std::sync::atomic::{AtomicU32, Ordering};

/// How much of the previous level survives a decaying update.
const RELEASE: f32 = 0.85;

/// RMS level of a block in `0.0..=1.0` (full-scale sine ≈ 0.707).
pub fn rms_level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    let rms = (sum / samples.len() as f64).sqrt();
    (rms as f32).clamp(0.0, 1.0)
}

/// Atomically shared level with attack/release smoothing.
#[derive(Debug, Default)]
pub struct LevelMeter {
    bits: AtomicU32,
}

impl LevelMeter {
    /// Meter at silence.
    pub fn new() -> Self {
        Self::default()
    }

    /// Current level.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.bits.load(Ordering::Relaxed))
    }

    /// Overwrite the level directly.
    pub fn store(&self, level: f32) {
        self.bits
            .store(level.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Feed a block, smooth it, store the result and return it.
    pub fn update(&self, samples: &[f32]) -> f32 {
        let rms = rms_level(samples);
        let previous = self.level();
        let next = if rms >= previous {
            rms
        } else {
            previous * RELEASE + rms * (1.0 - RELEASE)
        };
        self.store(next);
        next
    }

    /// Reset to silence.
    pub fn reset(&self) {
        self.store(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_zero() {
        assert_eq!(rms_level(&[0.0; 480]), 0.0);
        assert_eq!(rms_level(&[]), 0.0);
    }

    #[test]
    fn half_scale_sine_is_amplitude_over_sqrt_two() {
        let samples: Vec<f32> = (0..4800)
            .map(|i| (i as f32 * 0.1).sin() * 0.5)
            .collect();
        let expected = 0.5 / 2f32.sqrt();
        assert!((rms_level(&samples) - expected).abs() < 0.01);
    }

    #[test]
    fn meter_attacks_fast_and_releases_slowly() {
        let meter = LevelMeter::new();
        let attack = meter.update(&[0.5; 480]);
        assert!((attack - 0.5).abs() < 1e-4);

        let release = meter.update(&[0.0; 480]);
        assert!((release - 0.5 * RELEASE).abs() < 1e-4);

        for _ in 0..40 {
            meter.update(&[0.0; 480]);
        }
        assert!(meter.level() < 0.01);

        meter.reset();
        assert_eq!(meter.level(), 0.0);
    }

    #[test]
    fn level_is_clamped() {
        assert!(rms_level(&[4.0; 32]) <= 1.0);
    }
}