//! Runtime denoiser models.
//!
//! The shipped UL-UNAS checkpoint is only the default. Any ONNX file dropped
//! into `%APPDATA%\NoiseJD\models\` whose streaming signature matches (one
//! 512-bin spectrum in, enhanced spectrum out, three recurrent caches) can be
//! selected instead; cache widths are read from the graph, so retrained
//! checkpoints of the same family work without code changes.
//!
//! Optional sidecar `<model>.json`:
//!
//! ```json
//! {
//!   "name": "UL-UNAS fine-tuned",
//!   "note": "trained on my mic",
//!   "stft": { "rate": 16000, "n_fft": 512, "hop": 256, "window": "hann" }
//! }
//! ```
//!
//! STFT settings come from the graph's own metadata when the export carries
//! them (DPDFNet and GTCRN do); the sidecar covers the rest.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use thiserror::Error;
use tract_onnx::prelude::*;

/// Model rate: UL-UNAS runs at 16 kHz.
pub const SAMPLE_RATE: usize = 16_000;
/// Model hop: 16 ms at [`SAMPLE_RATE`].
pub const HOP: usize = 256;
/// STFT size of the streaming export.
pub const N_FFT: usize = 512;
/// Spectrum bins including Nyquist.
pub const BINS: usize = N_FFT / 2 + 1;

/// Identifier of the compiled-in checkpoint.
pub const BUILTIN_ID: &str = "builtin";

const BUILTIN_BYTES: &[u8] = include_bytes!("../assets/ulunas/ulunas_stream_simple.onnx");

/// Identifier of the bundled full-band medium model.
pub const MEDIUM_ID: &str = "dpdfnet2-48k";
/// Identifier of the bundled full-band large model.
pub const LARGE_ID: &str = "dpdfnet8-48k";
const MEDIUM_BYTES: &[u8] = include_bytes!("../assets/dpdfnet/dpdfnet2_48khz_hr.onnx");
const LARGE_BYTES: &[u8] = include_bytes!("../assets/dpdfnet/dpdfnet8_48khz_hr.onnx");

/// Analysis window a streaming model was trained with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// Periodic Hann (`0.5 - 0.5 cos`).
    Hann,
    /// Square root of the periodic Hann (GTCRN convention).
    SqrtHann,
    /// Vorbis power-complementary window (DeepFilterNet/DPDFNet convention).
    Vorbis,
}

impl Window {
    /// Parses the spellings found in ONNX metadata and sidecars.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "hann" => Some(Self::Hann),
            "hann_sqrt" | "sqrt_hann" => Some(Self::SqrtHann),
            "vorbis" => Some(Self::Vorbis),
            _ => None,
        }
    }

    /// Canonical name written to sidecars.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hann => "hann",
            Self::SqrtHann => "hann_sqrt",
            Self::Vorbis => "vorbis",
        }
    }
}

/// Order of the two non-unit axes in the spectrum tensor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// `[1, bins, 1, 2]` — UL-UNAS, GTCRN, FastEnhancer.
    FreqFirst,
    /// `[1, 1, bins, 2]` — DPDFNet.
    TimeFirst,
}

/// Everything the STFT wrapper needs to drive one model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSpec {
    /// Model sample rate (16 kHz or 48 kHz).
    pub rate: usize,
    /// FFT size; the spectrum has `n_fft / 2 + 1` bins.
    pub n_fft: usize,
    /// Hop between analysis frames, in model-rate samples.
    pub hop: usize,
    /// Analysis/synthesis window.
    pub window: Window,
    /// Spectrum axis order (detected from the graph).
    pub layout: Layout,
}

impl Default for FrameSpec {
    fn default() -> Self {
        Self {
            rate: SAMPLE_RATE,
            n_fft: N_FFT,
            hop: HOP,
            window: Window::Hann,
            layout: Layout::FreqFirst,
        }
    }
}

impl FrameSpec {
    /// Spectrum bins including Nyquist.
    pub fn bins(&self) -> usize {
        self.n_fft / 2 + 1
    }
}

