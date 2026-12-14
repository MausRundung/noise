//! UL-UNAS suppression plus a small analogue-style clean-up chain.
//!
//! UL-UNAS is the IEEE TASLP 2026 ultra-lightweight U-Net (MIT, Nanjing
//! University / Horizon Robotics). The shipped weights were trained on DNS3
//! and are causal with zero algorithmic delay: 512-point STFT, 16 ms hop at
//! 16 kHz, running one frame at a time with its recurrent caches carried from
//! frame to frame. It is the same class of model the 2026 benchmark ranks at
//! the top of the sub-40M-MACs/s group, and it is trained on non-stationary
//! noise (typing, fans, traffic), not just stationary hiss.
//!
//! Around it sits the fixed 48 kHz chain:
//!
//! 1. A 3:1 polyphase decimator into the model's 16 kHz rate.
//! 2. The model, invoked through tract (pure Rust, no runtime DLL).
//! 3. 3:1 interpolation back to 48 kHz.
//! 4. An optional downward expander driven by the model's own mask, so
//!    pauses are silent instead of carrying a noise bed. [`Cleanup`] sets how
//!    deep it goes; the hangover keeps it off speech.
//! 5. A slow loudness matcher: speech power out is kept equal to speech power
//!    in, so suppression never changes the level.
//!
//! Bypass passes the microphone through untouched, delayed by the same amount
//! as the model path so toggling never shifts timing.

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::Arc;

use noisejd_core::Cleanup;
use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use tract_onnx::prelude::*;

/// Engine frame: 10 ms at 48 kHz.
pub const FRAME_SIZE: usize = 480;

const MODEL_RATE: usize = 16_000;
const HOP: usize = 256; // 16 ms at 16 kHz
const N_FFT: usize = 512;
const BINS: usize = N_FFT / 2 + 1;

/// The model's recurrent caches, flattened as in the streaming export.
const CONV_CACHE: usize = 5358;
const TFA_CACHE: usize = 402;
const INTER_CACHE: usize = 1056;

/// Frames (16 ms each) the loudness matcher ignores after start-up, while the
/// model's recurrent state settles.
const MATCH_WARMUP_FRAMES: u32 = 50;
/// STFT + FIFO delay of the 16 kHz path, in 48 kHz samples: two hops of the
/// 512-point window plus the output FIFO's working length. The dry path is
/// delayed by the same amount so bypass is time-aligned.
const FIFO_PREFILL: usize = 960;
pub const DELAY: usize = HOP * 3 * 2 + FIFO_PREFILL; // 2496 (52 ms)

/// Input power this far above the tracked noise floor counts as speech for the
/// loudness matcher.
const VAD_MARGIN: f32 = 4.0;
/// Per-frame smoothing of the level averages (~1.3 s at 16 ms frames) and the
/// makeup gain (~0.33 s).
const MATCH_SMOOTHING: f32 = 0.0128;
const MATCH_GAIN_SMOOTHING: f32 = 0.048;
/// Largest correction applied, ±12 dB.
const MATCH_MIN_GAIN: f32 = 0.25;
const MATCH_MAX_GAIN: f32 = 4.0;

const MODEL_BYTES: &[u8] = include_bytes!("../assets/ulunas/ulunas_stream_simple.onnx");

fn load_model() -> TractResult<Arc<TypedRunnableModel>> {
    let mut cursor = Cursor::new(MODEL_BYTES);
    tract_onnx::onnx()
        .model_for_read(&mut cursor)?
        .into_optimized()?
        .into_runnable()
}

/// Streaming UL-UNAS wrapper behind the engine's 48 kHz, 480-sample API.
pub struct Denoiser {
    model: Arc<TypedRunnableModel>,
    conv_cache: Tensor,
    tfa_cache: Tensor,
    inter_cache: Tensor,
    decimator: Decimator,
    interpolator: Interpolator,
    /// 48 kHz input not yet formed into a 16 ms model hop.
    in48: Vec<f32>,
    /// Wet output waiting for the 48 kHz puller.
    out48: VecDeque<f32>,
    /// Dry input, held back by [`DELAY`] so bypass matches the wet timing.
    dry48: VecDeque<f32>,
    stft: Stft,
    ola: Ola,
    /// The decimated hop that the next synthesis block will correspond to.
    prev_hop: [f32; HOP],
    have_prev: bool,
    gate: Expander,
    level: LevelMatcher,
    makeup_last: f32,
    cleanup: Cleanup,
    bypass: bool,
    frames: u32,
    vad_floor: f32,
    last_vad: f32,
    last_silent: bool,
}

