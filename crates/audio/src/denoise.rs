//! DeepFilterNet3 suppression plus a small analogue-style clean-up chain.
//!
//! DeepFilterNet3 (48 kHz, 480-sample frames, 30 ms lookahead) removes the
//! bulk of broadband noise — fans, keyboards, traffic, room tone — far more
//! completely than RNNoise. Around it sits a fixed chain that handles what a
//! speech model does not:
//!
//! 1. 80 Hz high-pass: removes DC, rumble and the 50 Hz mains fundamental.
//! 2. A narrow notch at 100 Hz: the second mains harmonic. (No 120 Hz notch:
//!    it is useless on 50 Hz mains and sits on a typical male fundamental.)
//! 3. The model, with its post-filter engaged.
//! 4. A downward expander driven by the model's own local-SNR estimate:
//!    frames without speech are pulled to the floor, so pauses are silent
//!    instead of carrying a noise bed. [`Cleanup`] sets how deep it goes.
//! 5. A loudness matcher: on frames the model calls speech, the long-term
//!    power of the cleaned voice is kept equal to the speech power of the
//!    input, so suppression never makes the speaker quieter or louder.
//!
//! Bypass keeps the model in the path with attenuation limited to 0 dB, so the
//! output is the untouched microphone delayed by the model's lookahead: timing
//! never jumps and re-enabling suppression does not restart the model.

use deep_filter_rt::tract::DfTract;
use ndarray::Array2;
use noisejd_core::Cleanup;

/// Samples per processed frame (10 ms at 48 kHz).
pub const FRAME_SIZE: usize = 480;

/// Model attenuation limit that means "no limit".
const ATTEN_UNLIMITED: f32 = 100.0;

/// Local SNR above which a frame counts as speech for loudness matching.
const MATCH_MIN_LSNR: f32 = 6.0;
/// Per-frame smoothing of the level averages and the makeup gain (~0.3 s).
const MATCH_SMOOTHING: f32 = 0.03;
/// Largest correction applied, ±12 dB. The corrected output tracks the input
/// speech level, so a large correction means the model removed a lot of level,
/// not that a quiet signal gets pushed into clipping.
const MATCH_MIN_GAIN: f32 = 0.25;
const MATCH_MAX_GAIN: f32 = 4.0;

/// Streaming DeepFilterNet3 wrapper.
pub struct Denoiser {
    df: DfTract,
    noisy: Array2<f32>,
    enhanced: Array2<f32>,
    hp: Biquad,
    hum100: Biquad,
    gate: Expander,
    level: LevelMatcher,
    cleanup: Cleanup,
    bypass: bool,
    failed: bool,
}

impl Denoiser {
    /// Loads the embedded model and builds the clean-up chain.
    pub fn new(cleanup: Cleanup) -> Self {
        let df = DfTract::default();
        assert_eq!(df.hop_size, FRAME_SIZE, "unexpected model frame size");
        assert_eq!(df.ch, 1, "unexpected model channel count");
        let mut denoiser = Self {
            noisy: Array2::<f32>::zeros((df.ch, df.hop_size)),
            enhanced: Array2::<f32>::zeros((df.ch, df.hop_size)),
            hp: Biquad::highpass(48_000.0, 80.0, std::f64::consts::FRAC_1_SQRT_2),
            hum100: Biquad::notch(48_000.0, 100.0, 30.0),
            gate: Expander::new(),
            level: LevelMatcher::new(),
            cleanup,
            bypass: false,
            failed: false,
            df,
        };
        denoiser.df.set_atten_lim(ATTEN_UNLIMITED);
        denoiser.df.set_pf_beta(post_filter_beta(cleanup));
        denoiser
    }

    /// Model lookahead in samples (30 ms at 48 kHz).
    pub fn delay_samples(&self) -> usize {
        self.df.delay()
    }

    /// Current loudness-matching gain (1.0 = unchanged).
    pub fn makeup_gain(&self) -> f32 {
        self.level.gain()
    }

    /// Changes residual-noise aggressiveness mid-stream.
    pub fn set_cleanup(&mut self, cleanup: Cleanup) {
        if self.cleanup == cleanup {
            return;
        }
        self.cleanup = cleanup;
        self.df.set_pf_beta(post_filter_beta(cleanup));
    }