/// Reads the STFT fields a model declares in its own ONNX metadata.
fn frame_from_metadata(meta: &[(String, String)], hint: FrameSpec) -> FrameSpec {
    let get = |key: &str| {
        meta.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let mut frame = hint;
    if let Some(rate) = get("sample_rate").and_then(|value| value.parse().ok()) {
        frame.rate = rate;
    }
    if let Some(n_fft) = get("n_fft").and_then(|value| value.parse().ok()) {
        frame.n_fft = n_fft;
    }
    if let Some(hop) = get("hop_length").and_then(|value| value.parse().ok()) {
        frame.hop = hop;
    }
    if let Some(window) = get("window_type").and_then(Window::parse) {
        frame.window = window;
    }
    frame
}

/// Minimal protobuf walk over an ONNX `ModelProto` collecting the
/// `metadata_props` string pairs (field 14).
fn metadata_props(bytes: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some((field, wire, value)) = read_field(bytes, &mut pos) {
        if field == 14 && wire == 2 {
            if let Some(pair) = string_pair(value) {
                out.push(pair);
            }
        }
    }
    out
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes.get(*pos)?;
        *pos += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// One protobuf field: number, wire type and either the integer or the
/// length-delimited payload.
fn read_field<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<(u64, u8, &'a [u8])> {
    let key = read_varint(bytes, pos)?;
    let field = key >> 3;
    match key & 7 {
        0 => {
            read_varint(bytes, pos)?;
            Some((field, 0, &[]))
        }
        2 => {
            let len = read_varint(bytes, pos)? as usize;
            let payload = bytes.get(*pos..*pos + len)?;
            *pos += len;
            Some((field, 2, payload))
        }
        1 => {
            *pos += 8;
            Some((field, 1, &[]))
        }
        5 => {
            *pos += 4;
            Some((field, 5, &[]))
        }
        _ => None,
    }
}

fn string_pair(payload: &[u8]) -> Option<(String, String)> {
    let mut key = None;
    let mut value = None;
    let mut pos = 0usize;
    while let Some((field, wire, data)) = read_field(payload, &mut pos) {
        if wire == 2 {
            let text = std::str::from_utf8(data).ok()?.to_string();
            match field {
                1 => key = Some(text),
                2 => value = Some(text),
                _ => {}
            }
        }
    }
    Some((key?, value.unwrap_or_default()))
}

/// DPDFNet ships its normalisation states as metadata; seed the flattened
/// state cache with them when present.
fn state_init(meta: &[(String, String)], shapes: &[Vec<usize>]) -> Option<Vec<f32>> {
    let get = |key: &str| meta.iter().find(|(name, _)| name == key).map(|(_, v)| v.as_str());
    let volume: usize = shapes.first()?.iter().product();
    let erb_len: usize = get("erb_norm_state_size")?.parse().ok()?;
    let spec_len: usize = get("spec_norm_state_size")?.parse().ok()?;
    let parse = |text: &str| -> Option<Vec<f32>> {
        text.split(',')
            .map(|value| value.trim().parse().ok())
            .collect()
    };
    let erb = parse(get("erb_norm_init")?)?;
    let spec = parse(get("spec_norm_init")?)?;
    if erb.len() != erb_len || spec.len() != spec_len || erb_len + spec_len > volume {
        return None;
    }
    let mut state = vec![0.0f32; volume];
    state[..erb_len].copy_from_slice(&erb);
    state[erb_len..erb_len + spec_len].copy_from_slice(&spec);
    Some(state)
}

/// Errors from loading or running a model.
#[derive(Debug, Error)]
pub enum ModelError {
    /// No model with that id in the registry.
    #[error("model not found: {0}")]
    NotFound(String),
    /// The file could not be read.
    #[error("cannot read {path}: {source}")]
    Io {
        /// File that failed.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The graph does not have the streaming signature the engine drives.
    #[error("invalid model {0}: {1}")]
    Invalid(String, String),
    /// tract failed to parse, optimise or run the graph.
    #[error("model failed to load: {0}")]
    Load(String),
    /// A frame was passed with the wrong length.
    #[error("bad frame: expected {0} values, got {1}")]
    Frame(usize, usize),
    /// A catalog download failed.
    #[error("download failed: {0}")]
    Download(String),
}

/// One selectable model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelEntry {
    /// Stable id: [`BUILTIN_ID`] or the file stem.
    pub id: String,
    /// Display name from the sidecar, else the file stem.
    pub name: String,
    /// ONNX file (`None` for the built-in checkpoint).
    pub path: Option<PathBuf>,
    /// One short plain-language line, from the sidecar note.
    pub note: String,
    /// Noise kinds this model handles well, in plain words.
    pub good_for: Vec<String>,
    /// Overall usefulness, 1..=5.
    pub quality: u8,
    /// STFT settings from the sidecar (metadata in the graph still wins).
    pub frame: FrameSpec,
}

impl ModelEntry {
    /// True for the compiled-in checkpoint.
    pub fn is_builtin(&self) -> bool {
        self.path.is_none()
    }
}

/// Directory scanned for user models, created on first use.
pub fn models_dir() -> PathBuf {
    let dir = noisejd_core::Settings::data_dir().join("models");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Optional sidecar `<model>.json`:
///
/// ```json
/// {
///   "name": "UL-UNAS fine-tuned",
///   "note": "Trained on my microphone",
///   "good_for": ["my desk fan", "keyboard"],
///   "quality": 4
/// }
/// ```
pub fn list() -> Vec<ModelEntry> {
    let mut entries = vec![
        ModelEntry {
            id: BUILTIN_ID.to_string(),
            name: "UL-UNAS".to_string(),
            path: None,
            note: "Built-in all-rounder".to_string(),
            good_for: vec![
                "fans & hum".to_string(),
                "keyboard".to_string(),
                "street noise".to_string(),
            ],
            quality: 4,
            frame: FrameSpec::default(),
        },
        ModelEntry {
            id: MEDIUM_ID.to_string(),
            name: "DPDFNet 2 (48 kHz)".to_string(),
            path: None,
            note: "Bundled medium — silences steady hiss".to_string(),
            good_for: vec![
                "crisp voice".to_string(),
                "fans & hum".to_string(),
                "street noise".to_string(),
            ],
            quality: 4,
            frame: FrameSpec {
                rate: 48_000,
                n_fft: 960,
                hop: 480,
                window: Window::Vorbis,
                layout: Layout::TimeFirst,
            },
        },
        ModelEntry {
            id: LARGE_ID.to_string(),
            name: "DPDFNet 8 (48 kHz)".to_string(),
            path: None,
            note: "Bundled large — best for voice, heavy on CPU".to_string(),
            good_for: vec![
                "voice detail".to_string(),
                "café chatter".to_string(),
                "street noise".to_string(),
            ],
            quality: 5,
            frame: FrameSpec {
                rate: 48_000,
                n_fft: 960,
                hop: 480,
                window: Window::Vorbis,
                layout: Layout::TimeFirst,
            },
        },
    ];
    let Ok(dir) = std::fs::read_dir(models_dir()) else {
        return entries;
    };
    let mut found: Vec<ModelEntry> = dir
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("onnx")))
        .filter(|path| {
            // Bundled ids resolve to the embedded copies; skip stale downloads
            // of the same models so they never appear twice.
            !path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem == MEDIUM_ID || stem == LARGE_ID)
        })
        .filter_map(|path| entry_for(&path))
        .collect();
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    entries.extend(found);
    entries
}

