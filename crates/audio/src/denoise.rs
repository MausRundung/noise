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
//! 4. A residual gate driven by the model's mask *and* the dry level above
//!    the tracked noise floor, so pauses are silent instead of carrying the
//!    model's noise bed. [`Cleanup`] sets how deep it goes (Light −6 dB,
//!    Standard −16 dB, Strong −28 dB); the hangover keeps it off speech, and
//!    the gate only opens when both the mask and the level say "speech".
//! 5. A slow loudness matcher: speech power out is kept equal to speech power
//!    in, so suppression never changes the level.
//!
//! Bypass passes the microphone through untouched, delayed by the same amount
//! as the model path so toggling never shifts timing.

use std::collections::VecDeque;
use std::sync::Arc;

use noisejd_core::Cleanup;
use noisejd_model::{FrameSpec, SAMPLE_RATE, Window};
use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use tract_onnx::prelude::Tensor;

/// Engine frame: 10 ms at 48 kHz.
pub const FRAME_SIZE: usize = 480;

/// Frames the loudness matcher ignores after start-up, while the model's
/// recurrent state settles.
const MATCH_WARMUP_FRAMES: u32 = 50;
/// Output FIFO working length, in 48 kHz samples.
const FIFO_PREFILL: usize = 960;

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

/// Streaming model wrapper behind the engine's 48 kHz, 480-sample API.
///
/// The STFT sizes, window, hop and model rate all come from the model's own
/// [`FrameSpec`], so UL-UNAS, GTCRN, FastEnhancer and DPDFNet run through the
/// same chain. Models at 48 kHz skip the resampler entirely.
pub struct Denoiser {
    model: noisejd_model::Loaded,
    caches: Vec<Tensor>,
    spec: FrameSpec,
    /// 48 kHz samples per model hop (3:1 when the model runs at 16 kHz).
    chunk48: usize,
    decimator: Option<Decimator>,
    interpolator: Option<Interpolator>,
    /// 48 kHz input not yet formed into a model hop.
    in48: Vec<f32>,
    /// Wet output waiting for the 48 kHz puller.
    out48: VecDeque<f32>,
    /// Dry input, held back by [`Denoiser::delay`] so bypass matches the wet
    /// timing.
    dry48: VecDeque<f32>,
    stft: Stft,
    ola: Ola,
    /// The model hop that the next synthesis block will correspond to.
    prev_hop: Vec<f32>,
    have_prev: bool,
    gate: Expander,
    level: LevelMatcher,
    makeup_last: f32,
    cleanup: Cleanup,
    bypass: bool,
    frames: u32,
    vad_floor: f32,
    /// Fast-tracking floor for the residual gate (10 ms - 1 s).
    gate_floor: f32,
    /// Model mask of the hop the next emitted block belongs to.
    prev_vad: f32,
    last_vad: f32,
    last_silent: bool,
}

impl Denoiser {
    /// Loads the compiled-in checkpoint. The embedded model is a build
    /// artifact; a load failure is fatal rather than a runtime condition.
    pub fn new(cleanup: Cleanup) -> Self {
        let model = noisejd_model::resolve(None).expect("UL-UNAS model loads");
        Self::with_model(model, cleanup)
    }

    /// Wraps an already validated model (built-in or user supplied).
    pub fn with_model(model: noisejd_model::Loaded, cleanup: Cleanup) -> Self {
        let spec = model.spec();
        let caches = model.new_caches();
        let ratio = 48_000 / spec.rate;
        let chunk48 = spec.hop * ratio;
        let delay = chunk48 * 2 + FIFO_PREFILL;
        let (decimator, interpolator) = if ratio == 1 {
            (None, None)
        } else {
            (Some(Decimator::new()), Some(Interpolator::new()))
        };
        Self {
            spec,
            chunk48,
            decimator,
            interpolator,
            caches,
            in48: Vec::with_capacity(chunk48),
            out48: VecDeque::from(vec![0.0; FIFO_PREFILL]),
            dry48: VecDeque::from(vec![0.0; delay]),
            stft: Stft::new(spec.n_fft, spec.hop, spec.window),
            ola: Ola::new(spec.n_fft, spec.hop, spec.window),
            prev_hop: vec![0.0; spec.hop],
            have_prev: false,
            gate: Expander::new(),
            level: LevelMatcher::new(),
            makeup_last: 1.0,
            cleanup,
            bypass: false,
            frames: 0,
            vad_floor: 0.0,
            gate_floor: 0.0,
            prev_vad: 0.0,
            last_vad: 0.0,
            last_silent: false,
            model,
        }
    }

