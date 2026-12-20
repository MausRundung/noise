//! Device enumeration, stream ownership and the single audio thread.
//!
//! The UI talks to [`AudioHandle`] only: commands go over a channel to one
//! control thread that owns both WASAPI endpoints, the denoiser and all
//! buffering. Capture and render are serviced on that same thread, the way a
//! JUCE audio callback services both directions, so the process needs no
//! per-stream threads. Opening a device blocks on COM and WASAPI and therefore
//! never runs on the UI thread.

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noisejd_core::{Cleanup, RecordCategory};
use thiserror::Error;

use crate::denoise::Denoiser;
use crate::level::LevelMeter;
use crate::recorder;
use crate::resample::Resampler;
use crate::ring::AudioRing;
use crate::{FRAME, RATE};

use backend::Streams;

/// Audio kept in the ring between capture and render (20 ms). The microphone
/// and the virtual cable run on separate clocks and deliver in independent
/// packets; without this margin, any phase slip between the two packet trains
/// reaches the cable as a dropped packet — an audible gap every time the two
/// clocks beat.
const TARGET_DEPTH: usize = RATE as usize / 50;

/// Depth error around [`TARGET_DEPTH`] tolerated before one sample is slipped
/// in or out to follow the clock difference (10 ms).
const DEPTH_BAND: usize = RATE as usize / 100;

/// Errors from the audio engine.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AudioError {
    /// The host reports no usable device for that direction.
    #[error("no audio device available")]
    NoDevice,
    /// A device saved in the settings is no longer plugged in.
    #[error("audio device not found: {0}")]
    NotFound(String),
    /// VB-Audio Virtual Cable is not installed, so there is no microphone to
    /// render into.
    #[error("virtual microphone not found — run the Noise JD setup (it includes VB-CABLE) and restart Windows")]
    NoVirtualCable,
    /// Enumeration or configuration failed.
    #[error("audio device error: {0}")]
    Device(String),
    /// A stream failed to build, start or run.
    #[error("audio stream error: {0}")]
    Stream(String),
    /// The device's sample format is not handled.
    #[error("unsupported sample format: {0}")]
    UnsupportedFormat(String),
    /// Opening the devices took too long.
    #[error("timed out opening audio devices")]
    Timeout,
    /// The selected suppression model is missing or invalid.
    #[error("model: {0}")]
    Model(String),
    /// A dataset recording could not be started or written.
    #[error("recording: {0}")]
    Recording(String),
}

/// An enumerated audio endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Friendly name, also the identifier used in the settings.
    pub name: String,
    /// True when the system default for that direction.
    pub is_default: bool,
    /// Channels in the device's default configuration (0 when unknown).
    pub channels: u16,
    /// Sample rate of the default configuration (0 when unknown).
    pub sample_rate: u32,
}

/// What to open.
#[derive(Clone, Debug, Default)]
pub struct StartConfig {
    /// Capture device name (`None` = system default).
    pub input: Option<String>,
    /// Render device name (`None` = system default).
    pub output: Option<String>,
    /// Requested period in samples at 48 kHz (240 / 480 / 960).
    pub buffer_samples: u32,
    /// Registry id of the suppression model (`None` = built-in).
    pub model: Option<String>,
}

impl StartConfig {
    fn buffer(&self) -> u32 {
        if self.buffer_samples == 0 {
            480
        } else {
            self.buffer_samples.clamp(64, 4096)
        }
    }
}

/// Snapshot the UI renders from.
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// Both streams are open.
    pub running: bool,
    /// Last failure, shown until the next successful start.
    pub error: Option<String>,
    /// Capture endpoints seen at the last enumeration.
    pub inputs: Vec<DeviceInfo>,
    /// Render endpoints seen at the last enumeration.
    pub outputs: Vec<DeviceInfo>,
    /// Name of the open capture device.
    pub opened_input: Option<String>,
    /// Name of the open render device.
    pub opened_output: Option<String>,
    /// Registry id of the running suppression model.
    pub model: Option<String>,
    /// Active capture label (`None` = not recording).
    pub recording: Option<RecordCategory>,
}

/// Commands handled by the control thread.
enum Command {
    Start(StartConfig),
    Stop,
    TestTone,
    Enumerate,
    Record(RecordCategory),
    StopRecord,
    Shutdown,
}

struct Shared {
    input_level: LevelMeter,
    output_level: LevelMeter,
    bypass: AtomicBool,
    cleanup: AtomicU8,
    tone_frames: AtomicU32,
    underruns: AtomicU64,
    /// Active recording category (`0` = off), set by the control thread.
    record: AtomicU8,
    /// Dry 48 kHz samples captured since the clip started.
    record_frames: AtomicU64,
    /// Dry 48 kHz frames waiting to be written to the WAV.
    record_ring: AudioRing,
    ring: AudioRing,
    status: Mutex<Status>,
    status_rev: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            input_level: LevelMeter::new(),
            output_level: LevelMeter::new(),
            bypass: AtomicBool::new(false),
            cleanup: AtomicU8::new(Cleanup::Standard as u8),
            tone_frames: AtomicU32::new(0),
            underruns: AtomicU64::new(0),
            record: AtomicU8::new(0),
            record_frames: AtomicU64::new(0),
            record_ring: AudioRing::new(RATE as usize * 2),
            ring: AudioRing::new(RATE as usize * 2),
            status: Mutex::new(Status::default()),
            status_rev: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// UI-facing audio engine.
pub struct AudioHandle {
    commands: Sender<Command>,
    shared: Arc<Shared>,
}

impl AudioHandle {
    /// Enumerates devices, optionally starts audio, then serves commands.
    ///
    /// The render side always binds to VB-Audio's virtual cable: the cable's
    /// `CABLE Output` endpoint is the microphone other Windows apps select, so
    /// the UI only ever asks for an input.
    pub fn spawn(initial: StartConfig, bypass: bool, cleanup: Cleanup, start_now: bool) -> Self {
        let (commands, receiver) = mpsc::channel();
        let shared = Arc::new(Shared::new());
        shared.bypass.store(bypass, Ordering::Relaxed);
        shared.cleanup.store(cleanup as u8, Ordering::Relaxed);
        let worker_shared = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("noisejd-audio".into())
            .spawn(move || control_loop(receiver, worker_shared, initial, start_now));
        Self { commands, shared }
    }