fn entry_for(path: &Path) -> Option<ModelEntry> {
    let id = path.file_stem()?.to_str()?.to_string();
    let sidecar = read_sidecar(path);
    Some(ModelEntry {
        name: sidecar.name.clone().unwrap_or_else(|| id.clone()),
        note: if sidecar.note.is_empty() {
            "Added model".to_string()
        } else {
            sidecar.note.clone()
        },
        good_for: sidecar.good_for.clone(),
        quality: sidecar.quality.unwrap_or(3).clamp(1, 5),
        id,
        path: Some(path.to_path_buf()),
        frame: frame_from_sidecar(&sidecar),
    })
}

#[derive(Deserialize, Default)]
struct Sidecar {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    good_for: Vec<String>,
    #[serde(default)]
    quality: Option<u8>,
    #[serde(default)]
    stft: Option<SidecarStft>,
}

#[derive(Deserialize, Default)]
struct SidecarStft {
    rate: Option<usize>,
    n_fft: Option<usize>,
    hop: Option<usize>,
    window: Option<String>,
}

fn frame_from_sidecar(sidecar: &Sidecar) -> FrameSpec {
    let mut frame = FrameSpec::default();
    let Some(stft) = &sidecar.stft else {
        return frame;
    };
    if let Some(rate) = stft.rate {
        frame.rate = rate;
    }
    if let Some(n_fft) = stft.n_fft {
        frame.n_fft = n_fft;
    }
    if let Some(hop) = stft.hop {
        frame.hop = hop;
    }
    if let Some(window) = stft.window.as_deref().and_then(Window::parse) {
        frame.window = window;
    }
    frame
}