impl Denoiser {
    /// Creates the model and the clean-up chain. The embedded model is a build
    /// artifact; a load failure is fatal rather than a runtime condition.
    pub fn new(cleanup: Cleanup) -> Self {
        let model = load_model().expect("UL-UNAS model loads");
        Self {
            model,
            conv_cache: Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, CONV_CACHE))),
            tfa_cache: Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, TFA_CACHE))),
            inter_cache: Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, INTER_CACHE))),
            decimator: Decimator::new(),
            interpolator: Interpolator::new(),
            in48: Vec::with_capacity(3 * HOP),
            out48: VecDeque::from(vec![0.0; FIFO_PREFILL]),
            dry48: VecDeque::from(vec![0.0; DELAY]),
            stft: Stft::new(),
            ola: Ola::new(),
            prev_hop: [0.0; HOP],
            have_prev: false,
            gate: Expander::new(),
            level: LevelMatcher::new(),
            makeup_last: 1.0,
            cleanup,
            bypass: false,
            frames: 0,
            vad_floor: 0.0,
            last_vad: 0.0,
            last_silent: false,
        }
    }

    /// Current loudness-matching gain (1.0 = unchanged).
    pub fn makeup_gain(&self) -> f32 {
        self.level.gain()
    }

    /// Residual-expander gain after the last frame (diagnostics).
    pub fn gate_gain(&self) -> f32 {
        self.gate.gain
    }

    /// Mean mask value of the last frame, 0..=1 (diagnostics).
    pub fn last_vad(&self) -> f32 {
        self.last_vad
    }

    /// True when the last frame's mask closed almost completely (diagnostics).
    pub fn last_silent_frame(&self) -> bool {
        self.last_silent
    }

    /// Changes residual-noise aggressiveness mid-stream.
    pub fn set_cleanup(&mut self, cleanup: Cleanup) {
        self.cleanup = cleanup;
    }

    /// Switches suppression off (raw microphone) or back on. The model keeps
    /// running while bypassed so its state stays current and toggling is
    /// seamless; only the dry path is selected.
    pub fn set_bypass(&mut self, bypass: bool) {
        if self.bypass == bypass {
            return;
        }
        self.bypass = bypass;
        if !bypass {
            self.gate.reset();
            self.makeup_last = self.level.gain();
        }
    }

    /// Processes one 480-sample frame, writing the cleaned frame to `out`.
    pub fn process(&mut self, frame: &[f32; FRAME_SIZE], out: &mut [f32; FRAME_SIZE]) {
        self.dry48.extend(frame);
        self.in48.extend_from_slice(frame);
        while self.in48.len() >= 3 * HOP {
            let chunk: Vec<f32> = self.in48.drain(..3 * HOP).collect();
            self.run_hop(&chunk);
        }
        // Both FIFOs are pulled every sample so they stay rate-matched even
        // while bypassed; only the selected one reaches the output.
        for sample in out.iter_mut() {
            let wet = self.out48.pop_front().unwrap_or(0.0);
            let dry = self.dry48.pop_front().unwrap_or(0.0);
            *sample = if self.bypass { dry } else { wet };
        }
    }

    /// Runs one 16 ms hop: 768 samples in at 48 kHz -> 768 samples out.
    fn run_hop(&mut self, chunk: &[f32]) {
        let mut hop = [0.0f32; HOP];
        self.decimator.process(chunk, &mut hop);
        self.stft.push_hop(&hop);
        self.last_vad = self.model_frame();
        self.last_silent = self.last_vad < 0.02;

        // The block emitted now belongs to the previous hop's audio.
        let dry_ms = mean_square(&self.prev_hop);
        let emitted = self.ola.push(&self.stft.synth_frame());
        let wet_ms = emitted.as_ref().map(|block| mean_square(block)).unwrap_or(0.0);

        if self.frames >= MATCH_WARMUP_FRAMES && self.have_prev {
            if self.vad_floor <= 0.0 {
                self.vad_floor = dry_ms.max(1e-12);
            } else if dry_ms < self.vad_floor {
                self.vad_floor += (dry_ms - self.vad_floor) * 0.05;
            } else {
                self.vad_floor += (dry_ms - self.vad_floor) * 0.0005;
            }
            // The matcher follows speech only: the input must be clearly above the
            // tracked floor *and* the model must see voice. Transient room noise
            // clears the floor check but not the mask, and must not ratchet the
            // makeup up in a quiet room.
            if self.last_vad > 0.5
                && dry_ms > self.vad_floor * VAD_MARGIN
                && dry_ms > 1e-9
            {
                self.level.observe(dry_ms, wet_ms);
            }
        }

        let target = target_gain(self.cleanup, self.last_vad);
        let gate_start = self.gate.gain;
        self.gate.update(target);
        let gate_step = (self.gate.gain - gate_start) / (3 * HOP - 1) as f32;
        let makeup_start = self.makeup_last;
        let makeup_end = self.level.gain();
        self.makeup_last = makeup_end;
        let makeup_step = (makeup_end - makeup_start) / (3 * HOP - 1) as f32;

        if let Some(block) = emitted {
            self.interpolator.process(&block, &mut |i, sample| {
                let gain = (gate_start + gate_step * i as f32) * (makeup_start + makeup_step * i as f32);
                self.out48.push_back((sample * gain).clamp(-1.0, 1.0));
            });
        } else {
            // First frame: the block before it does not exist. The FIFO
            // prefill covers this hop.
        }

        self.prev_hop = hop;
        self.have_prev = true;
        self.frames += 1;
    }

    /// Runs the network on the current spectrum and fills the synthesis
    /// spectrum. Returns the mean mask value of the frame.
    fn model_frame(&mut self) -> f32 {
        let Self {
            model,
            conv_cache,
            tfa_cache,
            inter_cache,
            stft,
            ..
        } = self;
        let spectrum: Vec<Complex32> = stft.spectrum().to_vec();
        let mut mix = Vec::with_capacity(BINS * 2);
        for value in &spectrum {
            mix.push(value.re);
            mix.push(value.im);
        }
        let mix = tract_ndarray::Array4::<f32>::from_shape_vec((1, BINS, 1, 2), mix)
            .expect("spectrum shape");
        let conv = std::mem::replace(
            conv_cache,
            Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, CONV_CACHE))),
        );
        let tfa = std::mem::replace(
            tfa_cache,
            Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, TFA_CACHE))),
        );
        let inter = std::mem::replace(
            inter_cache,
            Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, INTER_CACHE))),
        );
        let outputs = model
            .run(tvec![
                Tensor::from(mix).into(),
                conv.into(),
                tfa.into(),
                inter.into(),
            ])
            .expect("UL-UNAS frame runs");
        *conv_cache = outputs[1].clone().into_tensor();
        *tfa_cache = outputs[2].clone().into_tensor();
        *inter_cache = outputs[3].clone().into_tensor();

        let enh = outputs[0]
            .to_plain_array_view::<f32>()
            .expect("enhanced spectrum");
        let mut mask_sum = 0.0f32;
        let mut mask_count = 0usize;
        let synth = stft.synth_frame_mut();
        for (bin, target) in synth.iter_mut().enumerate() {
            let re = enh[[0, bin, 0, 0]];
            let im = enh[[0, bin, 0, 1]];
            let input = spectrum[bin].norm();
            if input > 1e-6 {
                mask_sum += (re * re + im * im).sqrt() / input;
                mask_count += 1;
            }
            *target = Complex32::new(re, im);
        }
        if mask_count == 0 {
            return 0.0;
        }
        (mask_sum / mask_count as f32).clamp(0.0, 1.0)
    }
}