    /// (Re)opens both streams with `config`, closing the previous ones.
    pub fn start(&self, config: StartConfig) {
        let _ = self.commands.send(Command::Start(config));
    }

    /// Closes both streams.
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    /// Switches suppression off (delayed dry) or back on.
    pub fn set_bypass(&self, on: bool) {
        self.shared.bypass.store(on, Ordering::Relaxed);
    }

    /// Changes residual-noise aggressiveness mid-stream.
    pub fn set_cleanup(&self, cleanup: Cleanup) {
        self.shared.cleanup.store(cleanup as u8, Ordering::Relaxed);
    }

    /// Plays a short 1 kHz tone through the virtual cable.
    pub fn test_tone(&self) {
        let _ = self.commands.send(Command::TestTone);
    }

    /// Re-enumerates audio devices.
    pub fn refresh_devices(&self) {
        let _ = self.commands.send(Command::Enumerate);
    }

    /// Starts writing the raw microphone to a dataset clip.
    pub fn record(&self, category: RecordCategory) {
        let _ = self.commands.send(Command::Record(category));
    }

    /// Finishes the active clip (no-op when idle).
    pub fn stop_record(&self) {
        let _ = self.commands.send(Command::StopRecord);
    }

    /// Length of the clip being recorded, in seconds.
    pub fn recording_seconds(&self) -> f32 {
        self.shared.record_frames.load(Ordering::Relaxed) as f32 / RATE as f32
    }

    /// Latest engine snapshot.
    pub fn status(&self) -> Status {
        self.shared.lock().clone()
    }

    /// Changes whenever [`Self::status`] may return something new.
    pub fn status_rev(&self) -> u64 {
        self.shared.status_rev.load(Ordering::Relaxed)
    }

    /// Raw microphone level (`0.0..=1.0`).
    pub fn input_level(&self) -> f32 {
        self.shared.input_level.level()
    }

    /// Level written to the virtual cable (`0.0..=1.0`).
    pub fn output_level(&self) -> f32 {
        self.shared.output_level.level()
    }

    /// Render callbacks that had to fill silence.
    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
    }
}