fn read_sidecar(path: &Path) -> Sidecar {
    let json = path.with_extension("json");
    std::fs::read_to_string(json)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Loads the model with `id`, or the built-in checkpoint for `None`/empty.
pub fn resolve(id: Option<&str>) -> Result<Loaded, ModelError> {
    match id.map(str::trim).filter(|id| !id.is_empty()) {
        None | Some(BUILTIN_ID) => Loaded::from_bytes(BUILTIN_ID, BUILTIN_BYTES),
        Some(MEDIUM_ID) => Loaded::from_bytes(MEDIUM_ID, MEDIUM_BYTES),
        Some(LARGE_ID) => Loaded::from_bytes(LARGE_ID, LARGE_BYTES),
        Some(id) => {
            let entry = list()
                .into_iter()
                .find(|entry| entry.id == id)
                .ok_or_else(|| ModelError::NotFound(id.to_string()))?;
            let path = entry.path.expect("non-builtin entries have a path");
            let bytes = std::fs::read(&path).map_err(|source| ModelError::Io {
                path: path.clone(),
                source,
            })?;
            Loaded::from_bytes_with(&entry.id, &bytes, Some(entry.frame))
        }
    }
}

/// A parsed, validated model ready to run one hop at a time.
pub struct Loaded {
    id: String,
    model: Arc<TypedRunnableModel>,
    /// Concrete shape of each recurrent cache tensor, in input order.
    cache_shapes: Vec<Vec<usize>>,
    /// Seed values for the first cache (DPDFNet normalisation state).
    cache_init: Option<Vec<f32>>,
    /// STFT parameters detected from the graph and its metadata.
    spec: FrameSpec,
    /// Spectrum bins including Nyquist.
    bins: usize,
}

impl Loaded {
    /// Parses and validates an ONNX streaming export with default STFT
    /// settings; models may override them in their own metadata.
    pub fn from_bytes(id: &str, bytes: &[u8]) -> Result<Self, ModelError> {
        Self::from_bytes_with(id, bytes, None)
    }

    /// Parses and validates an ONNX streaming export. STFT fields missing
    /// from the graph's metadata fall back to `hint`, then to the built-in
    /// 512/256 Hann defaults.
    pub fn from_bytes_with(
        id: &str,
        bytes: &[u8],
        hint: Option<FrameSpec>,
    ) -> Result<Self, ModelError> {
        let mut cursor = std::io::Cursor::new(bytes);
        let typed = tract_onnx::onnx()
            .model_for_read(&mut cursor)
            .and_then(|model| model.into_optimized())
            .map_err(|error| ModelError::Load(error.to_string()))?;
        let meta = metadata_props(bytes);
        let hint = frame_from_metadata(&meta, hint.unwrap_or_default());
        let (cache_shapes, layout) = validate_signature(id, &typed, hint)?;
        let spec = FrameSpec { layout, ..hint };
        let bins = spec.bins();
        let cache_init = state_init(&meta, &cache_shapes);
        let model = typed
            .into_runnable()
            .map_err(|error| ModelError::Load(error.to_string()))?;
        Ok(Self {
            id: id.to_string(),
            model,
            cache_shapes,
            cache_init,
            spec,
            bins,
        })
    }

    /// Id this model was resolved under.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// STFT settings this model is driven with.
    pub fn spec(&self) -> FrameSpec {
        self.spec
    }

    /// Spectrum bins the model expects per frame.
    pub fn bins(&self) -> usize {
        self.bins
    }

    /// Zeroed recurrent cache tensors for a fresh stream, with any
    /// metadata-provided normalisation state seeded into the first cache.
    pub fn new_caches(&self) -> Vec<Tensor> {
        self.cache_shapes
            .iter()
            .enumerate()
            .map(|(index, shape)| {
                if index == 0 {
                    if let Some(init) = &self.cache_init {
                        let volume: usize = shape.iter().product();
                        if init.len() == volume {
                            let array = tract_ndarray::ArrayD::from_shape_vec(
                                tract_ndarray::IxDyn(shape),
                                init.clone(),
                            )
                            .expect("cache init matches its shape");
                            return Tensor::from(array);
                        }
                    }
                }
                zeros(shape)
            })
            .collect()
    }

    /// Runs one spectrum frame, updating `caches` in place, and returns the
    /// enhanced spectrum as `bins * 2` interleaved re/im values.
    pub fn run(&self, mix: &[f32], caches: &mut [Tensor]) -> Result<Vec<f32>, ModelError> {
        let bins = self.bins;
        if mix.len() != bins * 2 {
            return Err(ModelError::Frame(bins * 2, mix.len()));
        }
        if caches.len() != self.cache_shapes.len() {
            return Err(ModelError::Frame(self.cache_shapes.len(), caches.len()));
        }
        let tensor = match self.spec.layout {
            Layout::FreqFirst => tract_ndarray::Array4::<f32>::from_shape_vec(
                (1, bins, 1, 2),
                mix.to_vec(),
            ),
            Layout::TimeFirst => tract_ndarray::Array4::<f32>::from_shape_vec(
                (1, 1, bins, 2),
                mix.to_vec(),
            ),
        }
        .map_err(|error| ModelError::Load(error.to_string()))?;
        let mut inputs = tvec![Tensor::from(tensor).into()];
        for (slot, shape) in caches.iter_mut().zip(&self.cache_shapes) {
            let fresh = zeros(shape);
            inputs.push(std::mem::replace(slot, fresh).into());
        }
        let outputs = self
            .model
            .run(inputs)
            .map_err(|error| ModelError::Load(error.to_string()))?;
        let enhanced = outputs[0]
            .to_plain_array_view::<f32>()
            .map_err(|error| ModelError::Load(error.to_string()))?;
        let values: Vec<f32> = enhanced.iter().copied().collect();
        if values.len() != bins * 2 {
            return Err(ModelError::Frame(bins * 2, values.len()));
        }
        for (slot, output) in caches.iter_mut().zip(outputs.iter().skip(1)) {
            *slot = output.clone().into_tensor();
        }
        Ok(values)
    }
}

fn zeros(shape: &[usize]) -> Tensor {
    Tensor::from(tract_ndarray::ArrayD::<f32>::zeros(tract_ndarray::IxDyn(shape)))
}

/// Accepts the streaming export shape used by UL-UNAS, GTCRN, DPDFNet and
/// FastEnhancer: one spectrum in (`[1, bins, 1, 2]` or `[1, 1, bins, 2]`),
/// any number of recurrent cache tensors of arbitrary (but static) shape, and
/// the enhanced spectrum plus updated caches out.
fn validate_signature(
    id: &str,
    typed: &TypedModel,
    frame: FrameSpec,
) -> Result<(Vec<Vec<usize>>, Layout), ModelError> {
    let invalid = |what: String| ModelError::Invalid(id.to_string(), what);
    if typed.inputs.len() < 2 {
        return Err(invalid(format!(
            "expected a spectrum input plus caches, found {} inputs",
            typed.inputs.len()
        )));
    }
    if typed.outputs.len() != typed.inputs.len() {
        return Err(invalid(format!(
            "expected {} outputs (spectrum + caches), found {}",
            typed.inputs.len(),
            typed.outputs.len()
        )));
    }
    if !frame.n_fft.is_multiple_of(2) || frame.n_fft < 16 {
        return Err(invalid(format!("unusable FFT size {}", frame.n_fft)));
    }
    if frame.hop == 0 || frame.hop > frame.n_fft / 2 {
        return Err(invalid(format!(
            "unusable hop {} for FFT size {}",
            frame.hop, frame.n_fft
        )));
    }
    if frame.rate != SAMPLE_RATE && frame.rate != 48_000 {
        return Err(invalid(format!(
            "unsupported model rate {} (16 kHz or 48 kHz expected)",
            frame.rate
        )));
    }
    let fact = typed
        .outlet_fact(typed.inputs[0])
        .map_err(|error| invalid(error.to_string()))?;
    let dims = fact
        .shape
        .as_concrete()
        .ok_or_else(|| invalid("spectrum input has unknown shape".into()))?;
    let layout = match dims {
        [1, bins, 1, 2] => Some((Layout::FreqFirst, *bins)),
        [1, 1, bins, 2] => Some((Layout::TimeFirst, *bins)),
        _ => None,
    };
    let Some((layout, bins)) = layout else {
        return Err(invalid(format!(
            "spectrum input must be [1, bins, 1, 2] or [1, 1, bins, 2], found {dims:?}"
        )));
    };
    if 2 * (bins - 1) != frame.n_fft {
        return Err(invalid(format!(
            "spectrum has {bins} bins but FFT size {} implies {}; \
             add stft.n_fft to the model's .json sidecar",
            frame.n_fft,
            frame.n_fft / 2 + 1
        )));
    }
    let mut shapes = Vec::with_capacity(typed.inputs.len() - 1);
    for (index, outlet) in typed.inputs.iter().enumerate().skip(1) {
        let fact = typed
            .outlet_fact(*outlet)
            .map_err(|error| invalid(error.to_string()))?;
        let dims = fact
            .shape
            .as_concrete()
            .ok_or_else(|| invalid(format!("input {index} has unknown shape")))?;
        let volume: usize = dims.iter().product();
        if volume == 0 || volume > 4_000_000 {
            return Err(invalid(format!(
                "cache input {index} has unusable shape {dims:?}"
            )));
        }
        shapes.push(dims.to_vec());
    }
    let out = typed
        .outlet_fact(typed.outputs[0])
        .map_err(|error| invalid(error.to_string()))?;
    let out_dims = out
        .shape
        .as_concrete()
        .ok_or_else(|| invalid("output 0 has unknown shape".into()))?;
    if out_dims != dims {
        return Err(invalid(format!(
            "enhanced spectrum output must match the input shape {dims:?}, found {out_dims:?}"
        )));
    }
    Ok((shapes, layout))
}

/// A model that can be downloaded into the registry.
pub struct CatalogEntry {
    /// Stable id, also the installed file stem.
    pub id: &'static str,
    /// Display name.
    pub name: &'static str,
    /// One plain-language line.
    pub note: &'static str,
    /// Noise kinds it handles well.
    pub good_for: &'static [&'static str],
    /// Overall usefulness, 1..=5.
    pub quality: u8,
    /// HTTPS source.
    pub url: &'static str,
    /// Expected size in bytes.
    pub size: u64,
    /// STFT settings for models that do not declare them in the graph.
    pub frame: FrameSpec,
}