fn mean_square(samples: &[f32]) -> f32 {
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    sum / samples.len().max(1) as f32
}

/// Windowed-sinc low-pass taps, DC-normalized.
fn lowpass_taps(rate: f64, cutoff: f64, len: usize) -> Vec<f32> {
    let half = (len - 1) as f64 / 2.0;
    let fc = cutoff / rate;
    let mut taps: Vec<f32> = (0..len)
        .map(|n| {
            let x = n as f64 - half;
            let sinc = if x == 0.0 {
                2.0 * fc
            } else {
                (std::f64::consts::TAU * fc * x).sin() / (std::f64::consts::PI * x)
            };
            let w = 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / (len - 1) as f64).cos();
            (sinc * w) as f32
        })
        .collect();
    let sum: f32 = taps.iter().sum();
    for tap in &mut taps {
        *tap /= sum;
    }
    taps
}

/// 48 kHz -> 16 kHz polyphase decimator (every third tap of a 63-tap filter).
struct Decimator {
    taps: Vec<f32>,
    hist: VecDeque<f32>,
    phase: usize,
}

impl Decimator {
    fn new() -> Self {
        Self {
            taps: lowpass_taps(48_000.0, 7_400.0, 63),
            hist: VecDeque::from(vec![0.0; 63]),
            phase: 0,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut [f32; HOP]) {
        let mut written = 0;
        for &sample in input {
            self.hist.push_front(sample);
            self.hist.pop_back();
            if self.phase == 0 && written < HOP {
                let mut acc = 0.0f32;
                for (tap, value) in self.taps.iter().zip(self.hist.iter()) {
                    acc += tap * value;
                }
                out[written] = acc;
                written += 1;
            }
            self.phase = (self.phase + 1) % 3;
        }
    }
}

/// 16 kHz -> 48 kHz polyphase interpolator, three phases of 16 taps each.
struct Interpolator {
    phases: [Vec<f32>; 3],
    hist: VecDeque<f32>,
}

impl Interpolator {
    fn new() -> Self {
        const TAPS: usize = 16;
        let delay = (TAPS - 1) as f32 / 2.0;
        let fc = 7_400.0 / MODEL_RATE as f32;
        let mut phases = [vec![0.0; TAPS], vec![0.0; TAPS], vec![0.0; TAPS]];
        for (p, taps) in phases.iter_mut().enumerate() {
            for (k, tap) in taps.iter_mut().enumerate() {
                let d = k as f32 - delay + p as f32 / 3.0;
                let sinc = if d == 0.0 {
                    2.0 * fc
                } else {
                    (std::f32::consts::TAU * fc * d).sin() / (std::f32::consts::PI * d)
                };
                let w = 0.5 - 0.5 * (std::f32::consts::TAU * k as f32 / (TAPS - 1) as f32).cos();
                *tap = sinc * w;
            }
            let sum: f32 = taps.iter().sum();
            for tap in taps.iter_mut() {
                *tap /= sum;
            }
        }
        Self {
            phases,
            hist: VecDeque::from(vec![0.0; TAPS]),
        }
    }

