//! Noise JD audio engine: microphone -> UL-UNAS -> virtual cable.
//!
//! The pipeline is fixed at 48 kHz mono in 10 ms frames (480 samples); the
//! denoiser converts to its own 16 kHz, 16 ms operating rate internally.
//! Devices that open at another rate are converted with a streaming linear
//! resampler, so any WASAPI endpoint works.
//!
//! ```text
//! capture:  device format -> mono f32 -> 48 kHz -> 480-sample frame
//!           -> [UL-UNAS + cleanup | dry] -> ring
//! render:   ring -> 48 kHz f32 -> device rate -> all channels
//! ```
//!
//! A cpal `Stream` must be created, played and dropped on the same thread, so
//! one plain `std` thread owns each direction and parks on a short tick until
//! stopped. The two callbacks share a bounded sample ring; a drift guard keeps
//! latency bounded when the microphone and the cable run on different clocks.
//!
//! [`AudioHandle`] is the UI-facing side: a command channel to a control thread
//! plus lock-free level meters, so the UI thread never touches a device.

#![deny(unsafe_code)]

pub mod bench;
pub mod denoise;
pub mod level;
pub mod recorder;
pub mod resample;
pub mod ring;

mod engine;
mod rt;

pub use bench::{BenchResult, dataset_audio};
pub use denoise::{Denoiser, FRAME_SIZE};
pub use engine::{AudioError, AudioHandle, DeviceInfo, StartConfig, Status};
pub use level::LevelMeter;
pub use noisejd_core::{Cleanup, RecordCategory};
pub use recorder::{ClipEntry, Recording};
pub use ring::AudioRing;

/// Capture endpoints, for `--list-devices`.
pub fn input_devices() -> Vec<DeviceInfo> {
    engine::inputs()
}

/// Render endpoints, for `--list-devices`.
pub fn output_devices() -> Vec<DeviceInfo> {
    engine::outputs()
}

/// Canonical internal rate: the engine and the cable run at 48 kHz mono.
pub const RATE: u32 = 48_000;
/// Canonical frame: 10 ms at [`RATE`].
pub const FRAME: usize = FRAME_SIZE;