const fn frame(rate: usize, n_fft: usize, hop: usize, window: Window) -> FrameSpec {
    FrameSpec {
        rate,
        n_fft,
        hop,
        window,
        layout: Layout::FreqFirst,
    }
}

const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "ulunas-stream-full",
        name: "UL-UNAS Full",
        note: "Official graph, same model as built-in",
        good_for: &["fans & hum", "keyboard", "street noise"],
        quality: 4,
        url: "https://raw.githubusercontent.com/Xiaobin-Rong/ul-unas/main/ulunas_onnx/onnx_models/ulunas_stream.onnx",
        size: 1_170_924,
        frame: frame(16_000, 512, 256, Window::Hann),
    },
    CatalogEntry {
        id: "gtcrn",
        name: "GTCRN",
        note: "Tiny 2024 model, great on steady noise",
        good_for: &["fans & hum", "keyboard", "traffic"],
        quality: 4,
        url: "https://raw.githubusercontent.com/Xiaobin-Rong/gtcrn/main/stream/onnx_models/gtcrn_simple.onnx",
        size: 535_638,
        frame: frame(16_000, 512, 256, Window::SqrtHann),
    },
    CatalogEntry {
        id: "dpdfnet_baseline",
        name: "DPDFNet Baseline",
        note: "2026 family, lowest CPU of the group",
        good_for: &["fans & hum", "keyboard", "hiss"],
        quality: 3,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/dpdfnet_baseline.onnx",
        size: 8_791_035,
        frame: frame(16_000, 320, 160, Window::Vorbis),
    },
    CatalogEntry {
        id: "dpdfnet2",
        name: "DPDFNet 2",
        note: "2026 all-rounder, good size/quality balance",
        good_for: &["fans & hum", "keyboard", "street noise"],
        quality: 4,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/dpdfnet2.onnx",
        size: 10_249_356,
        frame: frame(16_000, 320, 160, Window::Vorbis),
    },
    CatalogEntry {
        id: "dpdfnet4",
        name: "DPDFNet 4",
        note: "2026 step up in clarity, still desktop-light",
        good_for: &["street noise", "café chatter", "keyboard"],
        quality: 4,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/dpdfnet4.onnx",
        size: 11_707_436,
        frame: frame(16_000, 320, 160, Window::Vorbis),
    },
    CatalogEntry {
        id: "dpdfnet8",
        name: "DPDFNet 8",
        note: "Best 2026 quality here, heaviest of the 16 kHz group",
        good_for: &["street noise", "café chatter", "music bleed"],
        quality: 5,
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/dpdfnet8.onnx",
        size: 14_623_619,
        frame: frame(16_000, 320, 160, Window::Vorbis),
    },
    CatalogEntry {
        id: "fastenhancer-b",
        name: "FastEnhancer B",
        note: "2026 48 kHz, fastest of the family",
        good_for: &["fans & hum", "keyboard"],
        quality: 3,
        url: "https://github.com/aask1357/fastenhancer/releases/download/onnx-48khz-v1/fastenhancer_b_spec.onnx",
        size: 444_150,
        frame: frame(48_000, 1024, 512, Window::Hann),
    },
    CatalogEntry {
        id: "fastenhancer-t",
        name: "FastEnhancer T",
        note: "2026 48 kHz, tiny and quick",
        good_for: &["fans & hum", "keyboard"],
        quality: 3,
        url: "https://github.com/aask1357/fastenhancer/releases/download/onnx-48khz-v1/fastenhancer_t_spec.onnx",
        size: 144_919,
        frame: frame(48_000, 1024, 512, Window::Hann),
    },
    CatalogEntry {
        id: "fastenhancer-s",
        name: "FastEnhancer S",
        note: "2026 48 kHz, small step up from T",
        good_for: &["fans & hum", "keyboard", "traffic"],
        quality: 4,
        url: "https://github.com/aask1357/fastenhancer/releases/download/onnx-48khz-v1/fastenhancer_s_spec.onnx",
        size: 872_039,
        frame: frame(48_000, 1024, 512, Window::Hann),
    },
    CatalogEntry {
        id: "fastenhancer-m",
        name: "FastEnhancer M",
        note: "2026 48 kHz, lower latency hop",
        good_for: &["street noise", "keyboard", "fans & hum"],
        quality: 4,
        url: "https://github.com/aask1357/fastenhancer/releases/download/onnx-48khz-v1/fastenhancer_m_spec.onnx",
        size: 2_097_348,
        frame: frame(48_000, 1024, 320, Window::Hann),
    },
    CatalogEntry {
        id: "fastenhancer-l",
        name: "FastEnhancer L",
        note: "2026 48 kHz, strongest and lowest latency",
        good_for: &["street noise", "café chatter", "music bleed"],
        quality: 5,
        url: "https://github.com/aask1357/fastenhancer/releases/download/onnx-48khz-v1/fastenhancer_l_spec.onnx",
        size: 4_589_899,
        frame: frame(48_000, 1024, 200, Window::Hann),
    },
];