    fn process(&mut self, input: &[f32; HOP], emit: &mut impl FnMut(usize, f32)) {
        let mut index = 0;
        for &sample in input {
            self.hist.push_front(sample);
            self.hist.pop_back();
            for phase in &self.phases {
                let mut acc = 0.0f32;
                for (tap, value) in phase.iter().zip(self.hist.iter()) {
                    acc += tap * value;
                }
                emit(index, acc);
                index += 1;
            }
        }
    }
}

/// Analysis/synthesis STFT state for the 16 kHz path.
struct Stft {
    hist: Vec<f32>,
    window: Vec<f32>,
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    spectrum: Vec<Complex32>,
    synth: Vec<Complex32>,
    time: Vec<f32>,
}

impl Stft {
    fn new() -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let forward = planner.plan_fft_forward(N_FFT);
        let inverse = planner.plan_fft_inverse(N_FFT);
        let window: Vec<f32> = (0..N_FFT)
            .map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / N_FFT as f32).cos())
            .collect();
        Self {
            hist: vec![0.0; N_FFT],
            window,
            forward,
            inverse,
            spectrum: vec![Complex32::new(0.0, 0.0); BINS],
            synth: vec![Complex32::new(0.0, 0.0); BINS],
            time: vec![0.0; N_FFT],
        }
    }

    fn push_hop(&mut self, hop: &[f32; HOP]) {
        self.hist.copy_within(HOP.., 0);
        self.hist[N_FFT - HOP..].copy_from_slice(hop);
        for (slot, &sample) in self.time.iter_mut().zip(&self.hist) {
            *slot = sample;
        }
        for (slot, &w) in self.time.iter_mut().zip(&self.window) {
            *slot *= w;
        }
        self.forward
            .process(&mut self.time, &mut self.spectrum)
            .expect("forward FFT");
    }

    fn spectrum(&self) -> &[Complex32] {
        &self.spectrum
    }

    fn synth_frame_mut(&mut self) -> &mut [Complex32] {
        &mut self.synth
    }

    /// Inverse of the current synthesis spectrum: 512 samples, 1/N scaled and
    /// windowed.
    fn synth_frame(&mut self) -> Vec<f32> {
        self.inverse
            .process(&mut self.synth, &mut self.time)
            .expect("inverse FFT");
        let scale = 1.0 / N_FFT as f32;
        self.time
            .iter()
            .zip(&self.window)
            .map(|(sample, w)| sample * scale * w)
            .collect()
    }
}

