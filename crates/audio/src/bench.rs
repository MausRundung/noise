//! Offline model benchmark over recorded dataset clips.
//!
//! Runs the full streaming chain (resampling, model, clean-up) frame by frame
//! with no audio device, so models can be compared before going live. CPU cost
//! is wall time per 10 ms frame; memory is the private-bytes growth of the
//! process while the model is loaded; GPU is the busiest GPU engine's
//! utilization during the measured passes (zero for the CPU-only tract path,
//! meaningful once a GPU runtime is added).

#![allow(unsafe_code)] // PDH / process memory counters

use std::path::Path;
use std::time::Instant;

use noisejd_core::Cleanup;
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PdhAddCounterW,
    PdhCloseQuery, PdhCollectQueryData, PdhExpandWildCardPathW, PdhGetFormattedCounterValue,
    PdhOpenQueryW,
};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::PCWSTR;

use crate::FRAME;
use crate::denoise::Denoiser;
use crate::recorder;

/// Outcome of one model over the current dataset.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchResult {
    /// Registry id the model was loaded under.
    pub model: String,
    /// Total audio seconds processed (all repetitions).
    pub seconds: f64,
    /// Frames processed (all repetitions).
    pub frames: u64,
    /// Mean processing cost of one 10 ms frame.
    pub ms_per_frame: f64,
    /// 95th percentile frame cost.
    pub p95_ms: f64,
    /// How many live streams' worth of frames the CPU could keep up with.
    pub realtime_x: f64,
    /// Private bytes added while the model is loaded.
    pub mem_mb: f64,
    /// Busiest GPU engine utilization during the run, when measurable.
    pub gpu_pct: Option<f64>,
}

/// Audio samples of every listed clip, concatenated.
pub fn dataset_audio(clips: &[recorder::ClipEntry]) -> Result<Vec<f32>, String> {
    let dir = recorder::datasets_dir();
    let mut audio = Vec::new();
    for clip in clips {
        audio.extend(recorder::read_wav(&Path::join(&dir, &clip.file))?);
    }
    Ok(audio)
}

/// Benchmarks the model with the given registry id over downsampled audio.
pub fn run(model: Option<&str>, audio: &[f32], reps: u32) -> Result<BenchResult, String> {
    if audio.len() < FRAME {
        return Err("dataset is empty — record a clip first".into());
    }
    let reps = reps.clamp(1, 20);
    let before = private_bytes();
    let model = noisejd_model::resolve(model).map_err(|error| error.to_string())?;
    let id = model.id().to_string();
    let mut denoiser = Denoiser::with_model(model, Cleanup::Standard);
    let mut wet = [0.0f32; FRAME];

    // One warm-up pass so lazy allocations and branch caches settle.
    for frame in audio.chunks_exact(FRAME) {
        let mut dry = [0.0f32; FRAME];
        dry.copy_from_slice(frame);
        denoiser.process(&dry, &mut wet);
    }

    let gpu = GpuSampler::start();
    let mut costs = Vec::with_capacity(reps as usize * audio.len() / FRAME);
    let started = Instant::now();
    for _ in 0..reps {
        for frame in audio.chunks_exact(FRAME) {
            let mut dry = [0.0f32; FRAME];
            dry.copy_from_slice(frame);
            let tick = Instant::now();
            denoiser.process(&dry, &mut wet);
            costs.push(tick.elapsed().as_secs_f64() * 1e3);
        }
    }
    let wall = started.elapsed().as_secs_f64();
    let gpu_pct = gpu.finish();
    drop(denoiser);
    let after = private_bytes();

    costs.sort_by(|a, b| a.total_cmp(b));
    let frames = costs.len() as u64;
    let seconds = frames as f64 * FRAME as f64 / 48_000.0;
    let p95 = costs[(costs.len() as f64 * 0.95) as usize % costs.len()];
    Ok(BenchResult {
        model: id,
        seconds,
        frames,
        ms_per_frame: costs.iter().sum::<f64>() / frames as f64,
        p95_ms: p95,
        realtime_x: if wall > 0.0 { seconds / wall } else { 0.0 },
        mem_mb: (after.saturating_sub(before)) as f64 / (1024.0 * 1024.0),
        gpu_pct,
    })
}