/// Models the lab can fetch into the registry.
pub fn catalog() -> &'static [CatalogEntry] {
    CATALOG
}

/// Destination of a catalog model in [`models_dir`].
pub fn catalog_path(entry: &CatalogEntry) -> PathBuf {
    models_dir().join(format!("{}.onnx", entry.id))
}

/// True when the catalog model is already in the registry directory.
pub fn catalog_installed(entry: &CatalogEntry) -> bool {
    catalog_path(entry).is_file()
}

/// Downloads, validates and installs a catalog model with its sidecar.
pub fn download(
    entry: &CatalogEntry,
    progress: &mut dyn FnMut(u64),
) -> Result<(), ModelError> {
    let bytes = http_get(entry.url, progress)?;
    Loaded::from_bytes_with(entry.id, &bytes, Some(entry.frame))?;
    let path = catalog_path(entry);
    let temp = path.with_extension("onnx.download");
    std::fs::write(&temp, &bytes).map_err(|error| ModelError::Download(error.to_string()))?;
    std::fs::rename(&temp, &path).map_err(|error| ModelError::Download(error.to_string()))?;
    let sidecar = serde_json::json!({
        "name": entry.name,
        "note": entry.note,
        "good_for": entry.good_for,
        "quality": entry.quality,
        "stft": {
            "rate": entry.frame.rate,
            "n_fft": entry.frame.n_fft,
            "hop": entry.frame.hop,
            "window": entry.frame.window.as_str(),
        },
    });
    std::fs::write(path.with_extension("json"), sidecar.to_string())
        .map_err(|error| ModelError::Download(error.to_string()))?;
    Ok(())
}