/// Overlap-add of the windowed synthesis frames; emits one hop per frame.
struct Ola {
    acc: [f32; HOP],
    envelope: [f32; HOP],
    first: bool,
}

impl Ola {
    fn new() -> Self {
        let window: Vec<f32> = (0..N_FFT)
            .map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / N_FFT as f32).cos())
            .collect();
        let mut envelope = [0.0f32; HOP];
        for (n, value) in envelope.iter_mut().enumerate() {
            *value = window[n] * window[n] + window[n + HOP] * window[n + HOP];
        }
        Self {
            acc: [0.0; HOP],
            envelope,
            first: true,
        }
    }

    fn push(&mut self, frame: &[f32]) -> Option<[f32; HOP]> {
        debug_assert_eq!(frame.len(), N_FFT);
        for (slot, &sample) in self.acc.iter_mut().zip(&frame[..HOP]) {
            *slot += sample;
        }
        if self.first {
            self.first = false;
            self.acc.copy_from_slice(&frame[HOP..]);
            return None;
        }
        let mut out = [0.0f32; HOP];
        for (o, (acc, env)) in out.iter_mut().zip(self.acc.iter().zip(&self.envelope)) {
            *o = *acc / env.max(1e-9);
        }
        self.acc.copy_from_slice(&frame[HOP..]);
        Some(out)
    }
}

/// Frame-rate gain smoother for the residual expander.
struct Expander {
    gain: f32,
    attack: f32,
    release: f32,
    hold_left: usize,
}

/// How long the gate keeps its gain after the VAD drops (10 frames, 160 ms).
const GATE_HOLD_FRAMES: usize = 10;

impl Expander {
    fn new() -> Self {
        // 16 ms model frames: open over ~6 ms, close over ~250 ms.
        Self {
            gain: 1.0,
            attack: 1.0 - (-16.0f32 / 6.0).exp(),
            release: 1.0 - (-16.0f32 / 250.0).exp(),
            hold_left: 0,
        }
    }

    fn reset(&mut self) {
        self.gain = 1.0;
        self.hold_left = 0;
    }

    fn update(&mut self, target: f32) {
        if target >= self.gain {
            self.hold_left = GATE_HOLD_FRAMES;
            self.gain += (target - self.gain) * self.attack;
            return;
        }
        if self.hold_left > 0 {
            self.hold_left -= 1;
            return;
        }
        self.gain += (target - self.gain) * self.release;
    }
}

/// Slow speech-level matcher.
///
/// The model keeps speech intelligible but not always at the captured level.
/// This compares the long-term power of speech in and out and corrects the
/// difference, so the listener hears the same loudness. Deliberately slow so
/// it follows the voice, not syllables.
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

    fn observe(&mut self, input_ms: f32, output_ms: f32) {
        if input_ms <= 1e-10 || output_ms <= 1e-14 {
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
            self.makeup = target(input_ms, output_ms);
            return;
        }
        self.input_ms += (input_ms - self.input_ms) * MATCH_SMOOTHING;
        self.output_ms += (output_ms - self.output_ms) * MATCH_SMOOTHING;
        let target = target(self.input_ms, self.output_ms);
        self.makeup += (target - self.makeup) * MATCH_GAIN_SMOOTHING;
    }
}