    /// Switches suppression off (delayed dry) or back on.
    pub fn set_bypass(&mut self, bypass: bool) {
        if self.bypass == bypass {
            return;
        }
        self.bypass = bypass;
        self.df
            .set_atten_lim(if bypass { 0.0 } else { ATTEN_UNLIMITED });
        if !bypass {
            self.gate.reset();
        }
    }

    /// Processes one 480-sample frame, writing the cleaned frame to `out`.
    pub fn process(&mut self, frame: &[f32; FRAME_SIZE], out: &mut [f32; FRAME_SIZE]) {
        if self.bypass {
            for (i, &sample) in frame.iter().enumerate() {
                self.noisy[[0, i]] = sample;
            }
            match self.run_model_frame() {
                Some(_) => copy_row(&self.enhanced, out),
                None => *out = *frame,
            }
            return;
        }

        {
            let Self {
                noisy,
                hp,
                hum100,
                ..
            } = self;
            for (i, &sample) in frame.iter().enumerate() {
                let filtered = hp.process(sample);
                noisy[[0, i]] = hum100.process(filtered);
            }
        }

        let Some(lsnr) = self.run_model_frame() else {
            *out = *frame;
            return;
        };

        // Compare the speech power going in with what the model produced;
        // frames it calls speech-only drive the correction.
        let scale = 1.0 / FRAME_SIZE as f32;
        let input_ms: f32 = self.noisy.iter().map(|sample| sample * sample).sum::<f32>() * scale;
        let output_ms: f32 =
            self.enhanced.iter().map(|sample| sample * sample).sum::<f32>() * scale;
        self.level.observe(input_ms, output_ms, lsnr);

        let target = target_gain(self.cleanup, lsnr);
        let start = self.gate.gain;
        self.gate.update(target);
        let step = (self.gate.gain - start) / (FRAME_SIZE - 1) as f32;
        let makeup = self.level.gain();
        for (i, &sample) in self.enhanced.iter().enumerate() {
            out[i] = (sample * (start + step * i as f32) * makeup).clamp(-1.0, 1.0);
        }
    }

    /// Runs the model on the prepared input frame; returns the local SNR.
    fn run_model_frame(&mut self) -> Option<f32> {
        let Self {
            df,
            noisy,
            enhanced,
            failed,
            ..
        } = self;
        match df.process(noisy.view(), enhanced.view_mut()) {
            Ok(lsnr) => Some(lsnr),
            Err(error) => {
                if !*failed {
                    eprintln!("deepfilter: {error}");
                    *failed = true;
                }
                None
            }
        }
    }
}

/// A biquad section, Direct Form II transposed. Coefficients and state are
/// f64: a Q=30 notch at 100 Hz is only 0.013 rad wide here, which f32 cannot
/// resolve deeply enough.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn highpass(rate: f64, freq: f64, q: f64) -> Self {
        let w0 = std::f64::consts::TAU * freq / rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos) / 2.0) / a0,
            b1: (-(1.0 + cos)) / a0,
            b2: ((1.0 + cos) / 2.0) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn notch(rate: f64, freq: f64, q: f64) -> Self {
        let w0 = std::f64::consts::TAU * freq / rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: 1.0 / a0,
            b1: (-2.0 * cos) / a0,
            b2: 1.0 / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, input: f32) -> f32 {
        let x = input as f64;
        let out = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * out + self.z2;
        self.z2 = self.b2 * x - self.a2 * out;
        out as f32
    }
}

/// Frame-rate gain smoother for the residual expander.
struct Expander {
    gain: f32,
    attack: f32,
    release: f32,
}

impl Expander {
    fn new() -> Self {
        // 10 ms frames: open over ~6 ms, close over ~140 ms.
        Self {
            gain: 1.0,
            attack: 1.0 - (-10.0f32 / 6.0).exp(),
            release: 1.0 - (-10.0f32 / 140.0).exp(),
        }
    }

    fn reset(&mut self) {
        self.gain = 1.0;
    }

    fn update(&mut self, target: f32) {
        let coefficient = if target > self.gain {
            self.attack
        } else {
            self.release
        };
        self.gain += (target - self.gain) * coefficient;
    }
}

