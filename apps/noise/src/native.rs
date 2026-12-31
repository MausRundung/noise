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

use noisejd_audio::{AudioHandle, Cleanup, RecordCategory, StartConfig, Status, recorder};
use noisejd_core::{APP_NAME, Settings};
use noisejd_model::ModelEntry;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DC_BRUSH, DeleteDC,
    DeleteObject, EndPaint, FillRect, GetDC, GetStockObject, HBRUSH, HDC, InvalidateRect,
    PAINTSTRUCT, ReleaseDC, SRCCOPY, SelectObject, SetDCBrushColor,
};
use windows::Win32::Graphics::GdiPlus::{
    CombineModeReplace, FillModeAlternate, FontStyleRegular, GdipAddPathArc, GdipClosePathFigure,
    GdipCreateBitmapFromScan0, GdipCreateFont, GdipCreateFontFamilyFromName, GdipCreateFromHDC,
    GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipCreateStringFormat, GdipDeleteBrush,
    GdipDeleteFont, GdipDeleteFontFamily, GdipDeleteGraphics, GdipDeletePath, GdipDeletePen,
    GdipDeleteStringFormat, GdipDisposeImage, GdipDrawImageRectI, GdipDrawLine,
    GdipDrawString, GdipFillEllipse, GdipFillPath, GdipFillPolygon, GdipFillRectangle,
    GdipGraphicsClear, GdipMeasureString, GdipResetClip, GdipSetClipRect,
    GdipSetInterpolationMode, GdipSetPixelOffsetMode, GdipSetSmoothingMode,
    GdipSetStringFormatAlign, GdipSetStringFormatLineAlign, GdipSetTextRenderingHint,
    GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GpBitmap, GpFont, GpFontFamily,
    GpGraphics, GpImage, GpPath, GpPen, GpSolidFill, GpStringFormat,
    InterpolationModeHighQualityBicubic, PixelOffsetModeHighQuality, PointF, RectF,
    SmoothingModeAntiAlias, StringAlignment, StringAlignmentCenter, StringAlignmentNear,
    TextRenderingHintClearTypeGridFit, UnitPixel,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetMessageW, GetWindowLongPtrW, GetWindowRect,
    HTCAPTION, HTCLIENT, IDC_ARROW, KillTimer, LoadCursorW, LoadIconW, MSG, PostQuitMessage,
    RegisterClassW, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_NCCREATE, WM_NCHITTEST, WM_PAINT, WM_TIMER, WNDCLASSW, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::{platform, tray};

const WINDOW_W: f32 = 440.0;
const WINDOW_H: f32 = 690.0;
const TITLEBAR_H: f32 = 44.0;
/// Height of the bottom tab bar.
const NAV_H: f32 = 62.0;
/// Left edge of the titlebar window buttons; everything before it is the
/// drag handle.
const TITLE_ACTIONS_X: f32 = WINDOW_W - 10.0 - 76.0;
/// One-click clips stop by themselves after this long.
const RECORD_AUTO_STOP: f32 = 15.0;

const BG: u32 = 0xFF0D0D0E;
const SURFACE: u32 = 0xFF151518;
const ACTIVE: u32 = 0xFF222227;
const HOVER: u32 = 0xFF1B1B20;
const HAIRLINE: u32 = 0x0FFFFFFF;
const INK: u32 = 0xFFF4F4F6;
const SECONDARY: u32 = 0xFF9898A1;
const MUTED: u32 = 0xFF65656F;
const ACCENT: u32 = 0xFF3ECF7E;
const ACCENT_SOFT: u32 = 0x1F3ECF7E;
const METER_GREEN: u32 = 0xFF78E05A;
const METER_GREEN_SOFT: u32 = 0x8078E05A;
const METER_GREEN_SOFT_SOLID: u32 = 0xFF427734;
const DOT_GLOW: u32 = 0x1F78E05A;
const DANGER: u32 = 0xFFF06565;
const DANGER_SOFT: u32 = 0x24F06565;
const METER_OFF: u32 = 0xFF1E1E22;
const LIT_MUTED: u32 = 0xFF46464F;
const TOGGLE_OFF_BG: u32 = 0xFF242429;
const TOGGLE_OFF_KNOB: u32 = 0xFF7C7C86;
const TOGGLE_ON_KNOB: u32 = 0xFF101012;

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
    meta: &'static str,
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
        meta: "Lowest CPU",
    },
    ModelTier {
        title: "Medium",
        model: Some(noisejd_model::MEDIUM_ID),
        meta: "Balanced CPU",
    },
    ModelTier {
        title: "Large",
        model: Some(noisejd_model::LARGE_ID),
        meta: "Best quality",
    },
];

const WM_WAKE: u32 = WM_APP + 1;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_ID: usize = 1;

#[derive(Clone, Copy)]
struct Fonts {
    regular: [*mut GpFont; 8],
    semibold: [*mut GpFont; 2],
    format_near: *mut GpStringFormat,
    format_center: *mut GpStringFormat,
}