    /// STFT settings of the model in use.
    pub fn spec(&self) -> FrameSpec {
        self.spec
    }

    /// Total latency of the wet path in 48 kHz samples; the dry path is held
    /// back by the same amount so bypass is time-aligned.
    pub fn delay(&self) -> usize {
        self.chunk48 * 2 + FIFO_PREFILL
    }

    /// Id of the model in use (registry id).
    pub fn model_id(&self) -> &str {
        self.model.id()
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
        while self.in48.len() >= self.chunk48 {
            let chunk: Vec<f32> = self.in48.drain(..self.chunk48).collect();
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

    /// Runs one model hop: `chunk48` samples in at 48 kHz -> the same number
    /// out through the output FIFO.
    fn run_hop(&mut self, chunk: &[f32]) {
        let mut hop = vec![0.0f32; self.spec.hop];
        match &mut self.decimator {
            Some(decimator) => decimator.process(chunk, &mut hop),
            None => hop.copy_from_slice(chunk),
        }
        self.stft.push_hop(&hop);
        self.last_vad = self.model_frame();
        self.last_silent = self.last_vad < 0.02;

        // The block emitted now belongs to the previous hop's audio.
        let dry_ms = mean_square(&self.prev_hop);
        let emitted = self.ola.push(&self.stft.synth_frame());
        let wet_ms = emitted.as_ref().map(|block| mean_square(block)).unwrap_or(0.0);

        // Gate-side noise floor: fast down, slow up, so syllable dips keep it
        // at the true room-noise level.
        if self.have_prev {
            if self.gate_floor <= 0.0 {
                self.gate_floor = dry_ms.max(1e-12);
            } else if dry_ms < self.gate_floor {
                self.gate_floor += (dry_ms - self.gate_floor) * 0.1;
            } else {
                self.gate_floor += (dry_ms - self.gate_floor) * 0.0005;
            }
        }
        // How far the (aligned) dry hop rises above the floor: 0 at the floor,
        // 1 from ~6 dB up. Hiss alone never opens this.
        let energy_open = if self.gate_floor > 0.0 {
            ((dry_ms / self.gate_floor - 1.0) / (VAD_MARGIN - 1.0)).clamp(0.0, 1.0)
        } else {
            1.0
        };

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
            if self.prev_vad > 0.5
                && dry_ms > self.vad_floor * VAD_MARGIN
                && dry_ms > 1e-9
            {
                self.level.observe(dry_ms, wet_ms);
            }
        }

        let target = target_gain(self.cleanup, energy_open, self.prev_vad);
        let gate_start = self.gate.gain;
        self.gate.update(target);
        let gate_step = (self.gate.gain - gate_start) / (self.chunk48 - 1).max(1) as f32;
        let makeup_start = self.makeup_last;
        let makeup_end = self.level.gain();
        self.makeup_last = makeup_end;
        let makeup_step = (makeup_end - makeup_start) / (self.chunk48 - 1).max(1) as f32;

        if let Some(block) = emitted {
            let out48 = &mut self.out48;
            let mut push = |index: usize, sample: f32| {
                let gain = (gate_start + gate_step * index as f32)
                    * (makeup_start + makeup_step * index as f32);
                out48.push_back((sample * gain).clamp(-1.0, 1.0));
            };
            match &mut self.interpolator {
                Some(interpolator) => interpolator.process(&block, &mut push),
                None => {
                    for (index, &sample) in block.iter().enumerate() {
                        push(index, sample);
                    }
                }
            }
        } else {
            // First frame: the block before it does not exist. The FIFO
            // prefill covers this hop.
        }

        self.prev_hop.copy_from_slice(&hop);
        self.prev_vad = self.last_vad;
        self.have_prev = true;
        self.frames += 1;
    }

    /// Runs the network on the current spectrum and fills the synthesis
    /// spectrum. Returns the mean mask value of the frame.
    fn model_frame(&mut self) -> f32 {
        let bins = self.model.bins();
        let spectrum: Vec<Complex32> = self.stft.spectrum().to_vec();
        let mut mix = Vec::with_capacity(bins * 2);
        for value in &spectrum {
            mix.push(value.re);
            mix.push(value.im);
        }
        let enhanced = self
            .model
            .run(&mix, &mut self.caches)
            .expect("model runs one frame");
        let mut mask_sum = 0.0f32;
        let mut mask_count = 0usize;
        let synth = self.stft.synth_frame_mut();
        for (bin, target) in synth.iter_mut().enumerate() {
            let re = enhanced[bin * 2];
            let im = enhanced[bin * 2 + 1];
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

    fn process(&mut self, input: &[f32], out: &mut [f32]) {
        let mut written = 0;
        for &sample in input {
            self.hist.push_front(sample);
            self.hist.pop_back();
            if self.phase == 0 && written < out.len() {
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
        let fc = 7_400.0 / SAMPLE_RATE as f32;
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

    fn process(&mut self, input: &[f32], emit: &mut impl FnMut(usize, f32)) {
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

/// Analysis/synthesis window samples.
fn window_samples(kind: Window, len: usize) -> Vec<f32> {
    match kind {
        Window::Vorbis => {
            let half = len as f32 / 2.0;
            (0..len)
                .map(|n| {
                    let inner = (0.5 * std::f32::consts::PI * (n as f32 + 0.5) / half).sin();
                    (0.5 * std::f32::consts::PI * inner * inner).sin()
                })
                .collect()
        }
        Window::Hann | Window::SqrtHann => {
            let hann: Vec<f32> = (0..len)
                .map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / len as f32).cos())
                .collect();
            if kind == Window::SqrtHann {
                hann.iter().map(|value| value.max(0.0).sqrt()).collect()
            } else {
                hann
            }
        }
    }
}

/// Analysis/synthesis STFT state for the model's frame spec.
struct Stft {
    hop: usize,
    hist: Vec<f32>,
    window: Vec<f32>,
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    spectrum: Vec<Complex32>,
    synth: Vec<Complex32>,
    time: Vec<f32>,
}

impl Stft {
    fn new(n_fft: usize, hop: usize, kind: Window) -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let forward = planner.plan_fft_forward(n_fft);
        let inverse = planner.plan_fft_inverse(n_fft);
        Self {
            hop,
            hist: vec![0.0; n_fft],
            window: window_samples(kind, n_fft),
            forward,
            inverse,
            spectrum: vec![Complex32::new(0.0, 0.0); n_fft / 2 + 1],
            synth: vec![Complex32::new(0.0, 0.0); n_fft / 2 + 1],
            time: vec![0.0; n_fft],
        }
    }

    fn push_hop(&mut self, hop: &[f32]) {
        debug_assert_eq!(hop.len(), self.hop);
        let n_fft = self.hist.len();
        self.hist.copy_within(self.hop.., 0);
        self.hist[n_fft - self.hop..].copy_from_slice(hop);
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

    /// Inverse of the current synthesis spectrum: one window, 1/N scaled and
    /// windowed again.
    fn synth_frame(&mut self) -> Vec<f32> {
        // Real-input FFTs require DC and Nyquist to be purely real; some
        // models (DPDFNet) do not enforce it themselves.
        if let Some(first) = self.synth.first_mut() {
            first.im = 0.0;
        }
        if let Some(last) = self.synth.last_mut() {
            last.im = 0.0;
        }
        self.inverse
            .process(&mut self.synth, &mut self.time)
            .expect("inverse FFT");
        let scale = 1.0 / self.time.len() as f32;
        self.time
            .iter()
            .zip(&self.window)
            .map(|(sample, w)| sample * scale * w)
            .collect()
    }
}

/// Overlap-add of the windowed synthesis frames; emits one hop per frame once
/// enough frames overlap the current hop.
struct Ola {
    hop: usize,
    acc: Vec<f32>,
    envelope: Vec<f32>,
    warm: usize,
}

impl Ola {
    fn new(n_fft: usize, hop: usize, kind: Window) -> Self {
        let window = window_samples(kind, n_fft);
        let envelope = (0..hop)
            .map(|n| {
                window
                    .iter()
                    .skip(n)
                    .step_by(hop)
                    .map(|w| w * w)
                    .sum::<f32>()
            })
            .collect();
        Self {
            hop,
            acc: vec![0.0; n_fft],
            envelope,
            warm: 0,
        }
    }

    fn push(&mut self, frame: &[f32]) -> Option<Vec<f32>> {
        debug_assert_eq!(frame.len(), self.acc.len());
        for (slot, &sample) in self.acc.iter_mut().zip(frame) {
            *slot += sample;
        }
        self.warm += 1;
        let out = if self.warm * self.hop >= self.acc.len() {
            let block = (0..self.hop)
                .map(|n| self.acc[n] / self.envelope[n].max(1e-9))
                .collect();
            Some(block)
        } else {
            None
        };
        let n_fft = self.acc.len();
        self.acc.copy_within(self.hop.., 0);
        self.acc[n_fft - self.hop..].fill(0.0);
        out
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

/// Residual gate target.
///
/// The model removes most noise but keeps a floor; this gate mutes that floor
/// in pauses. Both signals must indicate speech for the gate to open: the
/// model mask and the dry level above the tracked noise floor. A model whose
/// mask stays open on hiss therefore can no longer hold the gate open; steady
/// noise never rises over the floor and stays gated.
fn target_gain(cleanup: Cleanup, energy_open: f32, mask: f32) -> f32 {
    let (close, open, floor_db) = match cleanup {
        Cleanup::Light => (0.15, 0.50, -6.0),
        Cleanup::Standard => (0.20, 0.60, -16.0),
        Cleanup::Strong => (0.30, 0.70, -28.0),
    };
    let mask_open = ((mask - close) / (open - close)).clamp(0.0, 1.0);
    let openness = energy_open * mask_open;
    10f32.powf(floor_db * (1.0 - openness) / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use noisejd_model::{BINS, HOP, N_FFT};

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
        let (mix_bytes, reference_bytes) = noisejd_model::builtin_parity();
        let mix: Vec<f32> = mix_bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let reference: Vec<f32> = reference_bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let model = noisejd_model::resolve(None).expect("model loads");
        let mut caches = model.new_caches();
        let frames = mix.len() / (BINS * 2);
        for frame in 0..frames {
            let values = &mix[frame * BINS * 2..(frame + 1) * BINS * 2];
            let enhanced = model.run(values, &mut caches).expect("runs");
            for (i, &value) in enhanced.iter().enumerate() {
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
                let mut hop = vec![0.0f32; HOP];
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
        let mut stft = Stft::new(N_FFT, HOP, Window::Hann);
        let mut ola = Ola::new(N_FFT, HOP, Window::Hann);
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
        let delay = denoiser.delay();
        for i in 0..output.len() {
            let expected = if i >= delay { input[i - delay] } else { 0.0 };
            assert!(
                (output[i] - expected).abs() < 1e-6,
                "sample {i}: {} vs {expected}",
                output[i]
            );
        }
    }

    #[test]
    fn residual_gate_needs_both_signals() {
        // Hiss: mask open but level at the floor -> floor gain per preset.
        assert!((target_gain(Cleanup::Light, 0.0, 0.9) - 0.5012).abs() < 1e-3);
        assert!((target_gain(Cleanup::Standard, 0.0, 0.9) - 0.1585).abs() < 1e-3);
        assert!((target_gain(Cleanup::Strong, 0.0, 0.9) - 0.0398).abs() < 1e-3);
        // Speech: both signals high -> fully open.
        for cleanup in [Cleanup::Light, Cleanup::Standard, Cleanup::Strong] {
            assert!((target_gain(cleanup, 1.0, 0.9) - 1.0).abs() < 1e-6);
        }
        // Loud but the model sees no voice (keyboard burst): stays gated.
        assert!(target_gain(Cleanup::Standard, 1.0, 0.05) < 0.2);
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