/// Minimal HTTPS GET through WinHTTP (no runtime dependency beyond Windows).
fn http_get(url: &str, progress: &mut dyn FnMut(u64)) -> Result<Vec<u8>, ModelError> {
    use windows::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_OPEN_REQUEST_FLAGS, WinHttpCloseHandle,
        WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    };
    use windows::core::{PCWSTR, w};

    const LIMIT: usize = 64 * 1024 * 1024;
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| ModelError::Download(format!("unsupported url: {url}")))?;
    let (host, path) = rest
        .split_once('/')
        .ok_or_else(|| ModelError::Download(format!("malformed url: {url}")))?;
    let host: Vec<u16> = host.encode_utf16().chain([0]).collect();
    let path: Vec<u16> = format!("/{path}").encode_utf16().chain([0]).collect();
    let fail = |what: &str| ModelError::Download(format!("{what} ({url})"));

    unsafe {
        let session = WinHttpOpen(
            w!("NoiseJD/1.0"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(fail("cannot open an HTTP session"));
        }
        let connect = WinHttpConnect(session, PCWSTR(host.as_ptr()), 443, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return Err(fail("cannot reach the server"));
        }
        let request = WinHttpOpenRequest(
            connect,
            w!("GET"),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_OPEN_REQUEST_FLAGS(0x0080_0000), // WINHTTP_FLAG_SECURE
        );
        if request.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err(fail("cannot build the request"));
        }
        let mut data = Vec::new();
        let last = || {
            let code = windows::Win32::Foundation::GetLastError().0;
            fail(&format!("WinHTTP error {code}"))
        };
        let outcome = (|| -> Result<(), ModelError> {
            WinHttpSendRequest(request, None, None, 0, 0, 0).map_err(|_| last())?;
            WinHttpReceiveResponse(request, std::ptr::null_mut()).map_err(|_| last())?;
            loop {
                let mut available = 0u32;
                WinHttpQueryDataAvailable(request, &mut available).map_err(|_| last())?;
                if available == 0 {
                    break;
                }
                let mut buffer = vec![0u8; available as usize];
                let mut read = 0u32;
                WinHttpReadData(
                    request,
                    buffer.as_mut_ptr() as *mut core::ffi::c_void,
                    available,
                    &mut read,
                )
                .map_err(|_| last())?;
                if read == 0 {
                    break;
                }
                buffer.truncate(read as usize);
                data.extend_from_slice(&buffer);
                if data.len() > LIMIT {
                    return Err(fail("download is too large"));
                }
                progress(data.len() as u64);
            }
            Ok(())
        })();
        let _ = WinHttpCloseHandle(request);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
        outcome?;
        Ok(data)
    }
}