fn private_bytes() -> u64 {
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    if ok.as_bool() {
        counters.PagefileUsage as u64
    } else {
        0
    }
}

/// Samples `\GPU Engine(*)\Utilization Percentage` for this process while the
/// benchmark runs. Any failure yields `None` instead of disturbing the run.
struct GpuSampler {
    query: PDH_HQUERY,
    counters: Vec<PDH_HCOUNTER>,
}

impl GpuSampler {
    fn start() -> Self {
        let mut query = PDH_HQUERY::default();
        let mut counters = Vec::new();
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return Self { query, counters };
            }
            for path in Self::instance_paths() {
                let mut counter = PDH_HCOUNTER::default();
                if PdhAddCounterW(query, PCWSTR::from_raw(path.as_ptr()), 0, &mut counter) == 0 {
                    counters.push(counter);
                }
            }
            // First sample establishes the rate baseline.
            PdhCollectQueryData(query);
        }
        Self { query, counters }
    }

    /// Expanded counter paths whose instance belongs to this process.
    fn instance_paths() -> Vec<Vec<u16>> {
        let pattern: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0"
            .encode_utf16()
            .collect();
        let mut size = 0u32;
        unsafe {
            PdhExpandWildCardPathW(
                PCWSTR::null(),
                PCWSTR::from_raw(pattern.as_ptr()),
                None,
                &mut size,
                0,
            );
        }
        if size == 0 {
            return Vec::new();
        }
        let mut buffer = vec![0u16; size as usize];
        let status = unsafe {
            PdhExpandWildCardPathW(
                PCWSTR::null(),
                PCWSTR::from_raw(pattern.as_ptr()),
                Some(windows::core::PWSTR::from_raw(buffer.as_mut_ptr())),
                &mut size,
                0,
            )
        };
        if status != 0 {
            return Vec::new();
        }
        let pid = format!("pid_{}_", std::process::id());
        let mut paths = Vec::new();
        let mut start = 0usize;
        for at in 0..buffer.len() {
            if buffer[at] == 0 {
                let text = String::from_utf16_lossy(&buffer[start..at]);
                if text.contains(&pid) {
                    let mut wide: Vec<u16> = text.encode_utf16().collect();
                    wide.push(0);
                    paths.push(wide);
                }
                start = at + 1;
            }
        }
        paths
    }

    fn finish(self) -> Option<f64> {
        if self.counters.is_empty() {
            unsafe {
                let _ = PdhCloseQuery(self.query);
            }
            return None;
        }
        let mut best: Option<f64> = None;
        unsafe {
            if PdhCollectQueryData(self.query) == 0 {
                for counter in &self.counters {
                    let mut value = PDH_FMT_COUNTERVALUE::default();
                    let mut kind = 0u32;
                    let status = PdhGetFormattedCounterValue(
                        *counter,
                        PDH_FMT_DOUBLE,
                        Some(&mut kind),
                        &mut value,
                    );
                    if status == 0 {
                        let pct = value.Anonymous.doubleValue;
                        best = Some(best.map_or(pct, |current: f64| current.max(pct)));
                    }
                }
            }
            let _ = PdhCloseQuery(self.query);
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_benchmarks_a_second_of_audio() {
        let audio: Vec<f32> = (0..48_000)
            .map(|index| {
                (std::f32::consts::TAU * 440.0 * index as f32 / 48_000.0).sin() * 0.1
            })
            .collect();
        let result = run(None, &audio, 1).expect("bench runs");
        assert_eq!(result.model, noisejd_model::BUILTIN_ID);
        assert_eq!(result.frames, 100);
        assert!(result.ms_per_frame > 0.0);
        assert!(result.realtime_x > 0.0);
    }
}
