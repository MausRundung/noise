//! Native Win32 shell: one window painted with GDI+, no GPU context.
//!
//! Title bar, suppression card, device rows, options and footer drawn in the
//! shared zinc/Segoe palette. With no OpenGL driver threads, only the main
//! thread, the tray inbox and the single WASAPI thread run in our process.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use noisejd_audio::{
    AudioHandle, BenchResult, Cleanup, RecordCategory, StartConfig, Status, bench, recorder,
};
use noisejd_core::{APP_NAME, Settings};
use noisejd_model::ModelEntry;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DC_BRUSH, DeleteDC,
    DeleteObject, EndPaint, FillRect, GetDC, GetStockObject, HBRUSH, HDC, InvalidateRect,
    PAINTSTRUCT, ReleaseDC, SRCCOPY, SelectObject, SetDCBrushColor,
};
use windows::Win32::Graphics::GdiPlus::{
    FillModeAlternate, FontStyleRegular, GdipAddPathArc, GdipClosePathFigure,
    GdipCreateBitmapFromScan0, GdipCreateFont, GdipCreateFontFamilyFromName, GdipCreateFromHDC,
    GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipCreateStringFormat, GdipDeleteBrush,
    GdipDeleteFont, GdipDeleteFontFamily, GdipDeleteGraphics, GdipDeletePath, GdipDeletePen,
    GdipDeleteStringFormat, GdipDisposeImage, GdipDrawImageRectI, GdipDrawLine, GdipDrawPath,
    GdipDrawString, GdipFillEllipse, GdipFillPath, GdipFillPolygon, GdipFillRectangle,
    GdipGraphicsClear, GdipMeasureString, GdipSetInterpolationMode, GdipSetPixelOffsetMode,
    GdipSetSmoothingMode, GdipSetStringFormatAlign, GdipSetStringFormatLineAlign,
    GdipSetTextRenderingHint, GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GpBitmap,
    GpFont, GpFontFamily, GpGraphics, GpImage, GpPath, GpPen, GpSolidFill, GpStringFormat,
    InterpolationModeHighQualityBicubic, PixelOffsetModeHighQuality, PointF, RectF,
    SmoothingModeAntiAlias, StringAlignment, StringAlignmentCenter, StringAlignmentNear,
    TextRenderingHintClearTypeGridFit, UnitPixel,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetMessageW, GetWindowLongPtrW, GetWindowRect,
    HTCAPTION, HTCLIENT, IDC_ARROW, KillTimer, LoadCursorW, LoadIconW, MSG, PostQuitMessage,
    RegisterClassW, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_KEYDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE, WM_NCHITTEST, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_POPUP, WS_VISIBLE, SW_SHOWNORMAL,
};
use windows::core::{PCWSTR, w};

use crate::{platform, tray};

const WINDOW_W: f32 = 440.0;
const WINDOW_H: f32 = 690.0;
const TITLEBAR_H: f32 = 44.0;
/// Left edge of the titlebar action chips (Lab, minimize, close); everything
/// before it is the drag handle.
const TITLE_ACTIONS_X: f32 = 300.0;
/// One-click clips stop by themselves after this long.
const RECORD_AUTO_STOP: f32 = 15.0;

const BG: u32 = 0xFF0A0A0B;
const SURFACE: u32 = 0xFF141416;
const SURFACE_HI: u32 = 0xFF1C1C20;
const BORDER: u32 = 0xFF2A2A2F;
const INK: u32 = 0xFFF4F4F5;
const MUTED: u32 = 0xFFA1A1AA;
const FIELD: u32 = 0xFF0F0F11;
const GREEN: u32 = 0xFF4ADE80;
const AMBER: u32 = 0xFFFBBF24;
const RED: u32 = 0xFFEF4444;

const SYSTEM_DEFAULT: &str = "System default";
const BUFFER_CHOICES: [(u32, &str); 3] = [(240, "5 ms"), (480, "10 ms"), (960, "20 ms")];
const CLEANUP_CHOICES: [(Cleanup, &str); 3] = [
    (Cleanup::Light, "Light"),
    (Cleanup::Standard, "Standard"),
    (Cleanup::Strong, "Strong"),
];

/// The three presets offered above the full model list.
struct ModelTier {
    title: &'static str,
    /// Catalog id; `None` is the compiled-in checkpoint.
    model: Option<&'static str>,
    caption: &'static str,
}

/// True when the running model id belongs to the tier. The catalog copy of
/// the built-in checkpoint counts as Small too.
fn tier_contains(tier: &ModelTier, id: &str) -> bool {
    match tier.model {
        None => id == noisejd_model::BUILTIN_ID || id == "ulunas-stream-full",
        Some(model) => model == id,
    }
}

const TIERS: [ModelTier; 3] = [
    ModelTier {
        title: "Small",
        model: None,
        caption: "Fastest — built-in, runs on any PC",
    },
    ModelTier {
        title: "Medium",
        model: Some(noisejd_model::MEDIUM_ID),
        caption: "Balanced — full-band, silences steady hiss",
    },
    ModelTier {
        title: "Large",
        model: Some(noisejd_model::LARGE_ID),
        caption: "Best for voice — full-band, keeps more detail",
    },
];

const WM_WAKE: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_ID: usize = 1;

#[derive(Clone, Copy)]
struct Fonts {
    regular: [*mut GpFont; 8],
    semibold: [*mut GpFont; 2],
    format_near: *mut GpStringFormat,
    format_center: *mut GpStringFormat,
}

const F_REGULAR: [f32; 8] = [9.0, 9.5, 10.0, 10.5, 11.5, 12.0, 12.5, 20.0];

impl Fonts {
    unsafe fn new(scale: f32) -> Option<Self> {
        unsafe {
            let regular_family = family("Segoe UI")?;
            let semibold_family = family("Segoe UI Semibold").or_else(|| family("Segoe UI"))?;
            let mut regular = [ptr::null_mut(); 8];
            for (slot, size) in regular.iter_mut().zip(F_REGULAR) {
                *slot = font(regular_family, size * scale)?;
            }
            let mut semibold = [ptr::null_mut(); 2];
            for (slot, size) in semibold.iter_mut().zip([12.5f32, 20.0]) {
                *slot = font(semibold_family, size * scale)?;
            }
            GdipDeleteFontFamily(regular_family);
            GdipDeleteFontFamily(semibold_family);
            let mut format_near = ptr::null_mut();
            GdipCreateStringFormat(0, 0, &mut format_near);
            GdipSetStringFormatAlign(format_near, StringAlignmentNear);
            GdipSetStringFormatLineAlign(format_near, StringAlignmentCenter);
            let mut format_center = ptr::null_mut();
            GdipCreateStringFormat(0, 0, &mut format_center);
            GdipSetStringFormatAlign(format_center, StringAlignmentCenter);
            GdipSetStringFormatLineAlign(format_center, StringAlignmentCenter);
            Some(Self {
                regular,
                semibold,
                format_near,
                format_center,
            })
        }
    }

    fn reg(&self, index: usize) -> *mut GpFont {
        self.regular[index]
    }
}

unsafe fn family(name: &str) -> Option<*mut GpFontFamily> {
    unsafe {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let mut family = ptr::null_mut();
        GdipCreateFontFamilyFromName(PCWSTR(wide.as_ptr()), ptr::null_mut(), &mut family).ok()?;
        Some(family)
    }
}

unsafe fn font(family: *mut GpFontFamily, pixels: f32) -> Option<*mut GpFont> {
    unsafe {
        let mut font = ptr::null_mut();
        GdipCreateFont(family, pixels, FontStyleRegular.0, UnitPixel, &mut font).ok()?;
        Some(font)
    }
}

trait StatusExt {
    fn ok(self) -> Option<()>;
}

impl StatusExt for windows::Win32::Graphics::GdiPlus::Status {
    fn ok(self) -> Option<()> {
        (self.0 == 0).then_some(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Bypass,
    Cleanup(usize),
    Buffer(usize),
    Select,
    SelectItem(usize),
    Rescan,
    Tone,
    Copy,
    Autostart,
    Lab,
    ModelSelect,
    ModelItem(usize),
    Tier(usize),
    AddModel,
    CatalogOpen,
    CatalogItem(usize),
    Rec(usize),
    RemoveClip(usize),
    BenchAll,
    ModelsRefresh,
    Min,
    Close,
}

/// One row of the benchmark table.
struct BenchRow {
    label: String,
    result: Option<BenchResult>,
    error: Option<String>,
}

/// Progress messages from the benchmark worker thread.
enum BenchMsg {
    Row(String, Result<BenchResult, String>),
    Done,
}

struct Toast {
    text: String,
    error: bool,
    created: Instant,
}

pub struct Native {
    hwnd: HWND,
    scale: f32,
    settings: Settings,
    handle: AudioHandle,
    status: Status,
    status_rev: u64,
    input_options: Vec<String>,
    mic_full: String,
    mic_short: String,
    autostart_on: bool,
    tray: Option<tray::Tray>,
    fonts: Option<Fonts>,
    logo: *mut GpBitmap,
    logo_pixels: Vec<u8>,
    logo_px: i32,
    token: usize,
    hits: Vec<(Hit, RectF)>,
    dropdown_open: bool,
    dropdown_rect: RectF,
    select_rect: RectF,
    meter_rect: RectF,
    hover: Option<Hit>,
    cursor: POINT,
    hover_inside: bool,
    toast: Option<Toast>,
    hidden: bool,
    quit: bool,
    last_save: Instant,
    dirty: bool,
    timer_ms: u32,
    lab: bool,
    models: Vec<ModelEntry>,
    clips: Vec<recorder::ClipEntry>,
    bench_rx: Option<Receiver<BenchMsg>>,
    bench_rows: Vec<BenchRow>,
    model_dropdown: bool,
    model_filter: String,
    model_highlight: usize,
    model_select_rect: RectF,
    model_dropdown_rect: RectF,
    catalog: &'static [noisejd_model::CatalogEntry],
    catalog_dropdown: bool,
    catalog_filter: String,
    catalog_highlight: usize,
    catalog_anchor: RectF,
    catalog_dropdown_rect: RectF,
    /// Model switch waiting for the engine to confirm (status id, display name).
    pending_model: Option<(String, String)>,
    dn_index: Option<usize>,
    dn_progress: Arc<AtomicU64>,
    dn_rx: Option<Receiver<Result<(), String>>>,
}

impl Native {
    fn new(settings: Settings, audio_enabled: bool, start_hidden: bool) -> Self {
        let start = StartConfig {
            input: settings.input_device.clone(),
            output: None,
            buffer_samples: settings.buffer_samples,
            model: settings.model.clone(),
        };
        let handle = AudioHandle::spawn(start, settings.bypass, settings.cleanup, audio_enabled);
        let mut app = Self {
            hwnd: HWND(ptr::null_mut()),
            scale: 1.0,
            settings,
            handle,
            status: Status::default(),
            status_rev: u64::MAX,
            input_options: vec![SYSTEM_DEFAULT.to_string()],
            mic_full: "CABLE Output (VB-Audio Virtual Cable)".to_string(),
            mic_short: "CABLE Output".to_string(),
            autostart_on: platform::autostart_enabled(),
            tray: None,
            fonts: None,
            logo: ptr::null_mut(),
            logo_pixels: Vec::new(),
            logo_px: 0,
            token: 0,
            hits: Vec::new(),
            dropdown_open: false,
            dropdown_rect: RectF::default(),
            select_rect: RectF::default(),
            meter_rect: RectF::default(),
            hover: None,
            cursor: POINT::default(),
            hover_inside: false,
            toast: None,
            hidden: start_hidden,
            quit: false,
            last_save: Instant::now(),
            dirty: false,
            timer_ms: 250,
            lab: false,
            models: noisejd_model::list(),
            clips: recorder::clips(),
            bench_rx: None,
            bench_rows: Vec::new(),
            model_dropdown: false,
            model_filter: String::new(),
            model_highlight: 0,
            model_select_rect: RectF::default(),
            model_dropdown_rect: RectF::default(),
            catalog: noisejd_model::catalog(),
            catalog_dropdown: false,
            catalog_filter: String::new(),
            catalog_highlight: 0,
            catalog_anchor: RectF::default(),
            catalog_dropdown_rect: RectF::default(),
            pending_model: None,
            dn_index: None,
            dn_progress: Arc::new(AtomicU64::new(0)),
            dn_rx: None,
        };
        app.start_gdiplus();
        app
    }

    fn start_gdiplus(&mut self) {
        unsafe {
            let input = GdiplusStartupInput {
                GdiplusVersion: 1,
                ..Default::default()
            };
            let mut token = 0usize;
            GdiplusStartup(&mut token, &input, ptr::null_mut());
            self.token = token;
        }
    }

    fn ensure_fonts(&mut self, scale: f32) {
        if (self.scale - scale).abs() > 0.001 {
            unsafe {
                if let Some(fonts) = self.fonts.take() {
                    for font in fonts.regular.iter().chain(fonts.semibold.iter()) {
                        GdipDeleteFont(*font);
                    }
                    GdipDeleteStringFormat(fonts.format_near);
                    GdipDeleteStringFormat(fonts.format_center);
                }
                if !self.logo.is_null() {
                    GdipDisposeImage(self.logo as *mut GpImage);
                    self.logo = ptr::null_mut();
                    self.logo_pixels = Vec::new();
                    self.logo_px = 0;
                }
            }
            self.scale = scale;
        }
        if self.fonts.is_none() {
            self.fonts = unsafe { Fonts::new(scale) };
        }
        if self.logo.is_null() {
            let px = (22.0 * scale).round().max(1.0) as i32;
            let (pixels, bitmap) = unsafe { make_logo(px) };
            self.logo = bitmap;
            self.logo_pixels = pixels;
            self.logo_px = px;
        }
    }

    fn poll(&mut self) {
        let rev = self.handle.status_rev();
        if rev != self.status_rev {
            self.status_rev = rev;
            self.status = self.handle.status();
            self.rebuild_labels();
            if self.lab {
                self.clips = recorder::clips();
            }
            if let Some(error) = self.status.error.clone() {
                self.pending_model = None;
                self.toast(error, true);
            } else {
                if let Some((wanted, name)) = self.pending_model.clone() {
                    if self.status.running && self.status.model.as_deref() == Some(wanted.as_str()) {
                        self.pending_model = None;
                        self.toast(format!("Now using {name}"), false);
                    }
                }
                self.repaint_soon();
            }
        }
    }

    fn rebuild_labels(&mut self) {
        let mut options = Vec::with_capacity(self.status.inputs.len() + 1);
        options.push(SYSTEM_DEFAULT.to_string());
        options.extend(self.status.inputs.iter().map(|device| device.name.clone()));
        let mic = self
            .status
            .inputs
            .iter()
            .find(|device| device.name.to_ascii_lowercase().contains("cable output"))
            .map(|device| device.name.clone())
            .unwrap_or_else(|| "CABLE Output (VB-Audio Virtual Cable)".to_string());
        self.mic_short = mic.split(" (").next().unwrap_or("CABLE Output").to_string();
        self.mic_full = mic;
        self.input_options = options;
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            created: Instant::now(),
        });
        self.repaint_soon();
    }