/// Slow speech-level matcher.
///
/// DeepFilterNet keeps speech intelligible but not always at the captured
/// level, and the clean-up stage removes energy the input meter counted. This
/// compares the long-term power of frames the model classifies as speech with
/// what it produced and corrects the difference, so the person on the other
/// end hears the same loudness. Frames below [`MATCH_MIN_LSNR`] are ignored:
/// the gate silences pauses on purpose, and matching them would boost noise.
/// At the 6 dB threshold noise is at most a quarter of the input power, so the
/// correction overstates the voice by less than 1.3 dB even there.
struct LevelMatcher {
    input_ms: f32,
    output_ms: f32,
    makeup: f32,
    primed: bool,
}

impl LevelMatcher {
    fn new() -> Self {
        Self {
            input_ms: 0.0,
            output_ms: 0.0,
            makeup: 1.0,
            primed: false,
        }
    }

    fn gain(&self) -> f32 {
        self.makeup.clamp(MATCH_MIN_GAIN, MATCH_MAX_GAIN)
    }

    fn observe(&mut self, input_ms: f32, output_ms: f32, lsnr: f32) {
        if lsnr < MATCH_MIN_LSNR || input_ms <= 1e-8 || output_ms <= 1e-12 {
            return;
        }
        let target = |input: f32, output: f32| {
            (input / output)
                .sqrt()
                .clamp(MATCH_MIN_GAIN, MATCH_MAX_GAIN)
        };
        if !self.primed {
            self.input_ms = input_ms;
            self.output_ms = output_ms;
            self.primed = true;
            // Match from the first syllable instead of fading in under a
            // correction that could be large.
            self.makeup = target(input_ms, output_ms);
            return;
        }
        self.input_ms += (input_ms - self.input_ms) * MATCH_SMOOTHING;
        self.output_ms += (output_ms - self.output_ms) * MATCH_SMOOTHING;
        let target = target(self.input_ms, self.output_ms);
        self.makeup += (target - self.makeup) * MATCH_SMOOTHING;
    }
}

/// DeepFilterNet post-filter strength: suppresses the "musical noise"
/// residue between harmonics at the cost of a slightly drier voice.
fn post_filter_beta(cleanup: Cleanup) -> f32 {
    match cleanup {
        Cleanup::Light => 0.0,
        Cleanup::Standard => 0.02,
        Cleanup::Strong => 0.035,
    }
}

/// Gate target from the model's local SNR (dB).
fn target_gain(cleanup: Cleanup, lsnr: f32) -> f32 {
    let (threshold, floor_db) = match cleanup {
        Cleanup::Light => return 1.0,
        // Full gain 6 dB above the threshold, floor 6 dB below it.
        Cleanup::Standard => (-12.0, -16.0),
        Cleanup::Strong => (-5.0, -34.0),
    };
    let openness = ((lsnr - (threshold - 6.0)) / 12.0).clamp(0.0, 1.0);
    let db = floor_db * (1.0 - openness);
    10f32.powf(db / 20.0)
}

