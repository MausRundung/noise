//! Dataset capture: 48 kHz mono WAV clips of the raw microphone.
//!
//! Clips land in `%APPDATA%\NoiseJD\datasets\` and are listed in
//! `datasets/index.json` with the category they were recorded for, so the lab
//! can feed them to benchmark runs and to Rust training in a stable order.
//! Recording taps the capture thread only through an [`AudioRing`](crate::AudioRing):
//! disk writes happen on the control thread in 100 ms batches.

#![allow(unsafe_code)] // GetLocalTime for the file-name timestamp

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use noisejd_core::{RecordCategory, Settings};
use serde::{Deserialize, Serialize};

/// Longest clip accepted from the UI (30 s).
pub const MAX_SAMPLES: u64 = 30 * 48_000;
/// Samples buffered before the control thread writes a batch (100 ms).
pub const FLUSH_SAMPLES: usize = 4_800;

/// Directory holding recorded clips.
pub fn datasets_dir() -> PathBuf {
    Settings::data_dir().join("datasets")
}

/// One recorded clip as listed in the dataset index.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClipEntry {
    /// File name inside [`datasets_dir`].
    pub file: String,
    /// What the clip is for.
    pub category: RecordCategory,
    /// Length in seconds.
    pub seconds: f32,
    /// Unix seconds when recording started.
    pub created: u64,
}

/// Every clip in the index, newest last. A missing or broken index is empty.
pub fn clips() -> Vec<ClipEntry> {
    clips_in(&datasets_dir())
}

/// Appends a finished clip to the index in `dir`.
pub fn append_index_in(dir: &Path, entry: &ClipEntry) -> Result<(), String> {
    let mut all = clips_in(dir);
    all.push(entry.clone());
    write_index_in(dir, &all)
}

/// Deletes a clip's WAV and drops it from the index.
pub fn remove(file: &str) -> Result<(), String> {
    remove_in(&datasets_dir(), file)
}

/// Removes one clip from `dir`: its index entry and its WAV file.
pub fn remove_in(dir: &Path, file: &str) -> Result<(), String> {
    if Path::new(file).file_name().and_then(|name| name.to_str()) != Some(file) {
        return Err("Not a clip file".to_string());
    }
    let mut all = clips_in(dir);
    let before = all.len();
    all.retain(|entry| entry.file != file);
    if all.len() == before {
        return Err("Clip not found".to_string());
    }
    match std::fs::remove_file(dir.join(file)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    write_index_in(dir, &all)
}

fn write_index_in(dir: &Path, all: &[ClipEntry]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(all).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("index.json"), text).map_err(|error| error.to_string())
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn PlaySoundW(sound: *const u16, module: isize, flags: u32) -> i32;
}

const SND_ASYNC: u32 = 0x0001;
const SND_NODEFAULT: u32 = 0x0002;
const SND_FILENAME: u32 = 0x0002_0000;

/// Plays a dataset clip asynchronously, stopping any clip already playing.
pub fn play(file: &str) {
    if Path::new(file).file_name().and_then(|name| name.to_str()) != Some(file) {
        return;
    }
    let path = datasets_dir().join(file);
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: valid NUL-terminated path; sound card playback stays on winmm.
    unsafe {
        PlaySoundW(wide.as_ptr(), 0, SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
    }
}

/// Stops any clip started with [`play`].
pub fn stop_playback() {
    // SAFETY: null sound with no flags stops the active PlaySound playback.
    unsafe {
        PlaySoundW(ptr::null(), 0, 0);
    }
}

fn clips_in(dir: &Path) -> Vec<ClipEntry> {
    std::fs::read_to_string(dir.join("index.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Streaming 16-bit PCM WAV writer (48 kHz mono).
pub struct WavWriter {
    file: File,
    samples: u32,
}

impl WavWriter {
    /// Creates the file and leaves room for the header.
    pub fn create(path: &Path) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = File::create(path)?;
        file.write_all(&[0u8; 44])?;
        Ok(Self { file, samples: 0 })
    }

    /// Appends f32 samples, converting to i16.
    pub fn write(&mut self, samples: &[f32]) -> std::io::Result<()> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &sample in samples {
            let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        self.file.write_all(&bytes)?;
        self.samples += samples.len() as u32;
        Ok(())
    }

    /// Patches the header and flushes. Returns the sample count written.
    pub fn finish(mut self) -> std::io::Result<u32> {
        let data = self.samples * 2;
        let mut header = [0u8; 44];
        header[0..4].copy_from_slice(b"RIFF");
        header[4..8].copy_from_slice(&(36 + data).to_le_bytes());
        header[8..12].copy_from_slice(b"WAVE");
        header[12..16].copy_from_slice(b"fmt ");
        header[16..20].copy_from_slice(&16u32.to_le_bytes());
        header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
        header[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
        header[24..28].copy_from_slice(&48_000u32.to_le_bytes());
        header[28..32].copy_from_slice(&96_000u32.to_le_bytes());
        header[32..34].copy_from_slice(&2u16.to_le_bytes());
        header[34..36].copy_from_slice(&16u16.to_le_bytes());
        header[36..40].copy_from_slice(b"data");
        header[40..44].copy_from_slice(&data.to_le_bytes());
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&header)?;
        self.file.flush()?;
        Ok(self.samples)
    }
}

/// Reads a 48 kHz mono 16-bit WAV (the format this module writes).
pub fn read_wav(path: &Path) -> Result<Vec<f32>, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let bad = |what: &str| format!("{}: {what}", path.display());
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad("not a RIFF/WAVE file"));
    }
    let mut format = None;
    let mut data = None;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]])
            as usize;
        let body = at + 8;
        let end = (body + size).min(bytes.len());
        if id == b"fmt " && end >= body + 16 {
            format = Some((
                u16::from_le_bytes([bytes[body], bytes[body + 1]]),
                u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]),
                u32::from_le_bytes([bytes[body + 4], bytes[body + 5], bytes[body + 6], bytes[body + 7]]),
                u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]),
            ));
        } else if id == b"data" {
            data = Some(&bytes[body..end]);
        }
        at = body + size + (size & 1);
    }
    let Some((encoding, channels, rate, bits)) = format else {
        return Err(bad("missing fmt chunk"));
    };
    if encoding != 1 || channels != 1 || rate != 48_000 || bits != 16 {
        return Err(bad("expected 48 kHz mono 16-bit PCM"));
    }
    let Some(data) = data else {
        return Err(bad("missing data chunk"));
    };
    Ok(data
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / i16::MAX as f32)
        .collect())
}