    fn repaint_soon(&mut self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn save(&mut self) {
        self.dirty = false;
        self.last_save = Instant::now();
        let _ = self.settings.save();
    }

    /// Re-reads the model directory and the dataset index.
    fn refresh_lab(&mut self) {
        self.models = noisejd_model::list();
        self.clips = recorder::clips();
    }

    fn start_bench(&mut self) {
        if self.bench_rx.is_some() {
            return;
        }
        self.refresh_lab();
        if self.clips.is_empty() {
            self.toast("Record a clip before benchmarking", true);
            return;
        }
        let ids: Vec<(String, Option<String>)> = self
            .models
            .iter()
            .map(|entry| {
                (
                    entry.name.clone(),
                    (!entry.is_builtin()).then(|| entry.id.clone()),
                )
            })
            .collect();
        let clips = self.clips.clone();
        let (sender, receiver) = mpsc::channel();
        self.bench_rows.clear();
        let spawned = std::thread::Builder::new()
            .name("noisejd-bench".into())
            .spawn(move || {
                match bench::dataset_audio(&clips) {
                    Ok(audio) => {
                        for (label, id) in ids {
                            let result = bench::run(id.as_deref(), &audio, 2);
                            if sender.send(BenchMsg::Row(label, result)).is_err() {
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(BenchMsg::Row("dataset".into(), Err(error)));
                    }
                }
                let _ = sender.send(BenchMsg::Done);
            });
        match spawned {
            Ok(_) => self.bench_rx = Some(receiver),
            Err(_) => self.toast("Could not start the benchmark", true),
        }
    }

    /// Drains benchmark progress; `true` when anything changed.
    fn poll_bench(&mut self) -> bool {
        let mut messages = Vec::new();
        let mut closed = false;
        if let Some(receiver) = &self.bench_rx {
            loop {
                match receiver.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }
        }
        if closed {
            self.bench_rx = None;
        }
        let mut changed = false;
        for message in messages {
            match message {
                BenchMsg::Row(label, Ok(result)) => {
                    self.bench_rows.push(BenchRow {
                        label,
                        result: Some(result),
                        error: None,
                    });
                    changed = true;
                }
                BenchMsg::Row(label, Err(error)) => {
                    self.bench_rows.push(BenchRow {
                        label,
                        result: None,
                        error: Some(error),
                    });
                    changed = true;
                }
                BenchMsg::Done => {
                    self.bench_rx = None;
                    changed = true;
                }
            }
        }
        if changed {
            if self.bench_rx.is_none() {
                self.toast("Benchmark complete", false);
            }
            self.repaint_soon();
        }
        changed
    }

    fn start_download(&mut self, index: usize) {
        let Some(entry) = self.catalog.get(index) else {
            return;
        };
        if self.dn_rx.is_some() {
            self.toast("One download at a time", false);
            return;
        }
        if noisejd_model::catalog_installed(entry) {
            self.toast(
                format!("{} is already added — pick it above", entry.name),
                false,
            );
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let progress = Arc::new(AtomicU64::new(0));
        let tick = Arc::clone(&progress);
        let name = entry.name;
        let spawned = std::thread::Builder::new()
            .name("noisejd-model-dl".into())
            .spawn(move || {
                let result = noisejd_model::download(entry, &mut |bytes| {
                    tick.store(bytes, Ordering::Relaxed);
                });
                let _ = sender.send(result.map_err(|error| error.to_string()));
            });
        match spawned {
            Ok(_) => {
                self.dn_index = Some(index);
                self.dn_progress = progress;
                self.dn_rx = Some(receiver);
                self.toast(format!("Downloading {name}…"), false);
            }
            Err(_) => self.toast("Could not start the download", true),
        }
    }

    fn poll_download(&mut self) {
        if self.dn_rx.is_none() {
            return;
        }
        let received = match self.dn_rx.as_ref().map(|receiver| receiver.try_recv()) {
            Some(Ok(result)) => Some(result),
            Some(Err(TryRecvError::Disconnected)) => Some(Err("download stopped".to_string())),
            _ => None,
        };
        let Some(result) = received else {
            self.repaint_soon();
            return;
        };
        let index = self.dn_index.take();
        self.dn_rx = None;
        match result {
            Ok(()) => {
                self.refresh_lab();
                let added = index
                    .and_then(|index| self.catalog.get(index))
                    .map(|entry| (entry.id, entry.name));
                match added {
                    Some((id, name)) if self.models.iter().any(|entry| entry.id == id) => {
                        self.settings.model = Some(id.to_string());
                        self.pending_model = Some((id.to_string(), name.to_string()));
                        self.apply_audio();
                        self.toast(format!("{name} added"), false);
                    }
                    Some((_, name)) => self.toast(format!("{name} added"), false),
                    None => self.toast("Model added", false),
                }
            }
            Err(error) => self.toast(error, true),
        }
        self.repaint_soon();
    }

    fn selected_model(&self) -> &str {
        self.settings
            .model
            .as_deref()
            .unwrap_or(noisejd_model::BUILTIN_ID)
    }

    /// Display name of the model the engine is actually running.
    fn active_model_name(&self) -> String {
        let id = self.active_model_id();
        self.models
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.name.clone())
            .unwrap_or_else(|| "UL-UNAS".to_string())
    }

    /// Attribution line shown in the footer.
    fn model_credit(&self, id: &str) -> &'static str {
        match id {
            noisejd_model::BUILTIN_ID | "ulunas-stream-full" => "Nanjing University",
            noisejd_model::MEDIUM_ID | noisejd_model::LARGE_ID => "Ceva",
            _ => "user model",
        }
    }

    fn clip_count(&self, category: RecordCategory) -> usize {
        self.clips
            .iter()
            .filter(|clip| clip.category == category)
            .count()
    }

    /// Measured speed word for a model, or a sensible default.
    fn model_speed(&self, id: &str) -> &'static str {
        self.bench_rows
            .iter()
            .find_map(|bench| {
                bench
                    .result
                    .as_ref()
                    .filter(|result| result.model == id)
                    .map(|result| speed_word(result.realtime_x))
            })
            .unwrap_or_else(|| {
                if id == noisejd_model::BUILTIN_ID || id == "ulunas-stream-full" {
                    "Fast"
                } else {
                    "—"
                }
            })
    }

    fn select_model(&mut self, index: usize) {
        let Some(entry) = self.models.get(index).cloned() else {
            return;
        };
        let id = (!entry.is_builtin()).then(|| entry.id.clone());
        if self.settings.model == id {
            self.toast(format!("{} is already in use", entry.name), false);
            return;
        }
        self.settings.model = id;
        self.pending_model = Some((
            self.settings
                .model
                .clone()
                .unwrap_or_else(|| noisejd_model::BUILTIN_ID.to_string()),
            entry.name.clone(),
        ));
        self.apply_audio();
    }

    /// Tier matching the stored choice, if any.
    fn selected_tier(&self) -> Option<usize> {
        let id = self.selected_model();
        TIERS.iter().position(|tier| tier_contains(tier, id))
    }

    /// Applies one of the three presets, downloading it first if needed.
    fn choose_tier(&mut self, index: usize) {
        let Some(tier) = TIERS.get(index) else {
            return;
        };
        let Some(id) = tier.model else {
            let already = self.status.running
                && self
                    .status
                    .model
                    .as_deref()
                    .is_some_and(|running| tier_contains(tier, running));
            if already {
                self.toast("Small is already in use", false);
                return;
            }
            self.settings.model = None;
            self.pending_model = Some((
                noisejd_model::BUILTIN_ID.to_string(),
                "UL-UNAS".to_string(),
            ));
            self.apply_audio();
            return;
        };
        let bundled = self
            .models
            .iter()
            .any(|entry| entry.id == id && entry.path.is_none());
        if !bundled {
            let Some(catalog_index) = self.catalog.iter().position(|entry| entry.id == id) else {
                return;
            };
            if !noisejd_model::catalog_installed(&self.catalog[catalog_index]) {
                self.start_download(catalog_index);
                return;
            }
        }
        self.refresh_lab();
        if self.settings.model.as_deref() == Some(id)
            && self.status.model.as_deref() == Some(id)
        {
            self.toast(format!("{} is already in use", tier.title), false);
            return;
        }
        self.settings.model = Some(id.to_string());
        let name = self
            .models
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.name.clone())
            .unwrap_or_else(|| id.to_string());
        self.pending_model = Some((id.to_string(), name));
        self.apply_audio();
    }

    fn open_models_folder(&mut self) {
        let dir = noisejd_model::models_dir();
        let wide: Vec<u16> = dir
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
        self.toast("Drop .onnx files there, then Refresh", false);
    }

    fn apply_audio(&mut self) {
        self.handle.start(StartConfig {
            input: self.settings.input_device.clone(),
            output: None,
            buffer_samples: self.settings.buffer_samples,
            model: self.settings.model.clone(),
        });
        self.dirty = true;    }

    fn selection(&self) -> String {
        self.settings
            .input_device
            .clone()
            .unwrap_or_else(|| SYSTEM_DEFAULT.to_string())
    }

    fn set_bypass(&mut self, bypass: bool) {
        self.settings.bypass = bypass;
        self.handle.set_bypass(bypass);
        if let Some(tray) = &self.tray {
            tray.set_bypass_checked(bypass);
        }
        self.dirty = true;
    }