fn copy_row(enhanced: &Array2<f32>, out: &mut [f32; FRAME_SIZE]) {
    for (slot, &sample) in out.iter_mut().zip(enhanced.iter()) {
        *slot = sample;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        let sum: f32 = samples.iter().map(|s| s * s).sum();
        (sum / samples.len().max(1) as f32).sqrt()
    }

    /// Low-passed noise, like a fan or air-conditioning rumble.
    fn fan_noise(amplitude: f32, frames: usize) -> Vec<f32> {
        let mut seed = 0x1234_5678u32;
        let mut low = 0.0f32;
        (0..FRAME_SIZE * frames)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = (seed >> 16) as f32 / 32768.0 - 1.0;
                low += 0.05 * (white - low);
                low * amplitude / 0.3
            })
            .collect()
    }

    /// Harmonic stack with a syllable envelope: voiced speech stand-in.
    fn voiced_signal(frames: usize) -> Vec<f32> {
        let mut signal = Vec::with_capacity(FRAME_SIZE * frames);
        let mut phase = 0.0f32;
        for i in 0..FRAME_SIZE * frames {
            let t = i as f32 / 48_000.0;
            let f0 = 120.0 + 8.0 * (t * 5.0).sin();
            phase += std::f32::consts::TAU * f0 / 48_000.0;
            let mut sample = 0.0;
            for harmonic in 1..=12 {
                sample += (phase * harmonic as f32).sin() / harmonic as f32;
            }
            let envelope = ((t * 3.0 * std::f32::consts::TAU).sin()).max(0.0).powf(1.5);
            signal.push(sample * envelope * 0.15);
        }
        signal
    }

    /// True while the syllable envelope of [`voiced_signal`] is open.
    fn frame_voiced(index: usize) -> bool {
        let t = (index * FRAME_SIZE + FRAME_SIZE / 2) as f32 / 48_000.0;
        ((t * 3.0 * std::f32::consts::TAU).sin()).max(0.0).powf(1.5) > 0.9
    }

    fn run(denoiser: &mut Denoiser, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        for frame in input.chunks_exact(FRAME_SIZE) {
            let mut array = [0.0f32; FRAME_SIZE];
            array.copy_from_slice(frame);
            let mut cleaned = [0.0f32; FRAME_SIZE];
            denoiser.process(&array, &mut cleaned);
            out.extend_from_slice(&cleaned);
        }
        out
    }

    #[test]
    fn suppresses_fan_noise_far_below_rnnoise() {
        let input = fan_noise(0.02, 120);
        let output = run(&mut Denoiser::new(Cleanup::Standard), &input);
        let before = rms(&input[FRAME_SIZE * 20..]);
        let after = rms(&output[FRAME_SIZE * 40..]);
        assert!(
            after < before * 0.15,
            "noise not suppressed: {after} vs {before}"
        );
    }

    #[test]
    fn keeps_a_voiced_signal() {
        let signal = voiced_signal(120);
        let output = run(&mut Denoiser::new(Cleanup::Standard), &signal);
        let before = rms(&signal[FRAME_SIZE * 20..]);
        let after = rms(&output[FRAME_SIZE * 40..]);
        assert!(
            after > before * 0.3,
            "voiced signal destroyed: {after} vs {before}"
        );
    }

    #[test]
    fn bypass_is_the_microphone_delayed() {
        let mut denoiser = Denoiser::new(Cleanup::Standard);
        let delay = denoiser.delay_samples();
        denoiser.set_bypass(true);
        assert!(delay > 0);

        let input: Vec<f32> = (0..FRAME_SIZE * 80)
            .map(|i| ((i as f32) * 0.01).sin() * 0.3)
            .collect();
        let output = run(&mut denoiser, &input);
        let checked = FRAME_SIZE * 60;
        for i in delay..delay + checked {
            assert!(
                (output[i] - input[i - delay]).abs() < 1e-3,
                "sample {i}: {} vs {}",
                output[i],
                input[i - delay]
            );
        }
    }

    #[test]
    fn high_pass_removes_rumble_and_keeps_voice() {
        let rate = 48_000.0f32;
        for (freq, limit) in [(40.0f32, 0.35f32), (1_000.0, 1.05)] {
            let input: Vec<f32> = (0..4_800)
                .map(|i| (i as f32 * freq * std::f32::consts::TAU / rate).sin())
                .collect();
            let mut filter = Biquad::highpass(rate as f64, 80.0, std::f64::consts::FRAC_1_SQRT_2);
            let output: Vec<f32> = input.iter().map(|&s| filter.process(s)).skip(1_000).collect();
            let ratio = rms(&output) / rms(&input[1_000..]);
            assert!(ratio < limit, "{freq} Hz passed at {ratio}");
        }
    }

    #[test]
    fn notches_remove_hum() {
        for freq in [100.0f32] {
            // A narrow notch rings for ~0.1 s after the tone starts, so run
            // for 10 s and measure only the settled second half.
            let step = std::f64::consts::TAU * freq as f64 / 48_000.0;
            let mut phase = 0.0f64;
            let input: Vec<f32> = (0..48_000 * 10)
                .map(|_| {
                    phase += step;
                    phase.sin() as f32
                })
                .collect();
            let mut filter = Biquad::notch(48_000.0, freq as f64, 30.0);
            let output: Vec<f32> = input
                .iter()
                .map(|&s| filter.process(s))
                .skip(48_000 * 5)
                .collect();
            assert!(
                rms(&output) < 0.01,
                "{freq} Hz hum survived at {}",
                rms(&output)
            );
        }
    }

    #[test]
    fn gate_follows_local_snr() {
        assert_eq!(target_gain(Cleanup::Light, -40.0), 1.0);
        assert!(target_gain(Cleanup::Standard, 20.0) > 0.99);
        assert!(target_gain(Cleanup::Standard, -40.0) < 0.2);
        assert!(target_gain(Cleanup::Strong, -40.0) < 0.1);
    }

    #[test]
    fn level_matcher_lifts_and_trims_speech() {
        // The model reports 6 dB below the input: correct up to the +6 dB cap.
        let mut matcher = LevelMatcher::new();
        for _ in 0..400 {
            matcher.observe(0.01, 0.0025, 20.0);
        }
        assert!(
            (matcher.gain() - 2.0).abs() < 0.05,
            "lifted to {}",
            matcher.gain()
        );

        // And the other way for a model that comes out louder.
        let mut matcher = LevelMatcher::new();
        for _ in 0..400 {
            matcher.observe(0.0025, 0.01, 20.0);
        }
        assert!(
            (matcher.gain() - 0.5).abs() < 0.02,
            "trimmed to {}",
            matcher.gain()
        );

        // Pauses and low-SNR frames must not move it.
        let mut matcher = LevelMatcher::new();
        for _ in 0..200 {
            matcher.observe(0.01, 0.0001, -5.0);
        }
        assert_eq!(matcher.gain(), 1.0);
    }

    #[test]
    fn output_speech_loudness_matches_input() {
        let frames = 300;
        let signal = voiced_signal(frames);
        // Light runs the model and the matcher without the pause gate, so the
        // comparison is the loudness control itself, not gate transitions.
        let mut denoiser = Denoiser::new(Cleanup::Light);
        let output = run(&mut denoiser, &signal);

        // Loudness only of the voiced syllables, after the matcher settled.
        let mut input_energy = 0.0f64;
        let mut output_energy = 0.0f64;
        let mut counted = 0usize;
        for (index, (before, after)) in signal
            .chunks_exact(FRAME_SIZE)
            .zip(output.chunks_exact(FRAME_SIZE))
            .enumerate()
        {
            if index < 150 || !frame_voiced(index) {
                continue;
            }
            for (a, b) in before.iter().zip(after) {
                input_energy += (*a as f64) * (*a as f64);
                output_energy += (*b as f64) * (*b as f64);
            }
            counted += FRAME_SIZE;
        }
        assert!(counted > 0);
        let before = (input_energy / counted as f64).sqrt();
        let after = (output_energy / counted as f64).sqrt();
        let delta_db = 20.0 * (after / before).log10();
        assert!(
            delta_db.abs() < 1.0,
            "loudness moved {delta_db:.2} dB (makeup {:.2})",
            denoiser.makeup_gain()
        );
    }

    /// `cargo test --release -p noisejd-audio bench -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_frame_cost() {
        let frames = 1_000;
        let load = std::time::Instant::now();
        let mut denoiser = Denoiser::new(Cleanup::Standard);
        let load = load.elapsed();

        let fan = fan_noise(0.02, frames);
        let mut mixed = voiced_signal(frames);
        for (slot, noise) in mixed.iter_mut().zip(&fan) {
            *slot += noise;
        }

        for (label, signal) in [("noise only", &fan), ("voice + noise", &mixed)] {
            let start = std::time::Instant::now();
            let mut out = [0.0f32; FRAME_SIZE];
            for frame in signal.chunks_exact(FRAME_SIZE) {
                let mut input = [0.0f32; FRAME_SIZE];
                input.copy_from_slice(frame);
                denoiser.process(&input, &mut out);
            }
            let per_frame = start.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            println!(
                "{label:>13}: {per_frame:.3} ms/frame = {:.2}x realtime = {:.1}% of one core",
                10.0 / per_frame,
                per_frame * 10.0
            );
        }
        println!("load {load:?}");
    }
}