fn control_loop(
    receiver: Receiver<Command>,
    shared: Arc<Shared>,
    initial: StartConfig,
    start_now: bool,
) {
    backend::com_init();
    crate::rt::begin_callback("noisejd-audio");
    refresh(&shared);

    let mut streams = start_now
        .then(|| start_streams(&shared, initial))
        .flatten();
    let mut diag_log = open_diag_log();
    if let Some(live) = &streams {
        diag_line(&mut diag_log, &format!("open: {}", live.summary));
    }
    let mut last_flush = std::time::Instant::now();
    let mut last_under = 0u64;
    let mut last_drop = 0u64;
    let mut recording: Option<recorder::Recording> = None;

    loop {
        let mut shutdown = false;
        loop {
            match receiver.try_recv() {
                Ok(Command::Start(config)) => {
                    finish_recording(&mut recording, &shared);
                    drop(streams.take());
                    streams = start_streams(&shared, config);
                    if let Some(live) = &streams {
                        diag_line(&mut diag_log, &format!("open: {}", live.summary));
                    }
                }
                Ok(Command::Stop) => {
                    finish_recording(&mut recording, &shared);
                    drop(streams.take());
                    publish_stopped(&shared);
                }
                Ok(Command::TestTone) => {
                    shared.tone_frames.store(RATE, Ordering::Relaxed);
                }
                Ok(Command::Enumerate) => refresh(&shared),
                Ok(Command::Record(category)) => {
                    finish_recording(&mut recording, &shared);
                    if streams.is_none() {
                        note_error(&shared, "start audio before recording");
                    } else {
                        shared.record_ring.clear();
                        shared.record_frames.store(0, Ordering::Relaxed);
                        match recorder::Recording::start(category) {
                            Ok(open) => {
                                shared.record.store(category as u8, Ordering::Relaxed);
                                set_record_status(&shared, Some(category));
                                recording = Some(open);
                            }
                            Err(error) => note_error(&shared, &format!("recording: {error}")),
                        }
                    }
                }
                Ok(Command::StopRecord) => finish_recording(&mut recording, &shared),
                Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => {
                    shutdown = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if shutdown {
            finish_recording(&mut recording, &shared);
            break;
        }

        match &mut streams {
            Some(live) => {
                let handles = live.handles();
                let wait = unsafe {
                    windows::Win32::System::Threading::WaitForMultipleObjects(&handles, false, 50)
                };
                if wait == windows::Win32::Foundation::WAIT_FAILED {
                    finish_recording(&mut recording, &shared);
                    drop(streams.take());
                    publish_error(&shared, "audio endpoint wait failed");
                    continue;
                }
                if let Err(error) = live.pump(&shared) {
                    let config = live.config.clone();
                    finish_recording(&mut recording, &shared);
                    drop(streams.take());
                    publish(&shared, &config, Some(error));
                }
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }

        drain_recording(&mut recording, &shared);
        if recording.as_ref().is_some_and(|rec| rec.is_full()) {
            finish_recording(&mut recording, &shared);
        }

        if last_flush.elapsed() >= Duration::from_secs(1) {
            if let Some(live) = streams.as_mut() {
                flush_diag(
                    &mut diag_log,
                    &mut last_under,
                    &mut last_drop,
                    &shared,
                    live,
                );
            }
            last_flush = std::time::Instant::now();
        }
    }
}

/// Opens `%APPDATA%\NoiseJD\audio-diag.log` when `NOISEJD_AUDIO_DIAG` is set.
fn open_diag_log() -> Option<std::fs::File> {
    std::env::var_os("NOISEJD_AUDIO_DIAG")?;
    let dir = std::path::PathBuf::from(std::env::var_os("APPDATA")?).join("NoiseJD");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("audio-diag.log"))
        .ok()
}

fn diag_line(file: &mut Option<std::fs::File>, line: &str) {
    use std::io::Write;
    if let Some(file) = file {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

fn flush_diag(
    file: &mut Option<std::fs::File>,
    last_under: &mut u64,
    last_drop: &mut u64,
    shared: &Arc<Shared>,
    live: &mut backend::Streams,
) {
    let underruns = shared.underruns.load(Ordering::Relaxed);
    let dropped = shared.ring.dropped();
    if file.is_some() {
        let d = &live.diag;
        let vad = if d.vad_n > 0 {
            d.vad_sum / d.vad_n as f64
        } else {
            0.0
        };
        let ring_min = if d.ring_min == usize::MAX {
            0
        } else {
            d.ring_min
        };
        let padding_min = if d.padding_min == usize::MAX {
            0
        } else {
            d.padding_min
        };
        diag_line(
            file,
            &format!(
                "wake={} cap_pkts={} cap_frames={} rend_calls={} rend_frames={} ring_min={} ring_max={} ring_end={} pad_min={padding_min} starved+={} underruns+={} dropped+={} pump_max_us={} vad_avg={vad:.2} frames={} gate_min={:.3} makeup={:.3} silent={}",
                d.wakeups,
                d.cap_packets,
                d.cap_frames,
                d.rend_calls,
                d.rend_frames,
                ring_min,
                d.ring_max,
                d.ring_last,
                d.starved,
                underruns - *last_under,
                dropped - *last_drop,
                d.pump_max_us,
                d.vad_n,
                d.gate_min,
                d.makeup,
                d.silent,
            ),
        );
    }
    *last_under = underruns;
    *last_drop = dropped;
    live.diag.reset();
}

fn refresh(shared: &Arc<Shared>) {
    let inputs = backend::enumerate(true);
    let outputs = backend::enumerate(false);
    let mut status = shared.lock();
    status.inputs = inputs;
    status.outputs = outputs;
    drop(status);
    shared.status_rev.fetch_add(1, Ordering::Relaxed);
}

/// Capture endpoints (diagnostics).
pub fn inputs() -> Vec<DeviceInfo> {
    backend::enumerate(true)
}

/// Render endpoints (diagnostics).
pub fn outputs() -> Vec<DeviceInfo> {
    backend::enumerate(false)
}

/// Resolves the render side to VB-Audio's virtual cable, then opens both
/// streams on this thread. Never falls back to the speakers: routing a
/// microphone there would be audible feedback.
fn start_streams(shared: &Arc<Shared>, config: StartConfig) -> Option<Streams> {
    let config = match resolve_output(shared, config) {
        Ok(config) => config,
        Err(error) => {
            publish(shared, &StartConfig::default(), Some(error));
            return None;
        }
    };
    match backend::open(shared, &config) {
        Ok(streams) => {
            publish(shared, &config, None);
            Some(streams)
        }
        Err(error) => {
            publish(shared, &config, Some(error));
            None
        }
    }
}

fn resolve_output(shared: &Arc<Shared>, mut config: StartConfig) -> Result<StartConfig, AudioError> {
    if config.output.is_some() {
        return Ok(config);
    }
    let status = shared.lock();
    let cable = status
        .outputs
        .iter()
        .find(|device| device.name.to_ascii_lowercase().contains("cable input"))
        .map(|device| device.name.clone());
    drop(status);
    config.output = Some(cable.ok_or(AudioError::NoVirtualCable)?);
    Ok(config)
}

fn publish_stopped(shared: &Arc<Shared>) {
    shared.input_level.reset();
    shared.output_level.reset();
    let mut status = shared.lock();
    status.running = false;
    status.error = None;
    status.opened_input = None;
    status.opened_output = None;
    drop(status);
    shared.status_rev.fetch_add(1, Ordering::Relaxed);
}

fn publish_error(shared: &Arc<Shared>, message: &str) {
    shared.input_level.reset();
    shared.output_level.reset();
    let mut status = shared.lock();
    status.running = false;
    status.error = Some(message.to_string());
    status.opened_input = None;
    status.opened_output = None;
    drop(status);
    shared.status_rev.fetch_add(1, Ordering::Relaxed);
}

fn publish(shared: &Arc<Shared>, config: &StartConfig, error: Option<AudioError>) {
    if error.is_some() {
        shared.input_level.reset();
        shared.output_level.reset();
    }
    let mut status = shared.lock();
    status.running = error.is_none();
    status.error = error.map(|error| error.to_string());
    status.opened_input = status
        .running
        .then(|| config.input.clone().unwrap_or_else(|| "System default".into()));
    status.opened_output = status
        .running
        .then(|| config.output.clone().unwrap_or_else(|| "System default".into()));
    status.model = status.running.then(|| {
        config
            .model
            .clone()
            .unwrap_or_else(|| noisejd_model::BUILTIN_ID.to_string())
    });
    drop(status);
    shared.status_rev.fetch_add(1, Ordering::Relaxed);
}

fn cleanup_from_u8(value: u8) -> Cleanup {
    match value {
        0 => Cleanup::Light,
        2 => Cleanup::Strong,
        _ => Cleanup::Standard,
    }
}

/// Writes everything the pump has buffered so far (100 ms batches).
fn drain_recording(recording: &mut Option<recorder::Recording>, shared: &Arc<Shared>) {
    let Some(rec) = recording.as_mut() else {
        return;
    };
    let mut buf = [0.0f32; recorder::FLUSH_SAMPLES];
    loop {
        let count = shared.record_ring.pop(&mut buf);
        if count == 0 {
            break;
        }
        if rec.push(&buf[..count]).is_err() {
            break;
        }
    }
}

/// Finalises the clip, including the tail still in the ring.
fn finish_recording(recording: &mut Option<recorder::Recording>, shared: &Arc<Shared>) {
    let Some(mut rec) = recording.take() else {
        return;
    };
    shared.record.store(0, Ordering::Relaxed);
    let mut buf = [0.0f32; recorder::FLUSH_SAMPLES];
    loop {
        let count = shared.record_ring.pop(&mut buf);
        if count == 0 {
            break;
        }
        if rec.push(&buf[..count]).is_err() {
            break;
        }
    }
    set_record_status(shared, None);
    let _ = rec.finish();
}

fn set_record_status(shared: &Shared, category: Option<RecordCategory>) {
    let mut status = shared.lock();
    status.recording = category;
    drop(status);
    shared.status_rev.fetch_add(1, Ordering::Relaxed);
}

fn note_error(shared: &Shared, message: &str) {
    let mut status = shared.lock();
    status.error = Some(message.to_string());
    drop(status);
    shared.status_rev.fetch_add(1, Ordering::Relaxed);
}

mod backend {
    //! Raw WASAPI. Both endpoints, the denoiser and the ring live on the one
    //! control thread; nothing here allocates per callback beyond the scratch
    //! vectors that are reused.

    use std::ffi::c_void;
    use std::ptr;

    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
        IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE,
        WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PropVariantToStringAlloc,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Threading::CreateEventW;

    use super::*;

    /// Runs before any COM call on the audio thread.
    pub fn com_init() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
    }

    fn device_error(context: &str, error: windows::core::Error) -> AudioError {
        AudioError::Device(format!("{context}: {}", error.message()))
    }

    fn stream_error(context: &str, error: windows::core::Error) -> AudioError {
        AudioError::Stream(format!("{context}: {}", error.message()))
    }

    #[derive(Clone, Copy)]
    enum Sample {
        F32,
        I16,
        I24,
        I32,
    }

    /// Layout of one endpoint's shared-mode mix format.
    #[derive(Clone, Copy)]
    pub struct Mix {
        pub rate: u32,
        pub channels: usize,
        sample: Sample,
        block: usize,
    }

    impl Mix {
        fn parse(format: *const WAVEFORMATEX) -> Result<Self, AudioError> {
            // SAFETY: WASAPI returns a valid WAVEFORMATEX (possibly followed by
            // WAVEFORMATEXTENSIBLE data) from GetMixFormat.
            unsafe {
                let base = &*format;
                let channels = (base.nChannels as usize).max(1);
                let block = (base.nBlockAlign as usize).max(channels);
                let tag = base.wFormatTag as u32;
                let sample = if tag == WAVE_FORMAT_EXTENSIBLE {
                    let ext = (format as *const WAVEFORMATEXTENSIBLE).read_unaligned();
                    let subformat = ext.SubFormat;
                    if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                        Sample::F32
                    } else {
                        match base.wBitsPerSample {
                            16 => Sample::I16,
                            24 => Sample::I24,
                            32 => Sample::I32,
                            bits => {
                                return Err(AudioError::UnsupportedFormat(format!(
                                    "{bits}-bit PCM"
                                )));
                            }
                        }
                    }
                } else if tag == 3 {
                    Sample::F32
                } else {
                    match base.wBitsPerSample {
                        16 => Sample::I16,
                        24 => Sample::I24,
                        32 => Sample::I32,
                        bits => {
                            return Err(AudioError::UnsupportedFormat(format!("{bits}-bit PCM")));
                        }
                    }
                };
                Ok(Mix {
                    rate: base.nSamplesPerSec,
                    channels,
                    sample,
                    block,
                })
            }
        }

        fn bytes_per_sample(&self) -> usize {
            (self.block / self.channels).max(1)
        }

        fn read_mono(&self, data: *const u8, frames: usize, out: &mut Vec<f32>) {
            let bps = self.bytes_per_sample();
            for frame in 0..frames {
                let mut sum = 0.0f32;
                for channel in 0..self.channels {
                    // SAFETY: WASAPI guarantees `frames * block` readable bytes.
                    let pointer = unsafe { data.add(frame * self.block + channel * bps) };
                    sum += unsafe { self.read_sample(pointer) };
                }
                out.push((sum / self.channels as f32).clamp(-1.0, 1.0));
            }
        }

        fn write_interleaved(&self, data: *mut u8, frames: usize, samples: &[f32]) {
            let bps = self.bytes_per_sample();
            for frame in 0..frames {
                for channel in 0..self.channels {
                    let value = samples
                        .get(frame * self.channels + channel)
                        .copied()
                        .unwrap_or(0.0)
                        .clamp(-1.0, 1.0);
                    // SAFETY: caller holds a buffer of `frames * block` bytes.
                    let pointer = unsafe { data.add(frame * self.block + channel * bps) };
                    unsafe { self.write_sample(pointer, value) };
                }
            }
        }

        unsafe fn read_sample(&self, pointer: *const u8) -> f32 {
            unsafe {
                match self.sample {
                    Sample::F32 => ptr::read_unaligned(pointer as *const f32),
                    Sample::I16 => ptr::read_unaligned(pointer as *const i16) as f32 / 32_768.0,
                    Sample::I24 => {
                        let bytes = [*pointer, *pointer.add(1), *pointer.add(2)];
                        let raw = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]) >> 8;
                        raw as f32 / 8_388_608.0
                    }
                    Sample::I32 => {
                        ptr::read_unaligned(pointer as *const i32) as f32 / 2_147_483_648.0
                    }
                }
            }
        }

        unsafe fn write_sample(&self, pointer: *mut u8, value: f32) {
            unsafe {
                match self.sample {
                    Sample::F32 => ptr::write_unaligned(pointer as *mut f32, value),
                    Sample::I16 => {
                        let scaled = (value * 32_767.0).round() as i16;
                        ptr::write_unaligned(pointer as *mut i16, scaled);
                    }
                    Sample::I24 => {
                        let scaled = (value * 8_388_607.0).round() as i32;
                        let bytes = scaled.to_le_bytes();
                        *pointer = bytes[0];
                        *pointer.add(1) = bytes[1];
                        *pointer.add(2) = bytes[2];
                    }
                    Sample::I32 => {
                        let scaled = (value as f64 * 2_147_483_647.0) as i32;
                        ptr::write_unaligned(pointer as *mut i32, scaled);
                    }
                }
            }
        }
    }

    fn friendly_name(device: &IMMDevice) -> Option<String> {
        unsafe {
            let store = device.OpenPropertyStore(STGM_READ).ok()?;
            let mut property = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
            let name = PropVariantToStringAlloc(&property)
                .ok()
                .and_then(|wide| wide.to_string().ok());
            let _ = PropVariantClear(&mut property);
            name
        }
    }

    fn enumerator() -> Result<IMMDeviceEnumerator, AudioError> {
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|error| device_error("device enumerator", error))
    }

    /// All endpoints for one direction, with their mix-format layout.
    pub fn enumerate(input: bool) -> Vec<DeviceInfo> {
        com_init();
        let Ok(enumerator) = enumerator() else {
            return Vec::new();
        };
        let flow = if input { eCapture } else { eRender };
        let default_name = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
            .ok()
            .and_then(|device| friendly_name(&device));
        let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
        else {
            return Vec::new();
        };
        let count = unsafe { collection.GetCount() }.unwrap_or(0);
        let mut devices = Vec::with_capacity(count as usize);
        for index in 0..count {
            let Ok(device) = (unsafe { collection.Item(index) }) else {
                continue;
            };
            let Some(name) = friendly_name(&device) else {
                continue;
            };
            let (channels, sample_rate) = unsafe {
                device
                    .Activate::<IAudioClient>(CLSCTX_ALL, None)
                    .ok()
                    .and_then(|client| client.GetMixFormat().ok())
                    .map(|format| {
                        let base = *format;
                        let info = (base.nChannels, base.nSamplesPerSec);
                        CoTaskMemFree(Some(format as *const c_void));
                        info
                    })
                    .unwrap_or((0, 0))
            };
            devices.push(DeviceInfo {
                is_default: default_name.as_deref() == Some(name.as_str()),
                name,
                channels,
                sample_rate,
            });
        }
        devices
    }

    fn find_device(
        enumerator: &IMMDeviceEnumerator,
        input: bool,
        name: Option<&str>,
    ) -> Result<IMMDevice, AudioError> {
        let flow = if input { eCapture } else { eRender };
        let Some(name) = name else {
            return unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                .map_err(|error| device_error("default endpoint", error));
        };
        let collection = unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }
            .map_err(|error| device_error("endpoint list", error))?;
        let count = unsafe { collection.GetCount() }
            .map_err(|error| device_error("endpoint count", error))?;
        for index in 0..count {
            let Ok(device) = (unsafe { collection.Item(index) }) else {
                continue;
            };
            if friendly_name(&device).as_deref() == Some(name) {
                return Ok(device);
            }
        }
        Err(AudioError::NotFound(name.to_string()))
    }

    pub struct CaptureEndpoint {
        _client: IAudioClient,
        capture: IAudioCaptureClient,
        event: HANDLE,
        pub mix: Mix,
    }

    impl Drop for CaptureEndpoint {
        fn drop(&mut self) {
            unsafe {
                let _ = self._client.Stop();
                let _ = CloseHandle(self.event);
            }
        }
    }

    impl CaptureEndpoint {
        fn open(
            enumerator: &IMMDeviceEnumerator,
            name: Option<&str>,
            buffer_hns: i64,
        ) -> Result<Self, AudioError> {
            let device = find_device(enumerator, true, name)?;
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(|error| device_error("capture activate", error))?;
            let format = unsafe { client.GetMixFormat() }
                .map_err(|error| device_error("capture format", error))?;
            let mix = Mix::parse(format)?;
            let event = unsafe { CreateEventW(None, false, false, None) }
                .map_err(|error| stream_error("capture event", error))?;
            let initialized = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    buffer_hns,
                    0,
                    format,
                    None,
                )
            };
            unsafe { CoTaskMemFree(Some(format as *const c_void)) };
            if let Err(error) = initialized {
                unsafe {
                    let _ = CloseHandle(event);
                }
                return Err(stream_error("capture initialize", error));
            }
            let setup = (|| -> Result<_, AudioError> {
                unsafe { client.SetEventHandle(event) }
                    .map_err(|error| stream_error("capture event handle", error))?;
                let capture = unsafe { client.GetService::<IAudioCaptureClient>() }
                    .map_err(|error| stream_error("capture service", error))?;
                unsafe { client.Start() }.map_err(|error| stream_error("capture start", error))?;
                Ok(capture)
            })();
            match setup {
                Ok(capture) => Ok(Self {
                    _client: client,
                    capture,
                    event,
                    mix,
                }),
                Err(error) => {
                    unsafe {
                        let _ = CloseHandle(event);
                    }
                    Err(error)
                }
            }
        }

        /// Appends every queued microphone packet to `mono` (48 kHz handled by
        /// the caller's resampler). Returns packet and sample counts.
        fn read(&self, mono: &mut Vec<f32>) -> Result<(u32, u32), AudioError> {
            let mut packets = 0u32;
            let mut total = 0u32;
            loop {
                let mut data: *mut u8 = ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                unsafe { self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
                    .map_err(|error| stream_error("capture buffer", error))?;
                if frames == 0 {
                    break;
                }
                if data.is_null() || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    mono.extend(std::iter::repeat_n(0.0, frames as usize));
                } else {
                    self.mix.read_mono(data, frames as usize, mono);
                }
                unsafe { self.capture.ReleaseBuffer(frames) }
                    .map_err(|error| stream_error("capture release", error))?;
                packets += 1;
                total += frames;
            }
            Ok((packets, total))
        }
    }

    pub struct RenderEndpoint {
        _client: IAudioClient,
        render: IAudioRenderClient,
        event: HANDLE,
        pub mix: Mix,
        buffer_frames: u32,
    }

    impl Drop for RenderEndpoint {
        fn drop(&mut self) {
            unsafe {
                let _ = self._client.Stop();
                let _ = CloseHandle(self.event);
            }
        }
    }

    impl RenderEndpoint {
        fn open(
            enumerator: &IMMDeviceEnumerator,
            name: Option<&str>,
            buffer_hns: i64,
        ) -> Result<Self, AudioError> {
            let device = find_device(enumerator, false, name)?;
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(|error| device_error("render activate", error))?;
            let format = unsafe { client.GetMixFormat() }
                .map_err(|error| device_error("render format", error))?;
            let mix = Mix::parse(format)?;
            let event = unsafe { CreateEventW(None, false, false, None) }
                .map_err(|error| stream_error("render event", error))?;
            let initialized = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    buffer_hns,
                    0,
                    format,
                    None,
                )
            };
            unsafe { CoTaskMemFree(Some(format as *const c_void)) };
            if let Err(error) = initialized {
                unsafe {
                    let _ = CloseHandle(event);
                }
                return Err(stream_error("render initialize", error));
            }
            let setup = (|| -> Result<_, AudioError> {
                unsafe { client.SetEventHandle(event) }
                    .map_err(|error| stream_error("render event handle", error))?;
                let buffer_frames = unsafe { client.GetBufferSize() }
                    .map_err(|error| stream_error("render buffer size", error))?;
                let render = unsafe { client.GetService::<IAudioRenderClient>() }
                    .map_err(|error| stream_error("render service", error))?;
                unsafe { client.Start() }.map_err(|error| stream_error("render start", error))?;
                Ok((render, buffer_frames))
            })();
            match setup {
                Ok((render, buffer_frames)) => Ok(Self {
                    _client: client,
                    render,
                    event,
                    mix,
                    buffer_frames,
                }),
                Err(error) => {
                    unsafe {
                        let _ = CloseHandle(event);
                    }
                    Err(error)
                }
            }
        }

        /// Writes whatever the cable can take right now; returns frames written.
        fn write(
            &self,
            render_state: &mut RenderState,
            shared: &Arc<Shared>,
            scratch: &mut Vec<f32>,
            diag: &mut Diag,
        ) -> Result<u32, AudioError> {
            let padding = unsafe { self._client.GetCurrentPadding() }
                .map_err(|error| stream_error("render padding", error))?;
            let padding = padding as usize;
            diag.padding_min = diag.padding_min.min(padding);
            if padding == 0 {
                // The cable's own buffer was empty: it has already inserted
                // silence. Distinct from an underrun of our ring.
                diag.starved += 1;
            }
            let available = self.buffer_frames.saturating_sub(padding as u32);
            if available == 0 {
                return Ok(0);
            }
            let data = unsafe { self.render.GetBuffer(available) }
                .map_err(|error| stream_error("render buffer", error))?;
            if data.is_null() {
                return Ok(0);
            }
            render_state.fill(available as usize, shared, scratch, diag);
            self.mix
                .write_interleaved(data, available as usize, scratch);
            unsafe { self.render.ReleaseBuffer(available, 0) }
                .map_err(|error| stream_error("render release", error))?;
            Ok(available)
        }
    }

    /// Per-second engine counters, flushed by the control loop only when
    /// `NOISEJD_AUDIO_DIAG` is set. All fields are updated on the one audio
    /// thread, so plain integers are enough.
    #[derive(Debug)]
    pub struct Diag {
        pub wakeups: u64,
        pub cap_packets: u64,
        pub cap_frames: u64,
        pub rend_calls: u64,
        pub rend_frames: u64,
        pub pump_max_us: u64,
        pub ring_min: usize,
        pub ring_max: usize,
        pub ring_last: usize,
        pub padding_min: usize,
        pub starved: u64,
        pub vad_sum: f64,
        pub vad_n: u64,
        pub gate_min: f32,
        pub makeup: f32,
        pub silent: u64,
    }

    impl Default for Diag {
        fn default() -> Self {
            Self {
                wakeups: 0,
                cap_packets: 0,
                cap_frames: 0,
                rend_calls: 0,
                rend_frames: 0,
                pump_max_us: 0,
                ring_min: usize::MAX,
                ring_max: 0,
                ring_last: 0,
                padding_min: usize::MAX,
                starved: 0,
                vad_sum: 0.0,
                vad_n: 0,
                gate_min: 1.0,
                makeup: 1.0,
                silent: 0,
            }
        }
    }

    impl Diag {
        pub fn reset(&mut self) {
            *self = Self::default();
        }

        fn ring(&mut self, depth: usize) {
            self.ring_min = self.ring_min.min(depth);
            self.ring_max = self.ring_max.max(depth);
            self.ring_last = depth;
        }
    }

    pub struct Streams {
        capture: CaptureEndpoint,
        render: RenderEndpoint,
        capture_state: CaptureState,
        render_state: RenderState,
        mono: Vec<f32>,
        interleaved: Vec<f32>,
        pub config: StartConfig,
        pub diag: Diag,
        pub summary: String,
    }

    impl Streams {
        pub fn handles(&self) -> [HANDLE; 2] {
            [self.capture.event, self.render.event]
        }

        pub fn pump(&mut self, shared: &Arc<Shared>) -> Result<(), AudioError> {
            let started = std::time::Instant::now();
            self.diag.wakeups += 1;
            self.mono.clear();
            let (packets, frames) = self.capture.read(&mut self.mono)?;
            self.diag.cap_packets += packets as u64;
            self.diag.cap_frames += frames as u64;
            // Feed the cable before running the model: the denoiser costs a
            // few milliseconds and must never delay this period's write.
            let written = self.render.write(
                &mut self.render_state,
                shared,
                &mut self.interleaved,
                &mut self.diag,
            )?;
            if written > 0 {
                self.diag.rend_calls += 1;
                self.diag.rend_frames += written as u64;
            }
            self.capture_state.feed(&self.mono, shared, &mut self.diag);
            let micros = started.elapsed().as_micros() as u64;
            if micros > self.diag.pump_max_us {
                self.diag.pump_max_us = micros;
            }
            Ok(())
        }
    }

    pub fn open(shared: &Arc<Shared>, config: &StartConfig) -> Result<Streams, AudioError> {
        com_init();
        let model = noisejd_model::resolve(config.model.as_deref())
            .map_err(|error| AudioError::Model(error.to_string()))?;
        let enumerator = enumerator().map_err(|_| AudioError::Device("device enumerator".into()))?;
        let buffer_hns = (config.buffer() as i64 * 10_000_000) / RATE as i64;
        let capture = CaptureEndpoint::open(&enumerator, config.input.as_deref(), buffer_hns)?;
        let render = RenderEndpoint::open(&enumerator, config.output.as_deref(), buffer_hns)?;
        // Start with the target margin plus one full cable buffer already
        // buffered (silence) so the first render call — which can ask for the
        // whole cable buffer — still leaves the target depth behind.
        shared.ring.clear();
        let prime = TARGET_DEPTH + render.buffer_frames as usize;
        shared.ring.push(&vec![0.0f32; prime]);
        let capture_state = CaptureState::new(
            capture.mix.rate,
            capture.mix.channels,
            shared.bypass.load(Ordering::Relaxed),
            cleanup_from_u8(shared.cleanup.load(Ordering::Relaxed)),
            model,
        );
        let render_state = RenderState::new(render.mix.rate, render.mix.channels);
        let summary = format!(
            "capture {} Hz {} ch, render {} Hz {} ch, cable buffer {} frames",
            capture.mix.rate,
            capture.mix.channels,
            render.mix.rate,
            render.mix.channels,
            render.buffer_frames
        );
        Ok(Streams {
            capture,
            render,
            capture_state,
            render_state,
            mono: Vec::with_capacity(RATE as usize / 4),
            interleaved: Vec::with_capacity(RATE as usize / 2),
            config: config.clone(),
            diag: Diag::default(),
            summary,
        })
    }

    /// Accumulates microphone audio, runs the model on 480-sample frames and
    /// pushes cleaned frames into the ring.
    struct CaptureState {
        resampled: Vec<f32>,
        pending: Vec<f32>,
        pending_pos: usize,
        resampler: Option<Resampler>,
        denoiser: Denoiser,
        frame: [f32; FRAME],
        bypass: bool,
        cleanup: Cleanup,
    }

    impl CaptureState {
        fn new(
            device_rate: u32,
            _channels: usize,
            bypass: bool,
            cleanup: Cleanup,
            model: noisejd_model::Loaded,
        ) -> Self {
            let resampler = if device_rate == RATE {
                None
            } else {
                Some(Resampler::new(device_rate, RATE).with_antialias())
            };
            let mut denoiser = Denoiser::with_model(model, cleanup);
            denoiser.set_bypass(bypass);
            Self {
                resampled: Vec::new(),
                pending: Vec::with_capacity(FRAME * 4),
                pending_pos: 0,
                resampler,
                denoiser,
                frame: [0.0; FRAME],
                bypass,
                cleanup,
            }
        }

        fn feed(&mut self, mono: &[f32], shared: &Arc<Shared>, diag: &mut Diag) {
            if mono.is_empty() {
                return;
            }
            let CaptureState {
                resampled,
                pending,
                pending_pos,
                resampler,
                denoiser,
                frame,
                bypass,
                cleanup,
                ..
            } = self;

            match resampler {
                Some(resampler) => {
                    resampled.clear();
                    resampler.process(mono, resampled);
                    pending.extend_from_slice(resampled);
                }
                None => pending.extend_from_slice(mono),
            }

            let want_bypass = shared.bypass.load(Ordering::Relaxed);
            if *bypass != want_bypass {
                denoiser.set_bypass(want_bypass);
                *bypass = want_bypass;
            }
            let want_cleanup = cleanup_from_u8(shared.cleanup.load(Ordering::Relaxed));
            if *cleanup != want_cleanup {
                denoiser.set_cleanup(want_cleanup);
                *cleanup = want_cleanup;
            }

            while pending.len() - *pending_pos >= FRAME {
                let start = *pending_pos;
                frame.copy_from_slice(&pending[start..start + FRAME]);
                *pending_pos += FRAME;
                let dry = *frame;
                if shared.record.load(Ordering::Relaxed) != 0 {
                    shared.record_ring.push(&dry);
                    shared.record_frames.fetch_add(FRAME as u64, Ordering::Relaxed);
                }
                let mut wet = [0.0f32; FRAME];
                denoiser.process(&dry, &mut wet);
                diag.vad_sum += denoiser.last_vad() as f64;
                diag.vad_n += 1;
                diag.gate_min = diag.gate_min.min(denoiser.gate_gain());
                diag.makeup = denoiser.makeup_gain();
                if denoiser.last_silent_frame() {
                    diag.silent += 1;
                }
                shared.input_level.update(&dry);
                shared.output_level.update(&wet);
                shared.ring.push(&wet);
            }
            if *pending_pos > 0 {
                pending.drain(..*pending_pos);
                *pending_pos = 0;
            }
        }
    }

    /// Pulls cleaned audio for the render endpoint, resampling to the cable's
    /// rate and mixing in the test tone.
    pub struct RenderState {
        pull: Vec<f32>,
        converted: Vec<f32>,
        carry: Vec<f32>,
        resampler: Option<Resampler>,
        owed: f64,
        last: f32,
        tone_phase: f32,
        rate: u32,
        channels: usize,
    }

    impl RenderState {
        fn new(device_rate: u32, channels: usize) -> Self {
            let resampler = if device_rate == RATE {
                None
            } else {
                Some(Resampler::new(RATE, device_rate))
            };
            Self {
                pull: Vec::with_capacity(FRAME * 2),
                converted: Vec::with_capacity(FRAME * 2),
                carry: Vec::new(),
                resampler,
                owed: 0.0,
                last: 0.0,
                tone_phase: 0.0,
                rate: device_rate.max(1),
                channels: channels.max(1),
            }
        }

        fn fill(&mut self, frames: usize, shared: &Arc<Shared>, out: &mut Vec<f32>, diag: &mut Diag) {
            if frames == 0 {
                return;
            }
            let rate = self.rate;
            let RenderState {
                pull,
                converted,
                carry,
                resampler,
                owed,
                last,
                tone_phase,
                rate: _,
                channels,
            } = self;
            let channels = *channels;

            let demand = *owed + frames as f64 * RATE as f64 / rate as f64;
            let want = (demand.floor() as usize).max(1);
            *owed = demand - want as f64;

            // Below the lower half of the band, take one sample less per callback
            // and hold it; the ring refills instead of settling on the edge.
            let depth = shared.ring.len();
            let low_water = TARGET_DEPTH - DEPTH_BAND / 2;
            let take = if depth < low_water && want > 1 {
                want - 1
            } else {
                want
            };

            pull.clear();
            pull.resize(want, 0.0);
            let got = shared.ring.pop(&mut pull[..take]);
            if got < take {
                // Underrun: fade the last sample out instead of holding a DC
                // level into the cable.
                shared.underruns.fetch_add(1, Ordering::Relaxed);
                let missing = take - got;
                let fade = missing.min(128).max(1);
                for (offset, slot) in pull[got..take].iter_mut().enumerate() {
                    *slot = if offset < fade {
                        *last * (1.0 - (offset + 1) as f32 / fade as f32)
                    } else {
                        0.0
                    };
                }
                *last = 0.0;
            } else if got > 0 {
                *last = pull[got - 1];
                // The held sample keeps the output continuous; the one left
                // in the ring is the clock correction.
                let hold = *last;
                for slot in &mut pull[take..] {
                    *slot = hold;
                }
            }

            // Drift guard: the microphone and the cable run on separate
            // clocks; keep the ring from creeping past the target margin.
            if shared.ring.len() > TARGET_DEPTH + DEPTH_BAND {
                let mut skip = [0.0f32; 1];
                shared.ring.pop(&mut skip);
            }
            diag.ring(shared.ring.len());

            let source: &[f32] = match resampler {
                Some(resampler) => {
                    converted.clear();
                    resampler.process(pull, converted);
                    converted
                }
                None => pull,
            };
            shared.output_level.update(source);

            out.clear();
            out.resize(frames * channels, 0.0);
            let mut scheduled = std::mem::take(carry);
            scheduled.extend_from_slice(source);
            let mut tone_left = shared.tone_frames.load(Ordering::Relaxed);
            let tone_step = std::f32::consts::TAU * 1000.0 / rate as f32;
            for (index, frame_out) in out.chunks_mut(channels).enumerate() {
                let mut value = scheduled.get(index).copied().unwrap_or(*last);
                if tone_left > 0 {
                    value += tone_phase.sin() * 0.22;
                    *tone_phase = (*tone_phase + tone_step) % std::f32::consts::TAU;
                    tone_left -= 1;
                }
                let value = value.clamp(-1.0, 1.0);
                for slot in frame_out.iter_mut() {
                    *slot = value;
                }
            }
            if tone_left == 0 {
                *tone_phase = 0.0;
            }
            shared.tone_frames.store(tone_left, Ordering::Relaxed);

            let played = frames.min(scheduled.len());
            scheduled.drain(..played);
            *carry = scheduled;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_defaults_to_idle() {
        let status = Status::default();
        assert!(!status.running);
        assert!(status.error.is_none());
        assert!(status.inputs.is_empty());
    }

    #[test]
    fn start_config_clamps_buffer() {
        let config = StartConfig::default();
        assert_eq!(config.buffer(), 480);
        let config = StartConfig {
            buffer_samples: 1,
            ..Default::default()
        };
        assert_eq!(config.buffer(), 64);
        let config = StartConfig {
            buffer_samples: 100_000,
            ..Default::default()
        };
        assert_eq!(config.buffer(), 4096);
    }
}