    fn hide_to_tray(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.hidden = true;
        self.dropdown_open = false;
        let _ = self.settings.save();
        self.dirty = false;
    }

    fn reveal(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        self.hidden = false;
    }

    fn on_timer(&mut self) {
        if tray::take_quit() {
            self.quit = true;
            self.save();
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            return;
        }
        if tray::take_show() || (!self.hidden && false) {
            self.reveal();
        }
        if tray::take_bypass_toggled() {
            self.set_bypass(!self.settings.bypass);
            self.repaint_soon();
        }
        if tray::take_autostart_requested() {
            self.autostart_on = platform::autostart_enabled();
            self.settings.start_with_windows = self.autostart_on;
            if let Some(tray) = &self.tray {
                tray.set_autostart_checked(self.autostart_on);
            }
            self.dirty = true;
            self.repaint_soon();
        }
        self.poll();
        self.poll_bench();
        self.poll_download();
        if let Some(toast) = &self.toast {
            if toast.created.elapsed() > Duration::from_secs(4) {
                self.toast = None;
                self.repaint_soon();
            }
        }
        if self.dirty && self.last_save.elapsed() >= Duration::from_millis(500) {
            self.save();
        }

        let visible = !self.hidden;
        if self.status.recording.is_some() {
            if self.handle.recording_seconds() >= RECORD_AUTO_STOP {
                self.handle.stop_record();
            } else {
                self.repaint_soon();
            }
        }
        let live = self.handle.input_level() > 0.0005 || self.handle.output_level() > 0.0005;
        let interval = if self.toast.is_some()
            || (live && visible)
            || self.status.recording.is_some()
            || self.dn_rx.is_some()
        {
            100
        } else {
            250
        };
        if interval != self.timer_ms {
            self.timer_ms = interval;
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_ID, interval, None);
            }
        } else if live && visible && !self.lab {
            // Signal present: refresh just the meter tracks at 10 fps.
            self.animate_meters();
        }
    }

    /// Repaints only the two meter tracks into a small off-screen bitmap and
    /// blits it over the card. Plain GDI fills keep the 10 fps pass cheap; a
    /// full GDI+ repaint costs several milliseconds.
    fn animate_meters(&mut self) {
        let area = self.meter_rect;
        if area.Width < 1.0 || area.Height < 1.0 {
            return;
        }
        let s = self.scale;
        unsafe {
            let dc = GetDC(Some(self.hwnd));
            if dc.is_invalid() {
                return;
            }
            let w = area.Width.round() as i32;
            let h = area.Height.round() as i32;
            let memory = CreateCompatibleDC(Some(dc));
            let bitmap = CreateCompatibleBitmap(dc, w, h);
            let previous = SelectObject(memory, bitmap.into());
            let brush = HBRUSH(GetStockObject(DC_BRUSH).0);
            SetDCBrushColor(memory, colorref(SURFACE));
            let full = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            FillRect(memory, &full, brush);
            meter_tracks(memory, brush, w, 0.0, s, self.handle.input_level());
            meter_tracks(memory, brush, w, 22.0 * s, s, self.handle.output_level());
            let _ = BitBlt(
                dc,
                area.X as i32,
                area.Y as i32,
                w,
                h,
                Some(memory),
                0,
                0,
                SRCCOPY,
            );
            let _ = SelectObject(memory, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(Some(self.hwnd), dc);
        }
    }

    fn update_hover(&mut self, x: f32, y: f32) {
        let hovered = self.hit_at(x, y);
        self.cursor = POINT {
            x: x as i32,
            y: y as i32,
        };
        if hovered != self.hover {
            self.hover = hovered;
            self.repaint_soon();
        }
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<Hit> {
        self.hits
            .iter()
            .rev()
            .find(|(_, rect)| {
                x >= rect.X && x <= rect.X + rect.Width && y >= rect.Y && y <= rect.Y + rect.Height
            })
            .map(|(hit, _)| *hit)
    }

    fn on_click(&mut self, x: f32, y: f32) {
        let hit = self.hit_at(x, y);
        if self.catalog_dropdown {
            match hit {
                Some(Hit::CatalogItem(index)) => {
                    self.catalog_dropdown = false;
                    self.start_download(index);
                }
                Some(Hit::CatalogOpen) => self.catalog_dropdown = false,
                _ => {
                    if !inside(self.catalog_dropdown_rect, x, y)
                        && !inside(self.catalog_anchor, x, y)
                    {
                        self.catalog_dropdown = false;
                    }
                }
            }
            self.repaint_soon();
            return;
        }
        if self.model_dropdown {
            match hit {
                Some(Hit::ModelItem(index)) => {
                    self.model_dropdown = false;
                    self.select_model(index);
                }
                Some(Hit::ModelSelect) => self.model_dropdown = false,
                _ => {
                    if !inside(self.model_dropdown_rect, x, y)
                        && !inside(self.model_select_rect, x, y)
                    {
                        self.model_dropdown = false;
                    }
                }
            }
            self.repaint_soon();
            return;
        }
        if self.dropdown_open {
            match hit {
                Some(Hit::SelectItem(index)) => {
                    let label = self
                        .input_options
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| SYSTEM_DEFAULT.to_string());
                    self.settings.input_device = if label == SYSTEM_DEFAULT {
                        None
                    } else {
                        Some(label)
                    };
                    self.dropdown_open = false;
                    self.apply_audio();
                }
                Some(Hit::Select) => self.dropdown_open = false,
                _ => {
                    if !inside(self.dropdown_rect, x, y) && !inside(self.select_rect, x, y) {
                        self.dropdown_open = false;
                    }
                }
            }
            self.repaint_soon();
            return;
        }
        match hit {
            Some(Hit::Bypass) => self.set_bypass(!self.settings.bypass),
            Some(Hit::Cleanup(index)) => {
                if let Some((cleanup, _)) = CLEANUP_CHOICES.get(index) {
                    if self.settings.cleanup != *cleanup {
                        self.settings.cleanup = *cleanup;
                        self.handle.set_cleanup(*cleanup);
                        self.dirty = true;
                    }
                }
            }
            Some(Hit::Buffer(index)) => {
                if let Some((samples, _)) = BUFFER_CHOICES.get(index) {
                    if self.settings.buffer_samples != *samples {
                        self.settings.buffer_samples = *samples;
                        self.apply_audio();
                    }
                }
            }
            Some(Hit::Select) => self.dropdown_open = true,
            Some(Hit::Rescan) => {
                self.handle.refresh_devices();
                self.apply_audio();
                self.toast("Rescanning audio devices", false);
            }
            Some(Hit::Tone) => self.handle.test_tone(),
            Some(Hit::Copy) => {
                copy_text(&self.mic_full);
                self.toast("Virtual microphone name copied", false);
            }
            Some(Hit::Autostart) => {
                let enabled = !self.autostart_on;
                match platform::set_autostart(enabled) {
                    Ok(()) => {
                        self.autostart_on = enabled;
                        self.settings.start_with_windows = enabled;
                        if let Some(tray) = &self.tray {
                            tray.set_autostart_checked(enabled);
                        }
                        self.dirty = true;
                    }
                    Err(error) => self.toast(format!("Start with Windows: {error}"), true),
                }
            }
            Some(Hit::Lab) => {
                self.lab = !self.lab;
                self.dropdown_open = false;
                self.close_dropdowns();
                if self.lab {
                    self.refresh_lab();
                }
            }
            Some(Hit::Tier(index)) => self.choose_tier(index),
            Some(Hit::ModelSelect) => {
                self.model_dropdown = !self.model_dropdown;
                self.catalog_dropdown = false;
                if self.model_dropdown {
                    self.model_filter.clear();
                    self.model_highlight = 0;
                    unsafe {
                        let _ = SetFocus(Some(self.hwnd));
                    }
                }
            }
            Some(Hit::AddModel) => self.open_models_folder(),
            Some(Hit::CatalogOpen) => {
                self.catalog_dropdown = !self.catalog_dropdown;
                self.model_dropdown = false;
                if self.catalog_dropdown {
                    self.catalog_filter.clear();
                    self.catalog_highlight = 0;
                    unsafe {
                        let _ = SetFocus(Some(self.hwnd));
                    }
                }
            }
            Some(Hit::Rec(index)) => {
                let category = match index {
                    0 => RecordCategory::Static,
                    1 => RecordCategory::Unwanted,
                    _ => RecordCategory::Keep,
                };
                if self.status.recording == Some(category) {
                    self.handle.stop_record();
                } else {
                    self.handle.record(category);
                }
            }
            Some(Hit::RemoveClip(index)) => {
                if let Some(clip) = self.clips.get(index).cloned() {
                    match recorder::remove(&clip.file) {
                        Ok(()) => {
                            self.refresh_lab();
                            self.toast("Clip removed", false);
                        }
                        Err(error) => self.toast(error, true),
                    }
                }
            }
            Some(Hit::BenchAll) => self.start_bench(),
            Some(Hit::ModelsRefresh) => {
                self.refresh_lab();
                self.toast("Model list refreshed", false);
            }
            Some(Hit::Min) | Some(Hit::Close) => self.hide_to_tray(),
            Some(Hit::SelectItem(_))
            | Some(Hit::ModelItem(_))
            | Some(Hit::CatalogItem(_))
            | None => {}
        }
        self.repaint_soon();
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        unsafe {
            if let Some(fonts) = self.fonts.take() {
                for font in fonts.regular.iter().chain(fonts.semibold.iter()) {
                    GdipDeleteFont(*font);
                }
                GdipDeleteStringFormat(fonts.format_near);
                GdipDeleteStringFormat(fonts.format_center);
            }
            if !self.logo.is_null() {
                GdipDisposeImage(self.logo as *mut GpImage);
            }
            if self.token != 0 {
                GdiplusShutdown(self.token);
            }
        }
        let _ = self.settings.save();
    }
}

fn inside(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.X && x <= rect.X + rect.Width && y >= rect.Y && y <= rect.Y + rect.Height
}

/// Moves a list highlight by one row, clamped to `count` entries.
fn step(index: usize, up: bool, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    if up {
        index.saturating_sub(1)
    } else {
        (index + 1).min(count - 1)
    }
}

fn copy_text(text: &str) {
    unsafe {
        use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard};
        use windows::Win32::System::Memory::{
            GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
        };
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
        if let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let pointer = GlobalLock(handle) as *mut u16;
            if !pointer.is_null() {
                ptr::copy_nonoverlapping(wide.as_ptr(), pointer, wide.len());
                let _ = GlobalUnlock(handle);
                let handle = windows::Win32::Foundation::HANDLE(handle.0);
                let _ = windows::Win32::System::DataExchange::SetClipboardData(13, Some(handle));
            }
        }
        let _ = CloseClipboard();
    }
}

struct Canvas {
    graphics: *mut GpGraphics,
    scale: f32,
    format_near: *mut GpStringFormat,
    format_center: *mut GpStringFormat,
}

impl Canvas {
    fn new(graphics: *mut GpGraphics, scale: f32, fonts: &Fonts) -> Self {
        unsafe {
            GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
            GdipSetTextRenderingHint(graphics, TextRenderingHintClearTypeGridFit);
        }
        Self {
            graphics,
            scale,
            format_near: fonts.format_near,
            format_center: fonts.format_center,
        }
    }