/// Gate target from the model's mask.
fn target_gain(cleanup: Cleanup, mask: f32) -> f32 {
    let (close, open, floor_db) = match cleanup {
        Cleanup::Light => return 1.0,
        Cleanup::Standard => (0.20, 0.60, -8.0),
        Cleanup::Strong => (0.30, 0.70, -18.0),
    };
    let openness = ((mask - close) / (open - close)).clamp(0.0, 1.0);
    10f32.powf(floor_db * (1.0 - openness) / 20.0)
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
    fn model_matches_onnx_runtime_reference() {
        let mix: Vec<f32> = include_bytes!("../assets/ulunas/parity_mix.bin")
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let reference: Vec<f32> = include_bytes!("../assets/ulunas/parity_out.bin")
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let model = load_model().expect("model loads");
        let mut conv = Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, CONV_CACHE)));
        let mut tfa = Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, TFA_CACHE)));
        let mut inter = Tensor::from(tract_ndarray::Array2::<f32>::zeros((1, INTER_CACHE)));
        let frames = mix.len() / (BINS * 2);
        for frame in 0..frames {
            let values = mix[frame * BINS * 2..(frame + 1) * BINS * 2].to_vec();
            let mix = tract_ndarray::Array4::<f32>::from_shape_vec((1, BINS, 1, 2), values)
                .expect("shape");
            let outputs = model
                .run(tvec![
                    Tensor::from(mix).into(),
                    conv.into(),
                    tfa.into(),
                    inter.into(),
                ])
                .expect("runs");
            conv = outputs[1].clone().into_tensor();
            tfa = outputs[2].clone().into_tensor();
            inter = outputs[3].clone().into_tensor();
            let enh = outputs[0]
                .to_plain_array_view::<f32>()
                .expect("output");
            let flat = enh.as_slice().expect("contiguous");
            for (i, &value) in flat.iter().enumerate() {
                let expected = reference[frame * BINS * 2 + i];
                assert!(
                    (value - expected).abs() < 1e-4,
                    "frame {frame} bin {i}: {value} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn decimator_keeps_voice_and_rejects_aliasing() {
        let rate = 48_000.0f32;
        for (freq, low, high) in [(1_000.0f32, 0.9f32, 0.0f32), (15_000.0, 0.0, 0.05)] {
            let mut decimator = Decimator::new();
            let input: Vec<f32> = (0..48_000)
                .map(|i| (i as f32 * freq * std::f32::consts::TAU / rate).sin())
                .collect();
            let mut out = Vec::new();
            for chunk in input.chunks_exact(768) {
                let mut hop = [0.0f32; HOP];
                decimator.process(chunk, &mut hop);
                out.extend_from_slice(&hop);
            }
            let level = rms(&out[1_000..]) * 2.0_f32.sqrt();
            if high > 0.0 {
                assert!(level < high, "{freq} Hz aliased at {level}");
            } else {
                assert!(level > low, "{freq} Hz lost at {level}");
            }
        }
    }

    #[test]
    fn stft_roundtrip_reconstructs() {
        let mut stft = Stft::new();
        let mut ola = Ola::new();
        let mut seed = 0x9E37_79B9u32;
        let input: Vec<f32> = (0..HOP * 40)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as f32 / 32768.0 - 1.0
            })
            .collect();
        let mut output = Vec::new();
        for hop in input.chunks_exact(HOP) {
            let mut hop_array = [0.0f32; HOP];
            hop_array.copy_from_slice(hop);
            stft.push_hop(&hop_array);
            let spectrum = stft.spectrum().to_vec();
            stft.synth.copy_from_slice(&spectrum);
            let frame = stft.synth_frame();
            if let Some(block) = ola.push(&frame) {
                output.extend_from_slice(&block);
            }
        }
        assert_eq!(output.len(), input.len() - HOP);
        let start = 4 * HOP;
        let end = output.len() - 2 * HOP;
        let error: f32 = input[start..end]
            .iter()
            .zip(&output[start..end])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(error < 1e-4, "roundtrip error {error}");
    }

    #[test]
    fn bypass_passes_the_microphone_delayed() {
        let input: Vec<f32> = (0..FRAME_SIZE * 20)
            .map(|i| ((i as f32) * 0.01).sin() * 0.3)
            .collect();
        let mut denoiser = Denoiser::new(Cleanup::Standard);
        denoiser.set_bypass(true);
        let output = run(&mut denoiser, &input);
        for i in 0..output.len() {
            let expected = if i >= DELAY { input[i - DELAY] } else { 0.0 };
            assert!(
                (output[i] - expected).abs() < 1e-6,
                "sample {i}: {} vs {expected}",
                output[i]
            );
        }
    }

    #[test]
    fn output_is_continuous_after_warmup() {
        let input = fan_noise(0.02, 200);
        let mut denoiser = Denoiser::new(Cleanup::Light);
        let output = run(&mut denoiser, &input);
        let start = 24_000;
        let mut run = 0usize;
        let mut longest = 0usize;
        for sample in &output[start..] {
            assert!(sample.is_finite(), "non-finite sample");
            if *sample == 0.0 {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        assert!(longest < 32, "{longest} silent samples in the output stream");
        let level = rms(&output[start..]);
        assert!(level > 1e-7, "output vanished, rms {level}");
    }

    #[test]
    fn suppresses_fan_noise() {
        let input = fan_noise(0.02, 200);
        let output = run(&mut Denoiser::new(Cleanup::Standard), &input);
        let before = rms(&input[FRAME_SIZE * 80..]);
        let after = rms(&output[FRAME_SIZE * 80..]);
        assert!(
            after < before * 0.7,
            "noise not suppressed enough: {after} vs {before}"
        );
    }

    #[test]
    fn keeps_a_voiced_signal() {
        let signal = voiced_signal(200);
        let output = run(&mut Denoiser::new(Cleanup::Standard), &signal);
        let before = rms(&signal[FRAME_SIZE * 80..]);
        let after = rms(&output[FRAME_SIZE * 80..]);
        assert!(
            after > before * 0.15,
            "voiced signal destroyed: {after} vs {before}"
        );
    }

    #[test]
    fn gate_follows_voice_activity() {
        let mut gate = Expander::new();
        for _ in 0..10 {
            gate.update(1.0);
        }
        for _ in 0..10 {
            gate.update(0.05);
        }
        assert!(gate.gain > 0.95, "dipped to {}", gate.gain);
        for _ in 0..60 {
            gate.update(0.05);
        }
        assert!(gate.gain < 0.2, "stuck at {}", gate.gain);
    }

    #[test]
    fn gate_holds_through_short_dips() {
        let mut gate = Expander::new();
        for _ in 0..10 {
            gate.update(1.0);
        }
        for _ in 0..8 {
            gate.update(0.05);
        }
        assert!(gate.gain > 0.95, "dipped to {}", gate.gain);
        for _ in 0..60 {
            gate.update(0.05);
        }
        assert!(gate.gain < 0.2, "stuck at {}", gate.gain);
    }

    #[test]
    fn level_matcher_lifts_and_trims_speech() {
        let mut matcher = LevelMatcher::new();
        for _ in 0..400 {
            matcher.observe(0.01, 0.0025);
        }
        assert!(
            (matcher.gain() - 2.0).abs() < 0.05,
            "lifted to {}",
            matcher.gain()
        );

        let mut matcher = LevelMatcher::new();
        for _ in 0..400 {
            matcher.observe(0.0025, 0.01);
        }
        assert!(
            (matcher.gain() - 0.5).abs() < 0.02,
            "trimmed to {}",
            matcher.gain()
        );
    }

    #[test]
    fn output_speech_loudness_matches_input() {
        let frames = 900;
        let signal = voiced_signal(frames);
        let mut denoiser = Denoiser::new(Cleanup::Light);
        let output = run(&mut denoiser, &signal);
        let skip = FRAME_SIZE * 600;
        let before = rms(&signal[skip..]);
        let after = rms(&output[skip..]);
        let delta_db = 20.0 * (after / before).log10();
        assert!(
            delta_db.abs() < 2.0,
            "loudness moved {delta_db:.2} dB (makeup {:.2})",
            denoiser.makeup_gain()
        );
    }
}