const F_REGULAR: [f32; 8] = [10.5, 11.0, 11.5, 12.0, 12.5, 13.0, 14.0, 20.0];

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
            for (slot, size) in semibold.iter_mut().zip([12.5f32, 21.0]) {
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
enum Tab {
    Main,
    Audio,
    Lab,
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
    Autostart,
    Tab(Tab),
    Tier(usize),
    Rec(usize),
    PlayClip(usize),
    RemoveClip(usize),
    Min,
    Close,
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
    tab: Tab,
    scroll: f32,
    max_scroll: f32,
    playing: Option<(String, Instant, f32)>,
    models: Vec<ModelEntry>,
    clips: Vec<recorder::ClipEntry>,
    catalog: &'static [noisejd_model::CatalogEntry],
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
            tab: Tab::Main,
            scroll: 0.0,
            max_scroll: 0.0,
            playing: None,
            models: noisejd_model::list(),
            clips: recorder::clips(),
            catalog: noisejd_model::catalog(),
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
            if self.tab == Tab::Lab {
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
        options.extend(
            self.status
                .inputs
                .iter()
                .filter(|device| !device.name.to_ascii_lowercase().contains("vb-audio virtual"))
                .map(|device| device.name.clone()),
        );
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
        self.poll_download();
        if let Some((_, started, seconds)) = &self.playing {
            if started.elapsed().as_secs_f32() >= *seconds {
                self.playing = None;
                self.repaint_soon();
            }
        }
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
            || self.playing.is_some()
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
        } else if live && visible && self.tab == Tab::Main {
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
            SetDCBrushColor(memory, colorref(BG));
            let full = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            FillRect(memory, &full, brush);
            let (mic_color, out_color) = if self.settings.bypass {
                (LIT_MUTED, LIT_MUTED)
            } else {
                (METER_GREEN, METER_GREEN_SOFT_SOLID)
            };
            meter_tracks(memory, brush, w, 0.0, s, self.handle.input_level(), mic_color);
            meter_tracks(
                memory,
                brush,
                w,
                23.0 * s,
                s,
                self.handle.output_level(),
                out_color,
            );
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
            Some(Hit::Tab(tab)) => {
                if self.tab != tab {
                    self.tab = tab;
                    self.scroll = 0.0;
                    self.max_scroll = 0.0;
                    self.dropdown_open = false;
                    if tab == Tab::Lab {
                        self.refresh_lab();
                    }
                    self.repaint_soon();
                }
                return;
            }
            Some(Hit::Tier(index)) => self.choose_tier(index),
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
            Some(Hit::PlayClip(index)) => {
                if let Some(clip) = self.clips.get(index).cloned() {
                    let same = self
                        .playing
                        .as_ref()
                        .is_some_and(|(file, _, _)| file == &clip.file);
                    if same {
                        recorder::stop_playback();
                        self.playing = None;
                    } else {
                        recorder::play(&clip.file);
                        self.playing =
                            Some((clip.file.clone(), Instant::now(), clip.seconds.max(0.1)));
                    }
                }
            }
            Some(Hit::RemoveClip(index)) => {
                if let Some(clip) = self.clips.get(index).cloned() {
                    match recorder::remove(&clip.file) {
                        Ok(()) => {
                            if self
                                .playing
                                .as_ref()
                                .is_some_and(|(file, _, _)| file == &clip.file)
                            {
                                recorder::stop_playback();
                                self.playing = None;
                            }
                            self.refresh_lab();
                            self.toast("Clip removed", false);
                        }
                        Err(error) => self.toast(error, true),
                    }
                }
            }
            Some(Hit::Min) | Some(Hit::Close) => self.hide_to_tray(),
            Some(Hit::SelectItem(_)) | None => {}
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
        recorder::stop_playback();
    }
}

fn inside(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.X && x <= rect.X + rect.Width && y >= rect.Y && y <= rect.Y + rect.Height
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

    fn play_icon(&self, cx: f32, cy: f32, size: f32, color: u32) {
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(color, &mut brush).ok().is_none() {
                return;
            }
            let points = [
                PointF {
                    X: cx - size * 0.45,
                    Y: cy - size,
                },
                PointF {
                    X: cx + size * 0.65,
                    Y: cy,
                },
                PointF {
                    X: cx - size * 0.45,
                    Y: cy + size,
                },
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

const PAD: f32 = 22.0;

struct Layout {
    hits: Vec<(Hit, RectF)>,
    dropdown_rect: RectF,
    select_rect: RectF,
    clip: Option<RectF>,
}

impl Layout {
    fn new() -> Self {
        Self {
            hits: Vec::new(),
            dropdown_rect: RectF::default(),
            select_rect: RectF::default(),
            clip: None,
        }
    }

    fn hit(&mut self, hit: Hit, rec: RectF) {
        let Some(clip) = self.clip else {
            self.hits.push((hit, rec));
            return;
        };
        let x1 = rec.X.max(clip.X);
        let y1 = rec.Y.max(clip.Y);
        let x2 = (rec.X + rec.Width).min(clip.X + clip.Width);
        let y2 = (rec.Y + rec.Height).min(clip.Y + clip.Height);
        if x2 > x1 && y2 > y1 {
            self.hits.push((hit, rect(x1, y1, x2 - x1, y2 - y1)));
        }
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

        self.scroll = self.scroll.clamp(0.0, self.max_scroll);
        let content_top = TITLEBAR_H * s;
        let content_bottom = (height - NAV_H * s).max(content_top);
        let viewport = content_bottom - content_top;
        unsafe {
            GdipSetClipRect(
                graphics,
                0.0,
                content_top,
                width,
                viewport,
                CombineModeReplace,
            );
        }
        layout.clip = Some(rect(0.0, content_top, width, viewport));
        let y0 = content_top - self.scroll;
        let content_end = match self.tab {
            Tab::Main => {
                self.paint_main(&canvas, &fonts, width, s, &mut layout, y0)
            }
            Tab::Audio => {
                self.meter_rect = RectF::default();
                self.paint_audio_tab(&canvas, &fonts, width, s, &mut layout, y0)
            }
            Tab::Lab => {
                self.meter_rect = RectF::default();
                self.paint_lab(&canvas, &fonts, width, s, &mut layout, y0)
            }
        };
        layout.clip = None;
        unsafe {
            GdipResetClip(graphics);
        }
        let content_h = (content_end - y0).max(0.0);
        self.max_scroll = (content_h - viewport).max(0.0);
        if self.max_scroll > 0.5 && content_h > 0.0 {
            let thumb_h = (viewport * viewport / content_h).max(28.0 * s).min(viewport);
            let thumb_y =
                content_top + (self.scroll / self.max_scroll) * (viewport - thumb_h);
            canvas.fill(
                rect(width - 9.0 * s, thumb_y, 5.0 * s, thumb_h),
                0xFF26262C,
                2.5 * s,
            );
        }

        self.paint_titlebar(&canvas, &fonts, width, &mut layout);
        self.paint_nav(&canvas, &fonts, width, height, s, &mut layout);
        if self.dropdown_open && self.tab == Tab::Audio {
            self.paint_dropdown(&canvas, &fonts, s, &mut layout);
        }
        self.paint_toast(&canvas, &fonts, width, height, s);

        self.hits = layout.hits;
        self.dropdown_rect = layout.dropdown_rect;
        self.select_rect = layout.select_rect;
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

    }

    /// Main page: status hero, meters, cleanup and model pickers, virtual mic.
    fn paint_main(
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
        let mut y = start_y + 8.0 * s;

        let running = self.status.running;
        let bypassed = self.settings.bypass;
        let (dot, title, title_color, glow) = if !running {
            (MUTED, "Audio off", MUTED, false)
        } else if bypassed {
            (MUTED, "Bypassed", SECONDARY, false)
        } else {
            (METER_GREEN, "Suppressing noise", INK, true)
        };
        let dot_y = y + 15.0 * s;
        if glow {
            canvas.fill(
                rect(x - 2.5 * s, dot_y - 7.5 * s, 15.0 * s, 15.0 * s),
                DOT_GLOW,
                7.5 * s,
            );
        }
        canvas.circle(x + 5.0 * s, dot_y, 4.5 * s, dot);
        canvas.text(
            title,
            x + 19.0 * s,
            y,
            w - 70.0 * s,
            30.0 * s,
            fonts.semibold[1],
            title_color,
            StringAlignmentNear,
        );
        let toggle = rect(x + w - 40.0 * s, y + 3.0 * s, 40.0 * s, 22.0 * s);
        self.paint_switch(canvas, toggle, !bypassed);
        layout.hit(
            Hit::Bypass,
            rect(x + w - 48.0 * s, y - 2.0 * s, 48.0 * s, 30.0 * s),
        );
        y += 34.0 * s;

        let input = short_input(&self.selection());
        let row_h = 17.0 * s;
        let mut tx = x + 19.0 * s;
        let iw = canvas.measure(&input, fonts.reg(4));
        canvas.text(
            &input,
            tx,
            y,
            iw + 6.0 * s,
            row_h,
            fonts.reg(4),
            SECONDARY,
            StringAlignmentNear,
        );
        tx += iw + 6.0 * s;
        let arrow_w = canvas.measure("→", fonts.reg(4));
        canvas.text(
            "→",
            tx,
            y,
            arrow_w + 4.0 * s,
            row_h,
            fonts.reg(4),
            MUTED,
            StringAlignmentNear,
        );
        tx += arrow_w + 6.0 * s;
        canvas.text(
            &self.mic_short,
            tx,
            y,
            (x + w - tx).max(0.0),
            row_h,
            fonts.reg(4),
            SECONDARY,
            StringAlignmentNear,
        );
        y += row_h;
        if let Some(error) = &self.status.error {
            y += 4.0 * s;
            canvas.text(
                error,
                x + 19.0 * s,
                y,
                w - 19.0 * s,
                16.0 * s,
                fonts.reg(2),
                DANGER,
                StringAlignmentNear,
            );
            y += 16.0 * s;
        }
        y += 26.0 * s;

        let active = !bypassed;
        let lit_mic = if active { METER_GREEN } else { LIT_MUTED };
        let lit_out = if active { METER_GREEN_SOFT } else { LIT_MUTED };
        let track_x = x + 42.0 * s;
        let track_w = w - 42.0 * s;
        canvas.text(
            "MIC",
            x,
            y - 1.0 * s,
            32.0 * s,
            12.0 * s,
            fonts.reg(0),
            MUTED,
            StringAlignmentNear,
        );
        paint_meter_bars(
            canvas,
            track_x,
            y,
            track_w,
            s,
            self.handle.input_level(),
            lit_mic,
        );
        canvas.text(
            "OUT",
            x,
            y + 22.0 * s,
            32.0 * s,
            12.0 * s,
            fonts.reg(0),
            MUTED,
            StringAlignmentNear,
        );
        paint_meter_bars(
            canvas,
            track_x,
            y + 23.0 * s,
            track_w,
            s,
            self.handle.output_level(),
            lit_out,
        );
        self.meter_rect = rect(track_x, y, track_w, 34.0 * s);
        y += 34.0 * s + 20.0 * s;

        canvas.line(x, y, x + w, y, HAIRLINE, 1.0 * s);
        y += 1.0 * s + 20.0 * s;

        canvas.text(
            "Cleanup",
            x,
            y,
            w,
            18.0 * s,
            fonts.reg(4),
            INK,
            StringAlignmentNear,
        );
        y += 18.0 * s + 10.0 * s;
        let labels: Vec<&str> = CLEANUP_CHOICES.iter().map(|(_, label)| *label).collect();
        let current = CLEANUP_CHOICES
            .iter()
            .position(|(level, _)| *level == self.settings.cleanup)
            .unwrap_or(1);
        let hovered = match self.hover {
            Some(Hit::Cleanup(index)) => Some(index),
            _ => None,
        };
        let seg =
            self.paint_segmented_full(canvas, fonts, x, y, w, s, &labels, Some(current), hovered);
        for (index, item) in seg.iter().enumerate() {
            layout.hit(Hit::Cleanup(index), *item);
        }
        y += 38.0 * s + 20.0 * s;
        canvas.line(x, y, x + w, y, HAIRLINE, 1.0 * s);
        y += 1.0 * s + 20.0 * s;

        let selected_tier = self.selected_tier();
        let meta = selected_tier
            .map(|index| TIERS[index].meta)
            .unwrap_or("Custom model");
        canvas.text(
            "Model",
            x,
            y,
            w * 0.5,
            18.0 * s,
            fonts.reg(4),
            INK,
            StringAlignmentNear,
        );
        let mw = canvas.measure(meta, fonts.reg(2));
        canvas.text(
            meta,
            x + w - mw,
            y,
            mw + 4.0 * s,
            18.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentNear,
        );
        y += 18.0 * s + 10.0 * s;
        let tier_labels: Vec<&str> = TIERS.iter().map(|tier| tier.title).collect();
        let hovered = match self.hover {
            Some(Hit::Tier(index)) => Some(index),
            _ => None,
        };
        let seg = self.paint_segmented_full(
            canvas,
            fonts,
            x,
            y,
            w,
            s,
            &tier_labels,
            selected_tier,
            hovered,
        );
        for (index, item) in seg.iter().enumerate() {
            layout.hit(Hit::Tier(index), *item);
        }
        y += 38.0 * s + 20.0 * s;
        canvas.line(x, y, x + w, y, HAIRLINE, 1.0 * s);
        y += 1.0 * s + 20.0 * s;

        canvas.text(
            "Buffer",
            x,
            y,
            w,
            18.0 * s,
            fonts.reg(4),
            INK,
            StringAlignmentNear,
        );
        y += 18.0 * s + 10.0 * s;
        let labels: Vec<&str> = BUFFER_CHOICES.iter().map(|(_, label)| *label).collect();
        let current = BUFFER_CHOICES
            .iter()
            .position(|(samples, _)| *samples == self.settings.buffer_samples)
            .unwrap_or(1);
        let hovered = match self.hover {
            Some(Hit::Buffer(index)) => Some(index),
            _ => None,
        };
        let seg =
            self.paint_segmented_full(canvas, fonts, x, y, w, s, &labels, Some(current), hovered);
        for (index, item) in seg.iter().enumerate() {
            layout.hit(Hit::Buffer(index), *item);
        }
        y += 38.0 * s + 20.0 * s;
        y
    }

    /// Audio page: input device, virtual mic and device actions.
    fn paint_audio_tab(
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
        let mut y = start_y + 14.0 * s;

        canvas.text(
            "Input device",
            x,
            y,
            w,
            18.0 * s,
            fonts.reg(4),
            INK,
            StringAlignmentNear,
        );
        y += 28.0 * s;
        let select = rect(x, y, w, 40.0 * s);
        let hot = self.hover == Some(Hit::Select) || self.dropdown_open;
        canvas.fill(select, if hot { HOVER } else { SURFACE }, 10.0 * s);
        canvas.text(
            &self.selection(),
            select.X + 13.0 * s,
            select.Y,
            select.Width - 44.0 * s,
            select.Height,
            fonts.reg(4),
            INK,
            StringAlignmentNear,
        );
        canvas.triangle(
            select.X + select.Width - 18.0 * s,
            select.Y + select.Height / 2.0,
            MUTED,
        );
        layout.select_rect = select;
        layout.hit(Hit::Select, select);
        y += 40.0 * s + 20.0 * s;
        canvas.line(x, y, x + w, y, HAIRLINE, 1.0 * s);
        y += 1.0 * s + 20.0 * s;

        canvas.text(
            "Output",
            x,
            y,
            w,
            18.0 * s,
            fonts.reg(4),
            INK,
            StringAlignmentNear,
        );
        y += 28.0 * s;
        let output = rect(x, y, w, 40.0 * s);
        canvas.fill(output, SURFACE, 10.0 * s);
        canvas.text(
            &self.mic_full,
            output.X + 13.0 * s,
            output.Y,
            output.Width - 26.0 * s,
            output.Height,
            fonts.reg(4),
            SECONDARY,
            StringAlignmentNear,
        );
        y += 40.0 * s + 10.0 * s;
        canvas.text(
            "Select this as the microphone in Discord, OBS or Windows.",
            x,
            y,
            w,
            16.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentNear,
        );
        y += 16.0 * s + 20.0 * s;
        canvas.line(x, y, x + w, y, HAIRLINE, 1.0 * s);
        y += 1.0 * s + 20.0 * s;

        let gap = 10.0 * s;
        let button_w = (w - gap) / 2.0;
        for (index, (label, hit)) in [("Rescan devices", Hit::Rescan), ("Test tone", Hit::Tone)]
            .into_iter()
            .enumerate()
        {
            let button = rect(x + index as f32 * (button_w + gap), y, button_w, 38.0 * s);
            let hot = self.hover == Some(hit);
            canvas.fill(button, if hot { ACTIVE } else { SURFACE }, 10.0 * s);
            canvas.text(
                label,
                button.X,
                button.Y,
                button.Width,
                button.Height,
                fonts.reg(3),
                INK,
                StringAlignmentCenter,
            );
            layout.hit(hit, button);
        }
        y += 38.0 * s + 20.0 * s;
        canvas.line(x, y, x + w, y, HAIRLINE, 1.0 * s);
        y += 1.0 * s + 20.0 * s;

        canvas.text(
            "Windows Startup",
            x,
            y,
            w - 56.0 * s,
            18.0 * s,
            fonts.reg(5),
            INK,
            StringAlignmentNear,
        );
        canvas.text(
            "Start Noise JD with suppression active on sign-in",
            x,
            y + 18.0 * s,
            w - 56.0 * s,
            16.0 * s,
            fonts.reg(2),
            MUTED,
            StringAlignmentNear,
        );
        let toggle = rect(x + w - 40.0 * s, y + 3.0 * s, 40.0 * s, 22.0 * s);
        self.paint_switch(canvas, toggle, self.autostart_on);
        layout.hit(
            Hit::Autostart,
            rect(x + w - 48.0 * s, y - 2.0 * s, 48.0 * s, 30.0 * s),
        );
        y += 34.0 * s + 20.0 * s;
        y
    }

    /// Bottom tab bar with icon-only Main, Audio and Lab buttons.
    fn paint_nav(
        &self,
        canvas: &Canvas,
        _fonts: &Fonts,
        width: f32,
        height: f32,
        s: f32,
        layout: &mut Layout,
    ) {
        let top = height - NAV_H * s;
        canvas.fill(rect(0.0, top, width, NAV_H * s), BG, 0.0);
        canvas.line(0.0, top, width, top, HAIRLINE, 1.0 * s);
        let pad_x = 18.0 * s;
        let gap = 6.0 * s;
        let button_w = (width - 2.0 * pad_x - 2.0 * gap) / 3.0;
        let button_h = 40.0 * s;
        let button_y = top + (NAV_H * s - button_h) / 2.0 - 1.0 * s;
        let tabs = [Tab::Main, Tab::Audio, Tab::Lab];
        for (index, tab) in tabs.into_iter().enumerate() {
            let hit = Hit::Tab(tab);
            let button = rect(
                pad_x + index as f32 * (button_w + gap),
                button_y,
                button_w,
                button_h,
            );
            let active = self.tab == tab;
            let hot = self.hover == Some(hit);
            let bg = if active || hot { SURFACE } else { BG };
            if active || hot {
                canvas.fill(button, SURFACE, 10.0 * s);
            }
            let color = if active {
                ACCENT
            } else if hot {
                SECONDARY
            } else {
                MUTED
            };
            let ox = button.X + button.Width / 2.0 - 10.0 * s;
            let oy = button.Y + button.Height / 2.0 - 10.0 * s;
            match tab {
                Tab::Main => {
                    for (px, y1, y2) in [
                        (3.0, 9.5, 10.5),
                        (6.5, 6.5, 13.5),
                        (10.0, 3.5, 16.5),
                        (13.5, 7.0, 13.0),
                        (17.0, 9.5, 10.5),
                    ] {
                        canvas.line(
                            ox + px * s,
                            oy + y1 * s,
                            ox + px * s,
                            oy + y2 * s,
                            color,
                            1.8 * s,
                        );
                    }
                }
                Tab::Audio => {
                    for (line_y, knob_x) in [(6.0, 7.5), (10.0, 12.5), (14.0, 7.0)] {
                        canvas.line(
                            ox + 3.5 * s,
                            oy + line_y * s,
                            ox + 16.5 * s,
                            oy + line_y * s,
                            color,
                            1.6 * s,
                        );
                        canvas.circle(ox + knob_x * s, oy + line_y * s, 2.6 * s, color);
                        canvas.circle(ox + knob_x * s, oy + line_y * s, 1.1 * s, bg);
                    }
                }
                Tab::Lab => {
                    canvas.line(
                        ox + 7.5 * s,
                        oy + 3.5 * s,
                        ox + 12.5 * s,
                        oy + 3.5 * s,
                        color,
                        1.6 * s,
                    );
                    let outline = [
                        (8.3, 3.5),
                        (8.3, 7.9),
                        (4.9, 13.7),
                        (4.8, 14.8),
                        (5.5, 16.0),
                        (6.4, 16.5),
                        (13.6, 16.5),
                        (14.5, 16.0),
                        (15.2, 14.8),
                        (15.1, 13.7),
                        (11.7, 7.9),
                        (11.7, 3.5),
                    ];
                    for pair in outline.windows(2) {
                        canvas.line(
                            ox + pair[0].0 * s,
                            oy + pair[0].1 * s,
                            ox + pair[1].0 * s,
                            oy + pair[1].1 * s,
                            color,
                            1.6 * s,
                        );
                    }
                    canvas.line(
                        ox + 6.6 * s,
                        oy + 12.2 * s,
                        ox + 13.4 * s,
                        oy + 12.2 * s,
                        color,
                        1.5 * s,
                    );
                }
            }
            layout.hit(hit, button);
        }
    }

    /// Lab page: calibration samples.
    fn paint_lab(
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
        let mut y = start_y + 14.0 * s;

        canvas.text(
            "CALIBRATION SAMPLES",
            x,
            y + 1.0 * s,
            w - 60.0 * s,
            16.0 * s,
            fonts.reg(0),
            MUTED,
            StringAlignmentNear,
        );
        let badge_text = "BETA";
        let badge_w = canvas.measure(badge_text, fonts.reg(0)) + 14.0 * s;
        let badge = rect(x + w - badge_w, y, badge_w, 18.0 * s);
        canvas.fill(badge, ACCENT_SOFT, 9.0 * s);
        canvas.text(
            badge_text,
            badge.X,
            badge.Y,
            badge.Width,
            badge.Height,
            fonts.reg(0),
            ACCENT,
            StringAlignmentCenter,
        );
        y += 18.0 * s + 14.0 * s;

        let sections = [
            (
                RecordCategory::Static,
                "Background noise",
                "Ambient room tone, PC fans or AC hum",
                "Background sample",
            ),
            (
                RecordCategory::Unwanted,
                "Unwanted noises",
                "Keyboard clicks, desk bumps or sharp sounds",
                "Unwanted noise",
            ),
            (
                RecordCategory::Keep,
                "Your voice",
                "Speak naturally for 5–10s to help protect your voice",
                "Voice sample",
            ),
        ];
        for (index, (category, title, hint, clip_label)) in sections.iter().enumerate() {
            canvas.text(
                title,
                x,
                y,
                w - 104.0 * s,
                18.0 * s,
                fonts.reg(5),
                INK,
                StringAlignmentNear,
            );
            canvas.text(
                hint,
                x,
                y + 18.0 * s,
                w - 104.0 * s,
                16.0 * s,
                fonts.reg(2),
                MUTED,
                StringAlignmentNear,
            );

            let recording = self.status.recording == Some(*category);
            let label = if recording {
                format!("Stop {}", clock_word(self.handle.recording_seconds()))
            } else {
                "Record".to_string()
            };
            let text_w = canvas.measure(&label, fonts.reg(3));
            let button_w = text_w + 35.0 * s;
            let button = rect(x + w - button_w, y + 3.0 * s, button_w, 28.0 * s);
            let hot = self.hover == Some(Hit::Rec(index));
            let (bg, fg, dot) = if recording {
                (DANGER_SOFT, DANGER, DANGER)
            } else if hot {
                (ACTIVE, INK, DANGER)
            } else {
                (SURFACE, INK, DANGER)
            };
            canvas.fill(button, bg, 14.0 * s);
            canvas.circle(
                button.X + 14.5 * s,
                button.Y + button.Height / 2.0,
                3.5 * s,
                dot,
            );
            canvas.text(
                &label,
                button.X + 24.0 * s,
                button.Y,
                text_w + 2.0 * s,
                button.Height,
                fonts.reg(3),
                fg,
                StringAlignmentNear,
            );
            layout.hit(Hit::Rec(index), button);
            y += 38.0 * s + 10.0 * s;

            let items: Vec<(usize, recorder::ClipEntry)> = self
                .clips
                .iter()
                .enumerate()
                .filter(|(_, clip)| clip.category == *category)
                .map(|(index, clip)| (index, clip.clone()))
                .collect();
            if items.is_empty() {
                canvas.text(
                    "No recordings yet",
                    x,
                    y,
                    w,
                    20.0 * s,
                    fonts.reg(4),
                    MUTED,
                    StringAlignmentNear,
                );
                y += 20.0 * s;
            }
            for (index, clip) in items.iter().rev() {
                let row_h = 34.0 * s;
                let play = rect(x + 4.0 * s, y + 4.0 * s, 26.0 * s, 26.0 * s);
                let playing = self
                    .playing
                    .as_ref()
                    .is_some_and(|(file, _, _)| file == &clip.file);
                let p_hot = self.hover == Some(Hit::PlayClip(*index));
                let (p_bg, p_fg) = if playing {
                    (ACCENT_SOFT, ACCENT)
                } else if p_hot {
                    (ACTIVE, INK)
                } else {
                    (HOVER, SECONDARY)
                };
                let pcx = play.X + 13.0 * s;
                let pcy = play.Y + 13.0 * s;
                canvas.circle(pcx, pcy, 13.0 * s, p_bg);
                if playing {
                    canvas.fill(
                        rect(pcx - 3.5 * s, pcy - 3.5 * s, 7.0 * s, 7.0 * s),
                        p_fg,
                        1.2 * s,
                    );
                } else {
                    canvas.play_icon(pcx + 0.8 * s, pcy, 4.8 * s, p_fg);
                }
                layout.hit(Hit::PlayClip(*index), play);

                let del = rect(x + w - 26.0 * s, y + 4.0 * s, 26.0 * s, 26.0 * s);
                let d_hot = self.hover == Some(Hit::RemoveClip(*index));
                if d_hot {
                    canvas.circle(del.X + 13.0 * s, del.Y + 13.0 * s, 13.0 * s, DANGER_SOFT);
                }
                let d_col = if d_hot { DANGER } else { MUTED };
                let dcx = del.X + 13.0 * s;
                let dcy = del.Y + 13.0 * s;
                let a = 3.4 * s;
                canvas.line(dcx - a, dcy - a, dcx + a, dcy + a, d_col, 1.4 * s);
                canvas.line(dcx - a, dcy + a, dcx + a, dcy - a, d_col, 1.4 * s);
                layout.hit(Hit::RemoveClip(*index), del);

                let meta = clock_word(clip.seconds);
                let meta_w = 42.0 * s;
                canvas.text(
                    &meta,
                    x + w - 42.0 * s - meta_w,
                    y,
                    meta_w,
                    row_h,
                    fonts.reg(2),
                    MUTED,
                    StringAlignmentNear,
                );
                let time = clip_time(&clip.file);
                let name = if time.is_empty() {
                    clip_label.to_string()
                } else {
                    format!("{clip_label} · {time}")
                };
                canvas.text(
                    &name,
                    x + 38.0 * s,
                    y,
                    (w - 38.0 * s - meta_w - 42.0 * s).max(0.0),
                    row_h,
                    fonts.reg(4),
                    INK,
                    StringAlignmentNear,
                );
                y += row_h;
            }
            if index + 1 < sections.len() {
                y += 12.0 * s;
                canvas.line(x, y, x + w, y, HAIRLINE, 1.0 * s);
                y += 1.0 * s + 12.0 * s;
            }
        }

        y += 16.0 * s;
        y
    }

    fn paint_toast(&self, canvas: &Canvas, fonts: &Fonts, width: f32, height: f32, s: f32) {
        let Some(toast) = &self.toast else {
            return;
        };
        let text_w = canvas.measure(&toast.text, fonts.reg(4)) + 28.0 * s;
        let rect = rect(
            (width - text_w) / 2.0,
            height - (NAV_H + 46.0) * s,
            text_w,
            32.0 * s,
        );
        canvas.fill(rect, SURFACE, 10.0 * s);
        canvas.text(
            &toast.text,
            rect.X + 14.0 * s,
            rect.Y,
            rect.Width - 28.0 * s,
            rect.Height,
            fonts.reg(4),
            if toast.error { DANGER } else { INK },
            StringAlignmentCenter,
        );
    }

    fn paint_dropdown(&self, canvas: &Canvas, fonts: &Fonts, s: f32, layout: &mut Layout) {
        let base = self.select_rect;
        let item_h = 28.0 * s;
        let rows = self.input_options.len().max(1);
        let visible = rows.min(7);
        let h = visible as f32 * item_h + 8.0 * s;
        let y = (base.Y + base.Height + 4.0 * s).min((WINDOW_H - NAV_H - 8.0) * s - h);
        let popup = rect(base.X, y, base.Width.max(190.0 * s), h);
        layout.dropdown_rect = popup;
        canvas.fill(popup, SURFACE, 10.0 * s);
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
                canvas.fill(row, ACTIVE, 7.0 * s);
            }
            canvas.text(
                label,
                row.X + 10.0 * s,
                row.Y,
                row.Width - 30.0 * s,
                row.Height,
                fonts.reg(4),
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

    fn paint_switch(&self, canvas: &Canvas, rect: RectF, on: bool) {
        let s = self.scale;
        canvas.fill(
            rect,
            if on { INK } else { TOGGLE_OFF_BG },
            rect.Height / 2.0,
        );
        let knob_r = (rect.Height - 6.0 * s) / 2.0;
        let knob_x = if on {
            rect.X + rect.Width - 3.0 * s - knob_r
        } else {
            rect.X + 3.0 * s + knob_r
        };
        canvas.circle(
            knob_x,
            rect.Y + rect.Height / 2.0,
            knob_r,
            if on { TOGGLE_ON_KNOB } else { TOGGLE_OFF_KNOB },
        );
    }

    /// Full-width borderless segmented control; returns each segment's rect.
    #[allow(clippy::too_many_arguments)]
    fn paint_segmented_full(
        &self,
        canvas: &Canvas,
        fonts: &Fonts,
        x: f32,
        y: f32,
        width: f32,
        s: f32,
        labels: &[&str],
        current: Option<usize>,
        hovered: Option<usize>,
    ) -> Vec<RectF> {
        let pad = 3.0 * s;
        let gap = 2.0 * s;
        let item_h = 32.0 * s;
        let outer = rect(x, y, width, item_h + 2.0 * pad);
        canvas.fill(outer, SURFACE, 10.0 * s);
        let count = labels.len() as f32;
        let item_w = (width - 2.0 * pad - gap * (count - 1.0)) / count;
        let mut items = Vec::with_capacity(labels.len());
        for (index, label) in labels.iter().enumerate() {
            let item = rect(
                x + pad + index as f32 * (item_w + gap),
                y + pad,
                item_w,
                item_h,
            );
            let active = current == Some(index);
            if active {
                canvas.fill(item, ACTIVE, 7.0 * s);
            }
            let color = if active || hovered == Some(index) {
                INK
            } else {
                SECONDARY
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
        }
        items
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

/// Draws one meter row with GDI+ (interactive paint path).
fn paint_meter_bars(
    canvas: &Canvas,
    track_x: f32,
    y: f32,
    track_w: f32,
    s: f32,
    level: f32,
    color: u32,
) {
    let segments = 26;
    let gap = 3.0 * s;
    let seg_w = (track_w - gap * (segments - 1) as f32) / segments as f32;
    let lit = (level.clamp(0.0, 1.0).sqrt() * segments as f32).round() as usize;
    for index in 0..segments {
        let x = track_x + index as f32 * (seg_w + gap);
        let segment = rect(x, y, seg_w, 11.0 * s);
        let bar = if index < lit { color } else { METER_OFF };
        canvas.fill(segment, bar, 2.0 * s);
    }
}

/// Draws one meter row with plain GDI fills into `hdc` (10 fps animation).
unsafe fn meter_tracks(
    hdc: HDC,
    brush: HBRUSH,
    width: i32,
    y: f32,
    s: f32,
    level: f32,
    lit_color: u32,
) {
    unsafe {
        let segments = 26;
        let gap = 3.0 * s;
        let track_w = width as f32;
        let seg_w = (track_w - gap * (segments - 1) as f32) / segments as f32;
        let lit = (level.clamp(0.0, 1.0).sqrt() * segments as f32).round() as usize;
        for index in 0..segments {
            let x = index as f32 * (seg_w + gap);
            let color = if index < lit { lit_color } else { METER_OFF };
            SetDCBrushColor(hdc, colorref(color));
            let segment = RECT {
                left: x.round() as i32,
                top: y.round() as i32,
                right: (x + seg_w).round() as i32,
                bottom: (y + 11.0 * s).round() as i32,
            };
            FillRect(hdc, &segment, brush);
        }
    }
}

/// `18:30` out of `20261215-183001-unwanted.wav`.
fn clip_time(file: &str) -> String {
    match (file.get(9..11), file.get(11..13)) {
        (Some(hour), Some(minute)) => format!("{hour}:{minute}"),
        _ => String::new(),
    }
}

/// `0:06` for clip lengths and the live record button.
fn clock_word(seconds: f32) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Short device name for the main page route line.
fn short_input(label: &str) -> String {
    if let Some((_, rest)) = label.split_once(" (") {
        if let Some(name) = rest.strip_suffix(')') {
            return name.to_string();
        }
    }
    label.to_string()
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
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let mut point = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point);
                let top = (TITLEBAR_H * app.scale) as i32;
                let bottom = ((WINDOW_H - NAV_H) * app.scale) as i32;
                if point.y >= top && point.y <= bottom && app.max_scroll > 0.0 {
                    app.scroll = (app.scroll - delta / 120.0 * 64.0 * app.scale)
                        .clamp(0.0, app.max_scroll);
                    app.repaint_soon();
                    app.update_hover(point.x as f32, point.y as f32);
                }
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
pub fn run(
    audio_enabled: bool,
    start_hidden: bool,
    start_lab: bool,
    start_audio: bool,
) -> Result<(), String> {
    let settings = Settings::load();
    if settings.start_with_windows && !platform::autostart_enabled() {
        let _ = platform::set_autostart(true);
    }
    let mut app = Box::new(Native::new(settings, audio_enabled, start_hidden));
    if start_lab {
        app.tab = Tab::Lab;
        app.refresh_lab();
    } else if start_audio {
        app.tab = Tab::Audio;
    }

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