/// Reference spectrum frames and expected enhanced output of the built-in
/// checkpoint, for parity tests. Raw little-endian f32 values.
pub fn builtin_parity() -> (&'static [u8], &'static [u8]) {
    (
        include_bytes!("../assets/ulunas/parity_mix.bin"),
        include_bytes!("../assets/ulunas/parity_out.bin"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_signature_is_the_streaming_export() {
        let loaded = Loaded::from_bytes(BUILTIN_ID, BUILTIN_BYTES).expect("builtin loads");
        assert_eq!(loaded.cache_shapes, [[1, 5358], [1, 402], [1, 1056]]);
        assert_eq!(loaded.new_caches().len(), 3);
    }

    #[test]
    fn catalog_entries_are_well_formed() {
        for entry in catalog() {
            assert!(entry.url.starts_with("https://"), "{}", entry.id);
            assert!(entry.size > 100_000, "{}", entry.id);
            assert!((1..=5).contains(&entry.quality), "{}", entry.id);
            assert!(
                entry.frame.rate == SAMPLE_RATE || entry.frame.rate == 48_000,
                "{}",
                entry.id
            );
            assert!(
                entry.frame.hop > 0 && entry.frame.hop <= entry.frame.n_fft / 2,
                "{}",
                entry.id
            );
        }
        let mut ids: Vec<_> = catalog().iter().map(|entry| entry.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), catalog().len());
    }

    #[test]
    #[ignore = "downloads from the network"]
    fn catalog_urls_serve_valid_models() {
        for entry in catalog() {
            let mut received = 0u64;
            let data = http_get(entry.url, &mut |bytes| received = bytes).expect("download");
            assert!(received >= 100_000, "{}", entry.id);
            let loaded = Loaded::from_bytes_with(entry.id, &data, Some(entry.frame))
                .unwrap_or_else(|error| panic!("{}: {error}", entry.id));
            assert_eq!(loaded.spec().n_fft, entry.frame.n_fft, "{}", entry.id);
            let mut caches = loaded.new_caches();
            let mut spectrum = vec![0.0f32; loaded.bins() * 2];
            for (index, value) in spectrum.iter_mut().enumerate() {
                *value = if index % 2 == 0 { 1e-3 } else { 0.0 };
            }
            let enhanced = loaded
                .run(&spectrum, &mut caches)
                .unwrap_or_else(|error| panic!("{}: {error}", entry.id));
            assert_eq!(enhanced.len(), loaded.bins() * 2, "{}", entry.id);
            assert!(
                enhanced.iter().all(|value| value.is_finite()),
                "{}",
                entry.id
            );
        }
    }

    #[test]
    fn bundled_medium_and_large_load_and_run() {
        for id in [MEDIUM_ID, LARGE_ID] {
            let loaded = resolve(Some(id)).expect("bundled model loads");
            assert_eq!(loaded.spec().rate, 48_000, "{id}");
            assert_eq!(loaded.bins(), 481, "{id}");
            assert_eq!(loaded.spec().layout, Layout::TimeFirst, "{id}");
            let mut caches = loaded.new_caches();
            let mut spectrum = vec![0.0f32; loaded.bins() * 2];
            for (index, value) in spectrum.iter_mut().enumerate() {
                *value = if index % 2 == 0 { 1e-4 } else { 0.0 };
            }
            let enhanced = loaded.run(&spectrum, &mut caches).expect("runs");
            assert_eq!(enhanced.len(), 962);
            assert!(enhanced.iter().all(|value| value.is_finite()), "{id}");
        }
    }

    #[test]
    fn builtin_runs_one_frame() {
        let loaded = Loaded::from_bytes(BUILTIN_ID, BUILTIN_BYTES).expect("builtin loads");
        let mut caches = loaded.new_caches();
        let enhanced = loaded.run(&[0.0; BINS * 2], &mut caches).expect("runs");
        assert_eq!(enhanced.len(), BINS * 2);
    }

    #[test]
    fn garbage_is_rejected_not_panicked() {
        let result = Loaded::from_bytes("junk", b"not a model");
        assert!(matches!(result, Err(ModelError::Load(_))));
    }
}