    fn fill(&self, rect: RectF, color: u32, radius: f32) {
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(color, &mut brush).ok().is_none() {
                return;
            }
            if radius <= 0.0 {
                GdipFillRectangle(
                    self.graphics,
                    brush as *mut _,
                    rect.X,
                    rect.Y,
                    rect.Width,
                    rect.Height,
                );
            } else {
                let path = round_path(rect, radius);
                GdipFillPath(self.graphics, brush as *mut _, path);
                GdipDeletePath(path);
            }
            GdipDeleteBrush(brush as *mut _);
        }
    }

    fn stroke(&self, rect: RectF, color: u32, radius: f32, width: f32) {
        unsafe {
            let mut pen: *mut GpPen = ptr::null_mut();
            if GdipCreatePen1(color, width, UnitPixel, &mut pen)
                .ok()
                .is_none()
            {
                return;
            }
            let path = round_path(rect, radius);
            GdipDrawPath(self.graphics, pen, path);
            GdipDeletePath(path);
            GdipDeletePen(pen);
        }
    }

    fn line(&self, x1: f32, y1: f32, x2: f32, y2: f32, color: u32, width: f32) {
        unsafe {
            let mut pen: *mut GpPen = ptr::null_mut();
            if GdipCreatePen1(color, width, UnitPixel, &mut pen)
                .ok()
                .is_some()
            {
                GdipDrawLine(self.graphics, pen, x1, y1, x2, y2);
                GdipDeletePen(pen);
            }
        }
    }

    fn circle(&self, cx: f32, cy: f32, radius: f32, color: u32) {
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(color, &mut brush).ok().is_some() {
                GdipFillEllipse(
                    self.graphics,
                    brush as *mut _,
                    cx - radius,
                    cy - radius,
                    radius * 2.0,
                    radius * 2.0,
                );
                GdipDeleteBrush(brush as *mut _);
            }
        }
    }

    fn triangle(&self, cx: f32, cy: f32, color: u32) {
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(color, &mut brush).ok().is_none() {
                return;
            }
            let points = [
                PointF {
                    X: cx - 4.0,
                    Y: cy - 2.0,
                },
                PointF {
                    X: cx + 4.0,
                    Y: cy - 2.0,
                },
                PointF { X: cx, Y: cy + 3.0 },
            ];
            GdipFillPolygon(
                self.graphics,
                brush as *mut _,
                points.as_ptr(),
                3,
                FillModeAlternate,
            );
            GdipDeleteBrush(brush as *mut _);
        }
    }

    fn text(
        &self,
        text: &str,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        font: *mut GpFont,
        color: u32,
        align: StringAlignment,
    ) {
        unsafe {
            let format = if align == StringAlignmentCenter {
                self.format_center
            } else {
                self.format_near
            };
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            GdipCreateSolidFill(color, &mut brush);
            let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let layout = RectF {
                X: x,
                Y: y,
                Width: width,
                Height: height,
            };
            GdipDrawString(
                self.graphics,
                PCWSTR(wide.as_ptr()),
                -1,
                font,
                &layout,
                format,
                brush as *mut _,
            );
            GdipDeleteBrush(brush as *mut _);
        }
    }

    fn measure(&self, text: &str, font: *mut GpFont) -> f32 {
        unsafe {
            let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let layout = RectF {
                X: 0.0,
                Y: 0.0,
                Width: 10000.0 * self.scale,
                Height: 1000.0,
            };
            let mut bounds = RectF::default();
            GdipMeasureString(
                self.graphics,
                PCWSTR(wide.as_ptr()),
                -1,
                font,
                &layout,
                self.format_near,
                &mut bounds,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            bounds.Width
        }
    }
}