/// A clip being written on the control thread.
pub struct Recording {
    writer: WavWriter,
    dir: PathBuf,
    category: RecordCategory,
    path: PathBuf,
    created: u64,
    samples: u64,
}

impl Recording {
    /// Opens a new clip for `category` inside [`datasets_dir`].
    pub fn start(category: RecordCategory) -> Result<Self, String> {
        Self::start_in(&datasets_dir(), category)
    }

    /// Opens a new clip in `dir` (tests and alternate datasets).
    pub fn start_in(dir: &Path, category: RecordCategory) -> Result<Self, String> {
        let created = unix_seconds();
        let file = format!("{}-{}.wav", local_stamp(), category.as_str());
        let path = dir.join(&file);
        let writer = WavWriter::create(&path).map_err(|error| error.to_string())?;
        Ok(Self {
            writer,
            dir: dir.to_path_buf(),
            category,
            path,
            created,
            samples: 0,
        })
    }

    /// Appends samples, ignoring anything past [`MAX_SAMPLES`].
    pub fn push(&mut self, samples: &[f32]) -> Result<(), String> {
        let room = MAX_SAMPLES.saturating_sub(self.samples) as usize;
        if room == 0 {
            return Ok(());
        }
        let slice = &samples[..samples.len().min(room)];
        self.writer.write(slice).map_err(|error| error.to_string())?;
        self.samples += slice.len() as u64;
        Ok(())
    }

    /// True once the 30 s cap is reached.
    pub fn is_full(&self) -> bool {
        self.samples >= MAX_SAMPLES
    }

    /// Finalises the WAV and records it in the dataset index.
    pub fn finish(self) -> Result<ClipEntry, String> {
        self.writer.finish().map_err(|error| error.to_string())?;
        let entry = ClipEntry {
            file: self
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string(),
            category: self.category,
            seconds: self.samples as f32 / 48_000.0,
            created: self.created,
        };
        append_index_in(&self.dir, &entry)?;
        Ok(entry)
    }
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn local_stamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let time = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("noisejd-{}-{name}", std::process::id()))
    }

    #[test]
    fn wav_round_trips_samples() {
        let path = temp_path("roundtrip.wav");
        let mut writer = WavWriter::create(&path).expect("create");
        writer.write(&[0.0, 0.5, -0.5, 1.0]).expect("write");
        assert_eq!(writer.finish().expect("finish"), 4);
        let back = read_wav(&path).expect("read");
        assert_eq!(back.len(), 4);
        assert!((back[1] - 0.5).abs() < 1e-3);
        assert!((back[2] + 0.5).abs() < 1e-3);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn foreign_wav_is_rejected() {
        let path = temp_path("stereo.wav");
        std::fs::write(&path, b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x02\x00\x80\xbb\x00\x00\x00\xee\x02\x00\x04\x00\x10\x00data\x00\x00\x00\x00").expect("write");
        assert!(read_wav(&path).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn recording_caps_at_max_length() {
        let dir = temp_path("datasets");
        let mut recording = Recording::start_in(&dir, RecordCategory::Static).expect("start");
        let block = vec![0.0f32; 480];
        while !recording.is_full() {
            recording.push(&block).expect("push");
        }
        assert_eq!(recording.samples, MAX_SAMPLES);
        let entry = recording.finish().expect("finish");
        assert!((entry.seconds - 30.0).abs() < 1e-3);
        assert_eq!(clips_in(&dir).len(), 1);
        assert!(read_wav(&dir.join(&entry.file)).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn removed_clip_leaves_index_and_disk() {
        let dir = temp_path("remove");
        let one = dir.join("20261219-120000-static.wav");
        let two = dir.join("20261219-120005-keep.wav");
        for path in [&one, &two] {
            let mut writer = WavWriter::create(path).expect("create");
            writer.write(&[0.0; 48]).expect("write");
            writer.finish().expect("finish");
        }
        let first = ClipEntry {
            file: "20261219-120000-static.wav".into(),
            category: RecordCategory::Static,
            seconds: 0.001,
            created: 1,
        };
        let second = ClipEntry {
            file: "20261219-120005-keep.wav".into(),
            category: RecordCategory::Keep,
            seconds: 0.001,
            created: 2,
        };
        append_index_in(&dir, &first).expect("index");
        append_index_in(&dir, &second).expect("index");
        remove_in(&dir, &first.file).expect("remove");
        assert!(!one.exists());
        assert_eq!(clips_in(&dir), vec![second]);
        assert!(remove_in(&dir, &first.file).is_err());
        assert!(remove_in(&dir, "../outside.wav").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