unsafe fn round_path(rect: RectF, radius: f32) -> *mut GpPath {
    unsafe {
        let mut path: *mut GpPath = ptr::null_mut();
        GdipCreatePath(FillModeAlternate, &mut path);
        let r = radius.max(0.0);
        let d = r * 2.0;
        GdipAddPathArc(path, rect.X, rect.Y, d, d, 180.0, 90.0);
        GdipAddPathArc(path, rect.X + rect.Width - d, rect.Y, d, d, 270.0, 90.0);
        GdipAddPathArc(
            path,
            rect.X + rect.Width - d,
            rect.Y + rect.Height - d,
            d,
            d,
            0.0,
            90.0,
        );
        GdipAddPathArc(path, rect.X, rect.Y + rect.Height - d, d, d, 90.0, 90.0);
        GdipClosePathFigure(path);
        path
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> RectF {
    RectF {
        X: x,
        Y: y,
        Width: w,
        Height: h,
    }
}

const PAD: f32 = 20.0;

struct Layout {
    hits: Vec<(Hit, RectF)>,
    dropdown_rect: RectF,
    select_rect: RectF,
    model_dropdown_rect: RectF,
    catalog_dropdown_rect: RectF,
}

impl Layout {
    fn new() -> Self {
        Self {
            hits: Vec::new(),
            dropdown_rect: RectF::default(),
            select_rect: RectF::default(),
            model_dropdown_rect: RectF::default(),
            catalog_dropdown_rect: RectF::default(),
        }
    }

    fn hit(&mut self, hit: Hit, rec: RectF) {
        self.hits.push((hit, rec));
    }
}

impl Native {
    fn paint(&mut self, hdc: HDC, width: f32, height: f32) {
        let Some(fonts) = self.fonts else {
            return;
        };
        let s = self.scale;
        let mut layout = Layout::new();
        let mut graphics: *mut GpGraphics = ptr::null_mut();
        unsafe {
            if GdipCreateFromHDC(hdc, &mut graphics).ok().is_none() {
                return;
            }
            GdipGraphicsClear(graphics, BG);
        }
        let canvas = Canvas::new(graphics, s, &fonts);

        self.paint_titlebar(&canvas, &fonts, width, &mut layout);
        if self.lab {
            self.meter_rect = RectF::default();
            self.paint_lab(&canvas, &fonts, width, s, &mut layout, height);
        } else {
            self.paint_card(&canvas, &fonts, width, s, &mut layout);
            let tier_top = (TITLEBAR_H + 14.0) * s + 232.0 * s + 12.0 * s;
            let tier_end = self.paint_tier_section(&canvas, &fonts, width, s, &mut layout, tier_top);
            let audio_end = self.paint_audio(&canvas, &fonts, width, s, &mut layout, tier_end + 12.0 * s);
            self.paint_options(&canvas, &fonts, width, s, &mut layout, audio_end + 16.0 * s);
        }
        if self.model_dropdown {
            self.paint_model_dropdown(&canvas, &fonts, s, &mut layout);
        }
        if self.catalog_dropdown {
            self.paint_catalog_dropdown(&canvas, &fonts, s, &mut layout);
        }
        self.paint_footer(&canvas, &fonts, width, s, height);
        if self.dropdown_open && !self.lab {
            self.paint_dropdown(&canvas, &fonts, s, &mut layout);
        }
        self.paint_toast(&canvas, &fonts, width, height, s);

        self.hits = layout.hits;
        self.dropdown_rect = layout.dropdown_rect;
        self.select_rect = layout.select_rect;
        self.model_dropdown_rect = layout.model_dropdown_rect;
        self.catalog_dropdown_rect = layout.catalog_dropdown_rect;
        unsafe {
            GdipDeleteGraphics(graphics);
        }
    }

    fn paint_titlebar(&self, canvas: &Canvas, fonts: &Fonts, width: f32, layout: &mut Layout) {
        let s = self.scale;
        let h = TITLEBAR_H * s;
        canvas.fill(rect(0.0, 0.0, width, h), BG, 0.0);

        if !self.logo.is_null() {
            paint_logo(
                canvas.graphics,
                10.0 * s,
                11.0 * s,
                self.logo_px as f32,
                self.logo,
            );
        }
        canvas.text(
            APP_NAME,
            41.0 * s,
            0.0,
            200.0 * s,
            h,
            fonts.semibold[0],
            INK,
            StringAlignmentNear,
        );

        let mut x = width - 10.0 * s - 38.0 * s;
        for (hit, label, danger) in [(Hit::Close, true, true), (Hit::Min, false, false)] {
            let rect = rect(x, (h - 26.0 * s) / 2.0, 38.0 * s, 26.0 * s);
            let hovered = self.hover == Some(hit);
            if hovered {
                let fill = if danger { 0xFFD83A3A } else { 0x28FFFFFF };
                canvas.fill(rect, fill, 4.0 * s);
            }
            let color = if hovered {
                if danger { 0xFF180505 } else { INK }
            } else {
                MUTED
            };
            let cx = rect.X + rect.Width / 2.0;
            let cy = rect.Y + rect.Height / 2.0;
            if label {
                let a = 3.5 * s;
                canvas.line(cx - a, cy - a, cx + a, cy + a, color, 1.3 * s);
                canvas.line(cx - a, cy + a, cx + a, cy - a, color, 1.3 * s);
            } else {
                canvas.line(cx - 5.0 * s, cy, cx + 5.0 * s, cy, color, 1.3 * s);
            }
            layout.hit(hit, rect);
            x -= 38.0 * s;
        }

        let lab = rect(TITLE_ACTIONS_X * s, (h - 26.0 * s) / 2.0, 40.0 * s, 26.0 * s);
        let lab_hot = self.hover == Some(Hit::Lab);
        if self.lab {
            canvas.fill(lab, SURFACE_HI, 5.0 * s);
        } else if lab_hot {
            canvas.fill(lab, 0x14FFFFFF, 5.0 * s);
        }
        canvas.text(
            "Lab",
            lab.X,
            lab.Y,
            lab.Width,
            lab.Height,
            fonts.reg(5),
            if self.lab || lab_hot { INK } else { MUTED },
            StringAlignmentCenter,
        );
        layout.hit(Hit::Lab, lab);
    }

    fn paint_card(
        &mut self,
        canvas: &Canvas,
        fonts: &Fonts,
        width: f32,
        s: f32,
        layout: &mut Layout,
    ) {
        let x = PAD * s;
        let y = TITLEBAR_H * s + 14.0 * s;
        let w = width - 2.0 * PAD * s;
        let h = 232.0 * s;
        let card = rect(x, y, w, h);
        canvas.fill(card, SURFACE, 10.0 * s);
        canvas.stroke(card, BORDER, 10.0 * s, 1.0 * s);

        let inner = 16.0 * s;
        let left = x + inner;
        let right = x + w - inner;
        let content_w = right - left;

        canvas.text(
            "NOISE SUPPRESSION",
            left,
            y + 12.0 * s,
            content_w - 50.0 * s,
            20.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        let switch_rect = rect(right - 34.0 * s, y + 13.0 * s, 34.0 * s, 19.0 * s);
        self.paint_switch(canvas, switch_rect, !self.settings.bypass, true);
        layout.hit(Hit::Bypass, switch_rect);

        let running = self.status.running;
        let (dot, title) = if !running {
            (MUTED, "Audio off")
        } else if self.settings.bypass {
            (AMBER, "Bypassed")
        } else {
            (GREEN, "Suppressing noise")
        };
        canvas.circle(left + 4.0 * s, y + 55.0 * s, 4.0 * s, dot);
        canvas.text(
            title,
            left + 16.0 * s,
            y + 38.0 * s,
            content_w - 16.0 * s,
            34.0 * s,
            fonts.semibold[1],
            INK,
            StringAlignmentNear,
        );

        let detail = if !running {
            "Choose your microphone below.".to_string()
        } else if self.settings.bypass {
            "The microphone passes through untouched.".to_string()
        } else {
            let entry = self
                .models
                .iter()
                .find(|entry| entry.id == self.active_model_id());
            let name = entry.map(|entry| entry.name.as_str()).unwrap_or("UL-UNAS");
            let rate_khz = entry.map(|entry| entry.frame.rate / 1000).unwrap_or(16);
            format!(
                "{name} · {rate_khz} kHz · {:.0} ms → {}",
                self.settings.buffer_ms(),
                self.mic_short
            )
        };
        canvas.text(
            &detail,
            left,
            y + 78.0 * s,
            content_w,
            18.0 * s,
            fonts.reg(4),
            MUTED,
            StringAlignmentNear,
        );
        if let Some(error) = &self.status.error {
            canvas.text(
                error,
                left,
                y + 96.0 * s,
                content_w,
                18.0 * s,
                fonts.reg(4),
                RED,
                StringAlignmentNear,
            );
        }

        canvas.text(
            "Cleanup",
            left,
            y + 126.0 * s,
            80.0 * s,
            26.0 * s,
            fonts.reg(4),
            MUTED,
            StringAlignmentNear,
        );
        let labels: Vec<&str> = CLEANUP_CHOICES.iter().map(|(_, label)| *label).collect();
        let current = CLEANUP_CHOICES
            .iter()
            .position(|(level, _)| *level == self.settings.cleanup)
            .unwrap_or(1);
        let hovered = match self.hover {
            Some(Hit::Cleanup(index)) => Some(index),
            _ => None,
        };
        let seg = self.paint_segmented(
            canvas,
            fonts,
            right,
            y + 126.0 * s,
            s,
            &labels,
            current,
            hovered,
        );
        for (index, item) in seg.iter().enumerate() {
            layout.hit(Hit::Cleanup(index), *item);
        }

        let meter_y = y + 170.0 * s;
        self.meter_rect = rect(left + 32.0 * s, meter_y, content_w - 32.0 * s, 34.0 * s);
        self.paint_meter(
            canvas,
            fonts,
            left,
            meter_y,
            content_w,
            s,
            "Mic",
            self.handle.input_level(),
        );
        self.paint_meter(
            canvas,
            fonts,
            left,
            meter_y + 22.0 * s,
            content_w,
            s,
            "Out",
            self.handle.output_level(),
        );
    }

    /// Main-page tier chooser with the running model's name beside it.
    fn paint_tier_section(
        &mut self,
        canvas: &Canvas,
        fonts: &Fonts,
        width: f32,
        s: f32,
        layout: &mut Layout,
        y: f32,
    ) -> f32 {
        let x = PAD * s;
        let w = width - 2.0 * PAD * s;
        canvas.text(
            "MODEL",
            x,
            y,
            w * 0.4,
            12.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        let name = self.active_model_name();
        canvas.text(
            &name,
            x + w * 0.4,
            y,
            w * 0.6,
            12.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentCenter,
        );
        let chip_y = y + 20.0 * s;
        let gap = 6.0 * s;
        let chip_w = (w - 2.0 * gap) / 3.0;
        let selected = self.selected_tier();
        for (index, tier) in TIERS.iter().enumerate() {
            let rec = rect(x + index as f32 * (chip_w + gap), chip_y, chip_w, 30.0 * s);
            let chosen = selected == Some(index);
            canvas.fill(rec, if chosen { SURFACE_HI } else { FIELD }, 8.0 * s);
            canvas.text(
                tier.title,
                rec.X,
                rec.Y,
                rec.Width,
                rec.Height,
                fonts.reg(if chosen { 6 } else { 5 }),
                if chosen { INK } else { MUTED },
                StringAlignmentCenter,
            );
            layout.hit(Hit::Tier(index), rec);
        }
        chip_y + 30.0 * s
    }

    fn paint_audio(
        &mut self,
        canvas: &Canvas,
        fonts: &Fonts,
        width: f32,
        s: f32,
        layout: &mut Layout,
        start_y: f32,
    ) -> f32 {
        let x = PAD * s;
        let w = width - 2.0 * PAD * s;
        let mut y = start_y;

        canvas.text(
            "AUDIO",
            x,
            y,
            w,
            12.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        y += 18.0 * s;

        let label_w = 64.0 * s;
        let field_x = x + label_w;
        let field_w = w - label_w;

        canvas.text(
            "Input",
            x,
            y,
            label_w,
            32.0 * s,
            fonts.reg(4),
            MUTED,
            StringAlignmentNear,
        );
        let select = rect(field_x, y, field_w, 32.0 * s);
        canvas.fill(select, SURFACE_HI, 8.0 * s);
        let label = self.selection();
        canvas.text(
            &label,
            select.X + 10.0 * s,
            select.Y,
            select.Width - 34.0 * s,
            select.Height,
            fonts.reg(6),
            INK,
            StringAlignmentNear,
        );
        canvas.triangle(
            select.X + select.Width - 14.0 * s,
            select.Y + select.Height / 2.0,
            if self.hover == Some(Hit::Select) {
                INK
            } else {
                MUTED
            },
        );
        layout.select_rect = select;
        layout.hit(Hit::Select, select);
        y += 32.0 * s + 8.0 * s;

        canvas.text(
            "Virtual mic",
            x,
            y,
            label_w,
            26.0 * s,
            fonts.reg(4),
            MUTED,
            StringAlignmentNear,
        );
        canvas.text(
            &self.mic_full,
            field_x,
            y,
            field_w - 60.0 * s,
            26.0 * s,
            fonts.reg(5),
            INK,
            StringAlignmentNear,
        );
        let copy = rect(x + w - 46.0 * s, y, 46.0 * s, 26.0 * s);
        let copy_hot = self.hover == Some(Hit::Copy);
        if copy_hot {
            canvas.fill(copy, SURFACE_HI, 6.0 * s);
        }
        canvas.text(
            "Copy",
            copy.X,
            copy.Y,
            copy.Width,
            copy.Height,
            fonts.reg(6),
            if copy_hot { INK } else { MUTED },
            StringAlignmentCenter,
        );
        layout.hit(Hit::Copy, copy);
        y += 26.0 * s;

        canvas.text(
            "Select this as the microphone in Discord, OBS or Windows.",
            field_x,
            y,
            field_w,
            18.0 * s,
            fonts.reg(3),
            MUTED,
            StringAlignmentNear,
        );
        y += 26.0 * s;

        canvas.text(
            "Buffer",
            x,
            y,
            label_w,
            26.0 * s,
            fonts.reg(4),
            MUTED,
            StringAlignmentNear,
        );
        let labels: Vec<&str> = BUFFER_CHOICES.iter().map(|(_, label)| *label).collect();
        let current = BUFFER_CHOICES
            .iter()
            .position(|(samples, _)| *samples == self.settings.buffer_samples)
            .unwrap_or(1);
        let hovered = match self.hover {
            Some(Hit::Buffer(index)) => Some(index),
            _ => None,
        };
        let seg = self.paint_segmented(
            canvas,
            fonts,
            x + w - 64.0 * s,
            y,
            s,
            &labels,
            current,
            hovered,
        );
        for (index, item) in seg.iter().enumerate() {
            layout.hit(Hit::Buffer(index), *item);
        }
        canvas.text(
            "48 kHz",
            x + w - 60.0 * s,
            y,
            60.0 * s,
            26.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentCenter,
        );
        y += 26.0 * s + 10.0 * s;

        let rescan = rect(
            x,
            y,
            self.button_width(canvas, fonts, "Rescan devices", 6) + 12.0 * s,
            30.0 * s,
        );
        let rescan_hot = self.hover == Some(Hit::Rescan);
        if rescan_hot {
            canvas.fill(rescan, SURFACE_HI, 6.0 * s);
        }
        canvas.text(
            "Rescan devices",
            rescan.X + 6.0 * s,
            rescan.Y,
            rescan.Width - 12.0 * s,
            rescan.Height,
            fonts.reg(6),
            if rescan_hot { INK } else { MUTED },
            StringAlignmentCenter,
        );
        layout.hit(Hit::Rescan, rescan);

        let tone_w = self.button_width(canvas, fonts, "Test tone", 6) + 22.0 * s;
        let tone = rect(x + w - tone_w, y, tone_w, 30.0 * s);
        canvas.fill(
            tone,
            if self.hover == Some(Hit::Tone) {
                SURFACE_HI
            } else {
                0x00000000
            },
            6.0 * s,
        );
        canvas.stroke(tone, BORDER, 6.0 * s, 1.0 * s);
        canvas.text(
            "Test tone",
            tone.X,
            tone.Y,
            tone.Width,
            tone.Height,
            fonts.reg(6),
            INK,
            StringAlignmentCenter,
        );
        layout.hit(Hit::Tone, tone);
        y + 30.0 * s
    }

    fn paint_options(
        &mut self,
        canvas: &Canvas,
        fonts: &Fonts,
        width: f32,
        s: f32,
        layout: &mut Layout,
        y: f32,
    ) {
        let x = PAD * s;
        let w = width - 2.0 * PAD * s;

        canvas.text(
            "OPTIONS",
            x,
            y,
            w,
            12.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        let row_y = y + 24.0 * s;
        canvas.text(
            "Start with Windows",
            x,
            row_y,
            w - 60.0 * s,
            26.0 * s,
            fonts.reg(6),
            INK,
            StringAlignmentNear,
        );
        let switch_rect = rect(x + w - 34.0 * s, row_y + 3.5 * s, 34.0 * s, 19.0 * s);
        self.paint_switch(canvas, switch_rect, self.autostart_on, false);
        layout.hit(Hit::Autostart, switch_rect);
    }

    fn action_width(&self, canvas: &Canvas, fonts: &Fonts, label: &str, s: f32) -> f32 {
        self.button_width(canvas, fonts, label, 6) + 22.0 * s
    }

    /// Small text action chip shared by the lab sections (flat fill).
    fn paint_action(
        &self,
        canvas: &Canvas,
        fonts: &Fonts,
        label: &str,
        x: f32,
        y: f32,
        s: f32,
        hit: Hit,
    ) -> RectF {
        let chip = rect(x, y, self.action_width(canvas, fonts, label, s), 24.0 * s);
        let hot = self.hover == Some(hit);
        canvas.fill(chip, if hot { SURFACE_HI } else { FIELD }, 6.0 * s);
        canvas.text(
            label,
            chip.X,
            chip.Y,
            chip.Width,
            chip.Height,
            fonts.reg(5),
            if hot { INK } else { MUTED },
            StringAlignmentCenter,
        );
        chip
    }

    /// Installed models matching the dropdown filter, as indices into
    /// [`Self::models`].
    fn filtered_models(&self) -> Vec<usize> {
        let needle = self.model_filter.trim().to_lowercase();
        self.models
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                needle.is_empty()
                    || entry.name.to_lowercase().contains(&needle)
                    || entry.id.to_lowercase().contains(&needle)
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Catalog entries matching the dropdown filter, as indices into
    /// [`Self::catalog`].
    fn filtered_catalog(&self) -> Vec<usize> {
        let needle = self.catalog_filter.trim().to_lowercase();
        self.catalog
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                needle.is_empty()
                    || entry.name.to_lowercase().contains(&needle)
                    || entry.id.to_lowercase().contains(&needle)
                    || entry.note.to_lowercase().contains(&needle)
                    || entry
                        .good_for
                        .iter()
                        .any(|tag| tag.to_lowercase().contains(&needle))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Id of the model the engine reports as running; falls back to the
    /// stored choice when audio is stopped.
    fn active_model_id(&self) -> String {
        if self.status.running {
            if let Some(id) = &self.status.model {
                return id.clone();
            }
        }
        self.selected_model().to_string()
    }

    fn close_dropdowns(&mut self) {
        self.model_dropdown = false;
        self.catalog_dropdown = false;
    }

    /// Printable characters go to the open dropdown's search field.
    fn on_search_char(&mut self, ch: char) -> bool {
        if self.model_dropdown {
            self.model_filter.push(ch);
            self.model_highlight = 0;
            self.repaint_soon();
            true
        } else if self.catalog_dropdown {
            self.catalog_filter.push(ch);
            self.catalog_highlight = 0;
            self.repaint_soon();
            true
        } else {
            false
        }
    }

    /// Search-field editing and list navigation while a dropdown is open.
    fn on_search_key(&mut self, vk: u32) -> bool {
        const BACK: u32 = 0x08;
        const RETURN: u32 = 0x0D;
        const ESCAPE: u32 = 0x1B;
        const UP: u32 = 0x26;
        const DOWN: u32 = 0x28;
        if !self.model_dropdown && !self.catalog_dropdown {
            return false;
        }
        match vk {
            ESCAPE => self.close_dropdowns(),
            BACK => {
                if self.model_dropdown {
                    self.model_filter.pop();
                    self.model_highlight = 0;
                } else {
                    self.catalog_filter.pop();
                    self.catalog_highlight = 0;
                }
            }
            UP | DOWN => {
                let up = vk == UP;
                if self.model_dropdown {
                    let count = self.filtered_models().len();
                    self.model_highlight = step(self.model_highlight, up, count);
                } else {
                    let count = self.filtered_catalog().len();
                    self.catalog_highlight = step(self.catalog_highlight, up, count);
                }
            }
            RETURN => {
                if self.model_dropdown {
                    let filtered = self.filtered_models();
                    if let Some(index) = filtered.get(self.model_highlight).copied() {
                        self.model_dropdown = false;
                        self.select_model(index);
                    }
                } else {
                    let filtered = self.filtered_catalog();
                    if let Some(index) = filtered.get(self.catalog_highlight).copied() {
                        self.catalog_dropdown = false;
                        self.start_download(index);
                    }
                }
            }
            _ => return false,
        }
        self.repaint_soon();
        true
    }

    /// Five-dot quality rating.
    fn paint_rating(&self, canvas: &Canvas, x: f32, y: f32, s: f32, quality: u8) {
        for index in 0..5 {
            let color = if (index as u8) < quality { INK } else { BORDER };
            canvas.circle(x + index as f32 * 7.0 * s, y, 2.2 * s, color);
        }
    }

    /// Lab page: model cards, one-click capture and the per-model ranking.
    fn paint_lab(
        &mut self,
        canvas: &Canvas,
        fonts: &Fonts,
        width: f32,
        s: f32,
        layout: &mut Layout,
        height: f32,
    ) {
        let outer_x = PAD * s;
        let outer_w = width - 2.0 * PAD * s;
        let x = outer_x + 14.0 * s;
        let w = outer_w - 28.0 * s;
        let inner = 14.0 * s;

        let models_h = inner * 2.0
            + 22.0 * s
            + 34.0 * s
            + 6.0 * s
            + 16.0 * s
            + 6.0 * s
            + 34.0 * s
            + 6.0 * s
            + 16.0 * s
            + 8.0 * s
            + 18.0 * s
            + 26.0 * s;

        let clip_rows = self.clips.len().min(2);
        let clips_h = if clip_rows > 0 {
            18.0 * s + clip_rows as f32 * 26.0 * s + 4.0 * s
        } else {
            0.0
        };
        let record_h = inner * 2.0 + 22.0 * s + 58.0 * s + 24.0 * s + clips_h;

        let bench_shown = self.bench_rows.len().min(5);
        let bench_h = inner * 2.0 + 20.0 * s + bench_shown.max(1) as f32 * 20.0 * s;

        let top = (TITLEBAR_H + 12.0) * s;
        let bottom = height - 70.0 * s;
        let slack = (bottom - top - (models_h + record_h + bench_h)).max(0.0);
        let gap = (slack / 2.0).clamp(10.0 * s, 46.0 * s);

        // Models card
        let card = rect(outer_x, top, outer_w, models_h);
        canvas.fill(card, SURFACE, 10.0 * s);
        canvas.stroke(card, BORDER, 10.0 * s, 1.0 * s);
        let mut cy = top + inner;
        canvas.text(
            "MODELS",
            x,
            cy,
            w - 90.0 * s,
            16.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        let refresh_x = x + w - self.action_width(canvas, fonts, "Refresh", s);
        let refresh = self.paint_action(canvas, fonts, "Refresh", refresh_x, cy - 4.0 * s, s, Hit::ModelsRefresh);
        layout.hit(Hit::ModelsRefresh, refresh);
        let add_x = refresh_x - self.action_width(canvas, fonts, "Add model…", s) - 6.0 * s;
        let add = self.paint_action(canvas, fonts, "Add model…", add_x, cy - 4.0 * s, s, Hit::AddModel);
        layout.hit(Hit::AddModel, add);
        cy += 22.0 * s;

        // Three presets: pick by size, not by model name.
        let selected_tier = self.selected_tier();
        let tier_gap = 6.0 * s;
        let tier_w = (w - 2.0 * tier_gap) / 3.0;
        for (index, tier) in TIERS.iter().enumerate() {
            let rec = rect(
                x + index as f32 * (tier_w + tier_gap),
                cy,
                tier_w,
                34.0 * s,
            );
            let selected = selected_tier == Some(index);
            canvas.fill(rec, if selected { SURFACE_HI } else { FIELD }, 8.0 * s);
            canvas.text(
                tier.title,
                rec.X,
                rec.Y + 3.0 * s,
                rec.Width,
                17.0 * s,
                fonts.reg(if selected { 6 } else { 5 }),
                if selected { INK } else { MUTED },
                StringAlignmentCenter,
            );
            let sub = match tier.model {
                None => "built-in".to_string(),
                Some(id) => self
                    .catalog
                    .iter()
                    .find(|entry| entry.id == id)
                    .map(|entry| size_word(entry.size))
                    .unwrap_or_else(|| "bundled".to_string()),
            };
            canvas.text(
                &sub,
                rec.X,
                rec.Y + 19.0 * s,
                rec.Width,
                13.0 * s,
                fonts.reg(1),
                MUTED,
                StringAlignmentCenter,
            );
            layout.hit(Hit::Tier(index), rec);
        }
        cy += 34.0 * s + 6.0 * s;
        let caption = selected_tier
            .map(|index| TIERS[index].caption)
            .unwrap_or("Custom model from the list below");
        canvas.text(
            caption,
            x,
            cy,
            w,
            14.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        cy += 16.0 * s + 6.0 * s;

        // Dropdown field, same widget as the input picker on the main page.
        let field = rect(x, cy, w, 34.0 * s);
        canvas.fill(field, SURFACE_HI, 8.0 * s);
        let selected_id = self.active_model_id();
        let entry = self.models.iter().find(|entry| entry.id == selected_id);
        let name = entry.map(|entry| entry.name.as_str()).unwrap_or("UL-UNAS");
        if self.status.running {
            canvas.circle(field.X + 12.0 * s, field.Y + field.Height / 2.0, 3.0 * s, GREEN);
        }
        canvas.text(
            name,
            field.X + 24.0 * s,
            field.Y,
            field.Width - 60.0 * s,
            field.Height,
            fonts.reg(6),
            INK,
            StringAlignmentNear,
        );
        canvas.triangle(
            field.X + field.Width - 14.0 * s,
            field.Y + field.Height / 2.0,
            if self.hover == Some(Hit::ModelSelect) {
                INK
            } else {
                MUTED
            },
        );
        self.model_select_rect = field;
        layout.hit(Hit::ModelSelect, field);
        cy += 34.0 * s + 6.0 * s;

        let note = entry.map(|entry| entry.note.clone()).unwrap_or_default();
        let tags = entry
            .map(|entry| entry.good_for.join(", "))
            .unwrap_or_default();
        let detail = if tags.is_empty() {
            note
        } else {
            format!("{note} · {tags}")
        };
        canvas.text(
            &detail,
            x,
            cy,
            w - 100.0 * s,
            16.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentNear,
        );
        let speed = self.model_speed(&selected_id);
        canvas.text(
            speed,
            x + w - 96.0 * s,
            cy,
            50.0 * s,
            16.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentCenter,
        );
        self.paint_rating(
            canvas,
            x + w - 40.0 * s,
            cy + 8.0 * s,
            s,
            entry.map(|entry| entry.quality).unwrap_or(3),
        );
        cy += 16.0 * s + 8.0 * s;

        canvas.text(
            "GET MORE MODELS",
            x,
            cy,
            w,
            14.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        cy += 18.0 * s;
        let row = rect(x, cy, w, 26.0 * s);
        let downloads = self
            .catalog
            .iter()
            .filter(|item| !noisejd_model::catalog_installed(item))
            .count();
        canvas.text(
            "Browse the model catalog",
            row.X,
            row.Y,
            row.Width - 120.0 * s,
            row.Height,
            fonts.reg(5),
            INK,
            StringAlignmentNear,
        );
        canvas.text(
            &format!("{downloads} to try"),
            row.X + row.Width - 118.0 * s,
            row.Y,
            52.0 * s,
            row.Height,
            fonts.reg(2),
            MUTED,
            StringAlignmentCenter,
        );
        let chip_x = row.X + row.Width - self.action_width(canvas, fonts, "Open", s);
        let chip = self.paint_action(canvas, fonts, "Open", chip_x, row.Y, s, Hit::CatalogOpen);
        layout.hit(Hit::CatalogOpen, chip);
        self.catalog_anchor = row;

        // Record card
        let record_top = top + models_h + gap;
        let card = rect(outer_x, record_top, outer_w, record_h);
        canvas.fill(card, SURFACE, 10.0 * s);
        canvas.stroke(card, BORDER, 10.0 * s, 1.0 * s);
        let mut cy = record_top + inner;
        canvas.text(
            "RECORD YOUR MIC",
            x,
            cy,
            w - 90.0 * s,
            16.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        canvas.text(
            &format!("{} clips", self.clips.len()),
            x + w - 90.0 * s,
            cy,
            90.0 * s,
            16.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentCenter,
        );
        cy += 22.0 * s;

        let recording = self.status.recording;
        let seconds_left = (RECORD_AUTO_STOP - self.handle.recording_seconds()).max(0.0);
        let cards = [
            (RecordCategory::Static, "Background", "fans, hum, hiss"),
            (RecordCategory::Unwanted, "Unwanted", "keys, clicks, chatter"),
            (RecordCategory::Keep, "Your voice", "normal speech"),
        ];
        let gap_x = 8.0 * s;
        let card_w = (w - 2.0 * gap_x) / 3.0;
        for (index, (category, title, hint)) in cards.iter().enumerate() {
            let chip = rect(x + index as f32 * (card_w + gap_x), cy, card_w, 54.0 * s);
            let active = recording == Some(*category);
            let hot = self.hover == Some(Hit::Rec(index));
            canvas.fill(chip, if active || hot { SURFACE_HI } else { FIELD }, 8.0 * s);
            canvas.text(
                title,
                chip.X,
                chip.Y + 5.0 * s,
                chip.Width,
                18.0 * s,
                fonts.reg(5),
                if active { AMBER } else { INK },
                StringAlignmentCenter,
            );
            let sub = if active {
                format!("{seconds_left:.0} s left")
            } else {
                match self.clip_count(*category) {
                    0 => hint.to_string(),
                    1 => "1 clip".to_string(),
                    count => format!("{count} clips"),
                }
            };
            canvas.text(
                &sub,
                chip.X,
                chip.Y + 27.0 * s,
                chip.Width,
                16.0 * s,
                fonts.reg(2),
                if active { RED } else { MUTED },
                StringAlignmentCenter,
            );
            layout.hit(Hit::Rec(index), chip);
        }
        cy += 58.0 * s;
        canvas.text(
            if recording.is_some() {
                "Tap the card again to stop."
            } else {
                "One click · stops after 15 s"
            },
            x,
            cy,
            w,
            16.0 * s,
            fonts.reg(2),
            if recording.is_some() { RED } else { MUTED },
            StringAlignmentNear,
        );
        cy += 24.0 * s;

        if clip_rows > 0 {
            canvas.text(
                "RECENT CLIPS",
                x,
                cy,
                w,
                18.0 * s,
                fonts.reg(1),
                MUTED,
                StringAlignmentNear,
            );
            cy += 18.0 * s;
            let remove_w = self.action_width(canvas, fonts, "Remove", s);
            let remove_x = x + w - remove_w;
            for (offset, clip) in self.clips.iter().rev().take(clip_rows).enumerate() {
                let index = self.clips.len() - 1 - offset;
                let label = format!(
                    "{} · {}",
                    clip_time(&clip.file),
                    match clip.category {
                        RecordCategory::Static => "Background",
                        RecordCategory::Unwanted => "Unwanted",
                        RecordCategory::Keep => "Voice",
                    }
                );
                canvas.text(
                    &label,
                    x,
                    cy,
                    w - remove_w - 58.0 * s,
                    26.0 * s,
                    fonts.reg(3),
                    INK,
                    StringAlignmentNear,
                );
                canvas.text(
                    &format!("{:.0} s", clip.seconds),
                    x + w - remove_w - 52.0 * s,
                    cy,
                    46.0 * s,
                    26.0 * s,
                    fonts.reg(2),
                    MUTED,
                    StringAlignmentCenter,
                );
                let chip = self.paint_action(
                    canvas,
                    fonts,
                    "Remove",
                    remove_x,
                    cy + 1.0 * s,
                    s,
                    Hit::RemoveClip(index),
                );
                layout.hit(Hit::RemoveClip(index), chip);
                cy += 26.0 * s;
            }
        }

        // Benchmark card
        let bench_top = record_top + record_h + gap;
        let card = rect(outer_x, bench_top, outer_w, bench_h);
        canvas.fill(card, SURFACE, 10.0 * s);
        canvas.stroke(card, BORDER, 10.0 * s, 1.0 * s);
        let mut y = bench_top + inner;

        // Benchmark
        canvas.text(
            "MODEL CHECK",
            x,
            y,
            w - 110.0 * s,
            12.0 * s,
            fonts.reg(1),
            MUTED,
            StringAlignmentNear,
        );
        let running = self.bench_rx.is_some();
        let run_label = if running { "Testing…" } else { "Test models" };
        let run_x = x + w - self.action_width(canvas, fonts, run_label, s);
        let run = self.paint_action(canvas, fonts, run_label, run_x, y - 6.0 * s, s, Hit::BenchAll);
        layout.hit(Hit::BenchAll, run);
        y += 20.0 * s;

        if self.bench_rows.is_empty() {
            canvas.text(
                if running {
                    "Testing…"
                } else {
                    "See which model fits your mic best."
                },
                x,
                y,
                w,
                18.0 * s,
                fonts.reg(2),
                MUTED,
                StringAlignmentNear,
            );
        }
        for row_data in self.bench_rows.iter().take(5) {
            canvas.text(
                &row_data.label,
                x,
                y,
                w * 0.38,
                20.0 * s,
                fonts.reg(5),
                INK,
                StringAlignmentNear,
            );
            let (text, color) = match (&row_data.result, &row_data.error) {
                (Some(result), _) => (
                    format!(
                        "{} · {} · {}",
                        speed_word(result.realtime_x),
                        memory_word(result.mem_mb),
                        gpu_word(result.gpu_pct)
                    ),
                    MUTED,
                ),
                (None, Some(error)) => (error.chars().take(46).collect(), RED),
                _ => ("…".to_string(), MUTED),
            };
            canvas.text(
                &text,
                x + w * 0.38,
                y,
                w * 0.62,
                20.0 * s,
                fonts.reg(2),
                color,
                StringAlignmentNear,
            );
            y += 20.0 * s;
        }
    }

    /// Searchable model picker popup under the lab's model field.
    fn paint_model_dropdown(&self, canvas: &Canvas, fonts: &Fonts, s: f32, layout: &mut Layout) {
        let base = self.model_select_rect;
        if base.Width <= 0.0 {
            return;
        }
        let filtered = self.filtered_models();
        let visible = filtered.len().clamp(1, 6);
        let highlight = self.model_highlight.min(filtered.len().saturating_sub(1));
        let offset = highlight
            .saturating_sub(visible - 1)
            .min(filtered.len().saturating_sub(visible));
        let row_h = 27.0 * s;
        let search_h = 28.0 * s;
        let h = 8.0 * s + search_h + visible as f32 * row_h + 6.0 * s;
        let y = (base.Y + base.Height + 4.0 * s).min(WINDOW_H * s - h - 16.0 * s);
        let popup = rect(base.X, y, base.Width, h);
        layout.model_dropdown_rect = popup;
        canvas.fill(popup, SURFACE, 10.0 * s);
        canvas.stroke(popup, BORDER, 10.0 * s, 1.0 * s);

        let field = rect(
            popup.X + 5.0 * s,
            popup.Y + 5.0 * s,
            popup.Width - 10.0 * s,
            search_h - 6.0 * s,
        );
        canvas.fill(field, FIELD, 6.0 * s);
        let (label, color) = if self.model_filter.trim().is_empty() {
            ("Search models…".to_string(), MUTED)
        } else {
            (self.model_filter.clone(), INK)
        };
        canvas.text(
            &label,
            field.X + 8.0 * s,
            field.Y,
            field.Width - 16.0 * s,
            field.Height,
            fonts.reg(2),
            color,
            StringAlignmentNear,
        );

        let mut row_y = popup.Y + 8.0 * s + search_h;
        if filtered.is_empty() {
            canvas.text(
                "No matches",
                popup.X + 12.0 * s,
                row_y,
                popup.Width - 24.0 * s,
                row_h,
                fonts.reg(2),
                MUTED,
                StringAlignmentNear,
            );
            return;
        }
        let selected = self.selected_model();
        for (position, &index) in filtered
            .iter()
            .enumerate()
            .skip(offset)
            .take(visible)
        {
            let Some(entry) = self.models.get(index) else {
                continue;
            };
            let row = rect(
                popup.X + 2.0 * s,
                row_y,
                popup.Width - 4.0 * s,
                row_h,
            );
            if position == highlight || self.hover == Some(Hit::ModelItem(index)) {
                canvas.fill(row, SURFACE_HI, 6.0 * s);
            }
            canvas.text(
                &entry.name,
                row.X + 10.0 * s,
                row.Y,
                row.Width - 100.0 * s,
                row.Height,
                fonts.reg(5),
                INK,
                StringAlignmentNear,
            );
            canvas.text(
                self.model_speed(&entry.id),
                row.X + row.Width - 96.0 * s,
                row.Y,
                40.0 * s,
                row.Height,
                fonts.reg(2),
                MUTED,
                StringAlignmentCenter,
            );
            self.paint_rating(
                canvas,
                row.X + row.Width - 48.0 * s,
                row.Y + row.Height / 2.0,
                s,
                entry.quality,
            );
            if entry.id == selected {
                canvas.circle(row.X + row.Width - 58.0 * s, row.Y + row.Height / 2.0, 2.5 * s, GREEN);
            }
            layout.hit(Hit::ModelItem(index), row);
            row_y += row_h;
        }
    }

    /// Searchable catalog popup: every downloadable model with its size.
    fn paint_catalog_dropdown(&self, canvas: &Canvas, fonts: &Fonts, s: f32, layout: &mut Layout) {
        let base = self.catalog_anchor;
        if base.Width <= 0.0 {
            return;
        }
        let filtered = self.filtered_catalog();
        let visible = filtered.len().clamp(1, 6);
        let highlight = self.catalog_highlight.min(filtered.len().saturating_sub(1));
        let offset = highlight
            .saturating_sub(visible - 1)
            .min(filtered.len().saturating_sub(visible));
        let row_h = 30.0 * s;
        let search_h = 28.0 * s;
        let h = 8.0 * s + search_h + visible as f32 * row_h + 6.0 * s;
        let y = (base.Y + base.Height + 4.0 * s).min(WINDOW_H * s - h - 16.0 * s);
        let popup = rect(base.X, y, base.Width, h);
        layout.catalog_dropdown_rect = popup;
        canvas.fill(popup, SURFACE, 10.0 * s);
        canvas.stroke(popup, BORDER, 10.0 * s, 1.0 * s);

        let field = rect(
            popup.X + 5.0 * s,
            popup.Y + 5.0 * s,
            popup.Width - 10.0 * s,
            search_h - 6.0 * s,
        );
        canvas.fill(field, FIELD, 6.0 * s);
        let (label, color) = if self.catalog_filter.trim().is_empty() {
            ("Search all models…".to_string(), MUTED)
        } else {
            (self.catalog_filter.clone(), INK)
        };
        canvas.text(
            &label,
            field.X + 8.0 * s,
            field.Y,
            field.Width - 16.0 * s,
            field.Height,
            fonts.reg(2),
            color,
            StringAlignmentNear,
        );

        let mut row_y = popup.Y + 8.0 * s + search_h;
        if filtered.is_empty() {
            canvas.text(
                "No matches",
                popup.X + 12.0 * s,
                row_y,
                popup.Width - 24.0 * s,
                row_h,
                fonts.reg(2),
                MUTED,
                StringAlignmentNear,
            );
            return;
        }
        for (position, &index) in filtered
            .iter()
            .enumerate()
            .skip(offset)
            .take(visible)
        {
            let item = &self.catalog[index];
            let installed = noisejd_model::catalog_installed(item);
            let downloading = self.dn_index == Some(index);
            let row = rect(
                popup.X + 2.0 * s,
                row_y,
                popup.Width - 4.0 * s,
                row_h,
            );
            if position == highlight || self.hover == Some(Hit::CatalogItem(index)) {
                canvas.fill(row, SURFACE_HI, 6.0 * s);
            }
            canvas.text(
                item.name,
                row.X + 10.0 * s,
                row.Y,
                row.Width - 190.0 * s,
                row.Height,
                fonts.reg(5),
                if installed { MUTED } else { INK },
                StringAlignmentNear,
            );
            canvas.text(
                &size_word(item.size),
                row.X + row.Width - 188.0 * s,
                row.Y,
                48.0 * s,
                row.Height,
                fonts.reg(2),
                MUTED,
                StringAlignmentCenter,
            );
            let label = if downloading {
                let pct = self.dn_progress.load(Ordering::Relaxed) as f64
                    / item.size.max(1) as f64
                    * 100.0;
                format!("{pct:.0}%")
            } else if installed {
                "Added".to_string()
            } else {
                "Get".to_string()
            };
            let chip_x = row.X + row.Width - self.action_width(canvas, fonts, &label, s);
            let chip = self.paint_action(canvas, fonts, &label, chip_x, row.Y, s, Hit::CatalogItem(index));
            layout.hit(Hit::CatalogItem(index), chip);
            row_y += row_h;
        }
    }

    fn paint_footer(&self, canvas: &Canvas, fonts: &Fonts, width: f32, s: f32, height: f32) {        let x = PAD * s;
        let w = width - 2.0 * PAD * s;
        let divider_y = height - 62.0 * s;
        canvas.line(x, divider_y, x + w, divider_y, BORDER, 1.0 * s);
        let label = format!(
            "{} · {}",
            self.active_model_name(),
            self.model_credit(&self.active_model_id())
        );
        canvas.text(
            &label,
            x,
            divider_y + 8.0 * s,
            w - 80.0 * s,
            24.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentNear,
        );
        canvas.text(
            &format!("v{}", env!("CARGO_PKG_VERSION")),
            x + w - 80.0 * s,
            divider_y + 8.0 * s,
            80.0 * s,
            24.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentCenter,
        );
    }

    fn paint_toast(&self, canvas: &Canvas, fonts: &Fonts, width: f32, height: f32, s: f32) {
        let Some(toast) = &self.toast else {
            return;
        };
        let text_w = canvas.measure(&toast.text, fonts.reg(4)) + 28.0 * s;
        let rect = rect((width - text_w) / 2.0, height - 52.0 * s, text_w, 32.0 * s);
        canvas.fill(rect, SURFACE, 10.0 * s);
        canvas.stroke(rect, BORDER, 10.0 * s, 1.0 * s);
        canvas.text(
            &toast.text,
            rect.X + 14.0 * s,
            rect.Y,
            rect.Width - 28.0 * s,
            rect.Height,
            fonts.reg(4),
            if toast.error { RED } else { INK },
            StringAlignmentCenter,
        );
    }

    fn paint_dropdown(&self, canvas: &Canvas, fonts: &Fonts, s: f32, layout: &mut Layout) {
        let base = self.select_rect;
        let item_h = 28.0 * s;
        let rows = self.input_options.len().max(1);
        let visible = rows.min(7);
        let h = visible as f32 * item_h + 8.0 * s;
        let y = (base.Y + base.Height + 4.0 * s).min(WINDOW_H * s - h - 20.0 * s);
        let popup = rect(base.X, y, base.Width.max(190.0 * s), h);
        layout.dropdown_rect = popup;
        canvas.fill(popup, SURFACE, 10.0 * s);
        canvas.stroke(popup, BORDER, 10.0 * s, 1.0 * s);
        let selected = self.selection();
        for index in 0..visible {
            let label = &self.input_options[index];
            let row = rect(
                popup.X + 2.0 * s,
                popup.Y + 4.0 * s + index as f32 * item_h,
                popup.Width - 4.0 * s,
                item_h,
            );
            if self.hover == Some(Hit::SelectItem(index)) {
                canvas.fill(row, SURFACE_HI, 6.0 * s);
            }
            canvas.text(
                label,
                row.X + 10.0 * s,
                row.Y,
                row.Width - 30.0 * s,
                row.Height,
                fonts.reg(5),
                INK,
                StringAlignmentNear,
            );
            if label == &selected {
                let cx = row.X + row.Width - 14.0 * s;
                let cy = row.Y + row.Height / 2.0;
                canvas.line(cx - 4.0 * s, cy, cx - 1.0 * s, cy + 3.0 * s, INK, 1.5 * s);
                canvas.line(
                    cx - 1.0 * s,
                    cy + 3.0 * s,
                    cx + 4.0 * s,
                    cy - 3.0 * s,
                    INK,
                    1.5 * s,
                );
            }
            layout.hit(Hit::SelectItem(index), row);
        }
    }

    fn paint_switch(&self, canvas: &Canvas, rect: RectF, on: bool, _title: bool) {
        let s = self.scale;
        let track = if on { INK } else { SURFACE_HI };
        canvas.fill(rect, track, 9.5 * s);
        canvas.stroke(rect, if on { INK } else { BORDER }, 9.5 * s, 1.0 * s);
        let knob_x = if on {
            rect.X + rect.Width - 9.5 * s
        } else {
            rect.X + 9.5 * s
        };
        canvas.circle(
            knob_x,
            rect.Y + rect.Height / 2.0,
            7.0 * s,
            if on { BG } else { MUTED },
        );
    }

    fn segmented_width(&self, canvas: &Canvas, fonts: &Fonts, labels: &[&str], s: f32) -> f32 {
        labels
            .iter()
            .map(|label| canvas.measure(label, fonts.reg(4)) + 20.0 * s)
            .sum::<f32>()
            + 4.0 * s
    }

    fn paint_segmented(
        &self,
        canvas: &Canvas,
        fonts: &Fonts,
        right: f32,
        y: f32,
        s: f32,
        labels: &[&str],
        current: usize,
        hovered: Option<usize>,
    ) -> Vec<RectF> {
        let width = self.segmented_width(canvas, fonts, labels, s);
        let outer = rect(right - width, y, width, 26.0 * s);
        canvas.fill(outer, FIELD, 6.0 * s);
        canvas.stroke(outer, BORDER, 6.0 * s, 1.0 * s);
        let mut x = outer.X + 2.0 * s;
        let mut items = Vec::with_capacity(labels.len());
        for (index, label) in labels.iter().enumerate() {
            let w = canvas.measure(label, fonts.reg(4)) + 20.0 * s;
            let item = rect(x, outer.Y + 2.0 * s, w, 22.0 * s);
            if index == current {
                canvas.fill(item, SURFACE_HI, 4.0 * s);
            }
            let color = if index == current || hovered == Some(index) {
                INK
            } else {
                MUTED
            };
            canvas.text(
                label,
                item.X,
                item.Y,
                item.Width,
                item.Height,
                fonts.reg(4),
                color,
                StringAlignmentCenter,
            );
            items.push(item);
            x += w;
        }
        items
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_meter(
        &self,
        canvas: &Canvas,
        fonts: &Fonts,
        left: f32,
        y: f32,
        width: f32,
        s: f32,
        label: &str,
        level: f32,
    ) {
        canvas.text(
            &label.to_uppercase(),
            left,
            y - 1.0 * s,
            30.0 * s,
            12.0 * s,
            fonts.reg(0),
            MUTED,
            StringAlignmentNear,
        );
        self.paint_meter_segments(canvas, left + 32.0 * s, y, width - 32.0 * s, s, level);
    }

    fn paint_meter_segments(
        &self,
        canvas: &Canvas,
        track_x: f32,
        y: f32,
        track_w: f32,
        s: f32,
        level: f32,
    ) {
        canvas.fill(rect(track_x, y, track_w, 10.0 * s), SURFACE, 0.0);
        let segments = 26;
        let gap = 2.0 * s;
        let seg_w = (track_w - gap * (segments - 1) as f32) / segments as f32;
        let lit = (level.clamp(0.0, 1.0).sqrt() * segments as f32).round() as usize;
        for index in 0..segments {
            let x = track_x + index as f32 * (seg_w + gap);
            let segment = rect(x, y, seg_w, 10.0 * s);
            let color = if index < lit {
                if index >= segments - 4 { AMBER } else { GREEN }
            } else {
                SURFACE_HI
            };
            canvas.fill(segment, color, 1.0 * s);
        }
    }

    fn button_width(&self, canvas: &Canvas, fonts: &Fonts, label: &str, _pad: usize) -> f32 {
        canvas.measure(label, fonts.reg(6))
    }
}

/// Rasterises the brand logo at exactly `px` pixels for crisp 1:1 drawing.
/// GDI+ keeps referencing the returned buffer, so the caller must keep it
/// alive for as long as the bitmap.
unsafe fn make_logo(px: i32) -> (Vec<u8>, *mut GpBitmap) {
    unsafe {
        let (rgba, width, height) = noisejd_brand::rgba(px.max(1) as usize);
        // GDI+ expects BGRA bytes for PixelFormat32bppARGB; the brand crate
        // returns RGBA.
        let mut bgra = rgba;
        for pixel in bgra.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let stride = (width * 4) as i32;
        let mut bitmap: *mut GpBitmap = ptr::null_mut();
        if GdipCreateBitmapFromScan0(
            width as i32,
            height as i32,
            stride,
            0x0026200A, // PixelFormat32bppARGB
            Some(bgra.as_ptr()),
            &mut bitmap,
        )
        .ok()
        .is_none()
        {
            return (Vec::new(), ptr::null_mut());
        }
        (bgra, bitmap)
    }
}

fn paint_logo(graphics: *mut GpGraphics, x: f32, y: f32, size: f32, bitmap: *mut GpBitmap) {
    unsafe {
        GdipSetInterpolationMode(graphics, InterpolationModeHighQualityBicubic);
        GdipSetPixelOffsetMode(graphics, PixelOffsetModeHighQuality);
        GdipDrawImageRectI(
            graphics,
            bitmap as *mut GpImage,
            x.round() as i32,
            y.round() as i32,
            size.round() as i32,
            size.round() as i32,
        );
    }
}

fn colorref(argb: u32) -> COLORREF {
    COLORREF(((argb & 0xFF) << 16) | (argb & 0x00FF_00) | ((argb >> 16) & 0xFF))
}

/// Draws both rows of one meter track with plain GDI fills into `hdc`.
unsafe fn meter_tracks(hdc: HDC, brush: HBRUSH, width: i32, y: f32, s: f32, level: f32) {
    unsafe {
        let segments = 26;
        let gap = 2.0 * s;
        let track_w = width as f32;
        let seg_w = (track_w - gap * (segments - 1) as f32) / segments as f32;
        let lit = (level.clamp(0.0, 1.0).sqrt() * segments as f32).round() as usize;
        for index in 0..segments {
            let x = index as f32 * (seg_w + gap);
            let color = if index < lit {
                if index >= segments - 4 { AMBER } else { GREEN }
            } else {
                SURFACE_HI
            };
            SetDCBrushColor(hdc, colorref(color));
            let segment = RECT {
                left: x.round() as i32,
                top: y.round() as i32,
                right: (x + seg_w).round() as i32,
                bottom: (y + 10.0 * s).round() as i32,
            };
            FillRect(hdc, &segment, brush);
        }
    }
}

/// Plain-language CPU verdict from the benchmark's realtime factor.
fn speed_word(realtime_x: f64) -> &'static str {
    if realtime_x >= 60.0 {
        "Very fast"
    } else if realtime_x >= 20.0 {
        "Fast"
    } else if realtime_x >= 6.0 {
        "OK"
    } else {
        "Slow"
    }
}

/// Plain-language memory verdict from the model's footprint.
fn memory_word(mb: f64) -> &'static str {
    if mb < 24.0 {
        "tiny memory"
    } else if mb < 96.0 {
        "light memory"
    } else if mb < 256.0 {
        "some memory"
    } else {
        "heavy memory"
    }
}

/// `18:30` out of `20261215-183001-unwanted.wav`.
fn clip_time(file: &str) -> String {
    match (file.get(9..11), file.get(11..13)) {
        (Some(hour), Some(minute)) => format!("{hour}:{minute}"),
        _ => String::new(),
    }
}

/// `0.8 MB` / `512 KB` for catalog rows.
fn size_word(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else {
        format!("{:.0} KB", bytes as f64 / 1000.0)
    }
}

fn gpu_word(gpu: Option<f64>) -> String {
    match gpu {
        Some(pct) if pct >= 0.5 => format!("GPU {pct:.0}%"),
        _ => "CPU only".to_string(),
    }
}

fn scale_for(hwnd: HWND) -> f32 {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            let app = create.lpCreateParams as *mut Native;
            if !app.is_null() {
                (*app).hwnd = hwnd;
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, app as isize);
            return LRESULT(1);
        }
        let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        let app_ptr = raw as *mut Native;
        if app_ptr.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let app = &mut *app_ptr;
        match message {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut paint);
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                let width = (client.right - client.left) as f32;
                let height = (client.bottom - client.top) as f32;
                let memory_dc = CreateCompatibleDC(Some(hdc));
                let bitmap = CreateCompatibleBitmap(hdc, client.right, client.bottom);
                let previous = SelectObject(memory_dc, bitmap.into());
                app.ensure_fonts(scale_for(hwnd));
                app.paint(memory_dc, width, height);
                let _ = BitBlt(
                    hdc,
                    0,
                    0,
                    client.right,
                    client.bottom,
                    Some(memory_dc),
                    0,
                    0,
                    SRCCOPY,
                );
                let _ = SelectObject(memory_dc, previous);
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(memory_dc);
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER if wparam.0 == TIMER_ID => {
                app.on_timer();
                LRESULT(0)
            }
            WM_WAKE => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                if !app.hover_inside {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut track);
                }
                app.hover_inside = true;
                app.update_hover(x, y);
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                app.hover_inside = false;
                if app.hover.take().is_some() {
                    app.repaint_soon();
                }
                LRESULT(0)
            }
            WM_CHAR => {
                if let Some(ch) = char::from_u32(wparam.0 as u32) {
                    if !ch.is_control() {
                        app.on_search_char(ch);
                    }
                }
                LRESULT(0)
            }
            WM_KEYDOWN => {
                app.on_search_key(wparam.0 as u32);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                app.on_click(x, y);
                LRESULT(0)
            }
            WM_NCHITTEST => {
                let mut point = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point);
                let in_buttons = point.y >= 0
                    && point.y < (TITLEBAR_H * app.scale) as i32
                    && point.x >= (TITLE_ACTIONS_X * app.scale) as i32;
                if point.y >= 0
                    && point.y < (TITLEBAR_H * app.scale) as i32
                    && !in_buttons
                    && point.x >= 0
                    && point.x < (WINDOW_W * app.scale) as i32
                {
                    LRESULT(HTCAPTION as isize)
                } else {
                    LRESULT(HTCLIENT as isize)
                }
            }
            WM_EXITSIZEMOVE => {
                let mut outer = RECT::default();
                if GetWindowRect(hwnd, &mut outer).is_ok() {
                    app.settings.window_pos = Some([outer.left as f32, outer.top as f32]);
                    app.dirty = true;
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                app.fonts = None;
                app.scale = scale_for(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_CLOSE => {
                app.hide_to_tray();
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

static REGISTER: Once = Once::new();

fn register_class(instance: HINSTANCE) {
    REGISTER.call_once(|| unsafe {
        // The exe's embedded group icon (resource id 1, see build.rs).
        let icon = LoadIconW(Some(instance), PCWSTR(1 as *const u16)).unwrap_or_default();
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hIcon: icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("NoiseJD.Native"),
            ..Default::default()
        };
        RegisterClassW(&class);
    });
}

/// Runs the native shell until the user quits from the tray.
pub fn run(audio_enabled: bool, start_hidden: bool, start_lab: bool) -> Result<(), String> {
    let settings = Settings::load();
    let mut app = Box::new(Native::new(settings, audio_enabled, start_hidden));
    app.lab = start_lab;

    let instance = unsafe { GetModuleHandleW(None) }.map_err(|error| error.message())?;
    let instance = HINSTANCE(instance.0);
    register_class(instance);

    let scale = 1.0f32;
    let width = (WINDOW_W * scale) as i32;
    let height = (WINDOW_H * scale) as i32;
    let (x, y) = match app.settings.window_pos {
        Some([x, y]) => (x as i32, y as i32),
        None => (100, 100),
    };
    let style = if start_hidden {
        WS_POPUP
    } else {
        WS_POPUP | WS_VISIBLE
    };
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0x0004_0000), // WS_EX_APPWINDOW
            w!("NoiseJD.Native"),
            w!("Noise JD"),
            style,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance),
            Some(&mut *app as *mut _ as *const c_void),
        )
    }
    .map_err(|error| error.message())?;
    app.hwnd = hwnd;
    app.scale = scale_for(hwnd);
    let w = (WINDOW_W * app.scale) as i32;
    let h = (WINDOW_H * app.scale) as i32;
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        tray::set_hwnd(hwnd.0 as isize);
        tray::set_wake_hwnd(hwnd.0 as isize);
        SetTimer(Some(hwnd), TIMER_ID, 250, None);
    }

    match tray::install(app.settings.bypass) {
        Ok(tray) => {
            tray::spawn_listener();
            app.tray = Some(tray);
        }
        Err(error) => eprintln!("[tray] {error}"),
    }

    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_ID);
    }
    drop(app);
    Ok(())
}
