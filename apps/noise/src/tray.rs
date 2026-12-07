//! Notification-area icon, menu and off-screen parking.
//!
//! A hidden winit window never answers redraw requests, so "hidden to tray"
//! parks the window at (-30000, -30000) and removes its taskbar tab, exactly
//! like Cam | JD and Phone JD.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use crossbeam_channel::{after, select};

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos,
    ShowWindow, SW_SHOW,
};

use crate::platform;

static UI_CTX: OnceLock<egui::Context> = OnceLock::new();
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
/// Native-shell window that should repaint on wake (0 = egui shell).
static WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHOW_REQUESTED: AtomicBool = AtomicBool::new(false);
static BYPASS_TOGGLED: AtomicBool = AtomicBool::new(false);
static AUTOSTART_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Repainting a hidden window never completes, so wakeups are dropped while
/// parked.
static UI_VISIBLE: AtomicBool = AtomicBool::new(true);

/// Keeps the tray icon alive and exposes the two checkable items.
pub struct Tray {
    /// Owning handle: the icon leaves the notification area when dropped.
    #[allow(dead_code)]
    icon: TrayIcon,
    bypass: CheckMenuItem,
    autostart: CheckMenuItem,
}

pub fn install(bypassed: bool) -> Result<Tray, String> {
    let menu = Menu::new();
    let show = MenuItem::with_id("noisejd.show", "Show Noise JD", true, None);
    let bypass = CheckMenuItem::with_id(
        "noisejd.bypass",
        "Bypass suppression",
        true,
        bypassed,
        None,
    );
    let autostart = CheckMenuItem::with_id(
        "noisejd.autostart",
        "Start with Windows",
        true,
        platform::autostart_enabled(),
        None,
    );
    let separator = PredefinedMenuItem::separator();
    let quit = MenuItem::with_id("noisejd.quit", "Quit", true, None);
    menu.append_items(&[
        &show,
        &bypass,
        &separator,
        &autostart,
        &separator,
        &quit,
    ])
    .map_err(|error| format!("tray menu: {error}"))?;

    let (rgba, width, height) = noisejd_brand::rgba(32);
    let tray_icon = Icon::from_rgba(rgba, width, height)
        .map_err(|error| format!("tray icon: {error}"))?;
    let icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Noise JD")
        .with_icon(tray_icon)
        .with_menu_on_left_click(false)
        .build()
        .map_err(|error| format!("tray icon: {error}"))?;

    Ok(Tray {
        icon,
        bypass,
        autostart,
    })
}

impl Tray {
    /// Reflects the suppression switch (bypass) in the menu.
    pub fn set_bypass_checked(&self, bypassed: bool) {
        self.bypass.set_checked(bypassed);
    }

    /// Reflects the HKCU Run entry in the menu.
    pub fn set_autostart_checked(&self, enabled: bool) {
        self.autostart.set_checked(enabled);
    }
}

pub fn bind(ctx: &egui::Context) {
    let _ = UI_CTX.set(ctx.clone());
}

pub fn set_hwnd(hwnd: isize) {
    MAIN_HWND.store(hwnd, Ordering::Relaxed);
}

pub fn take_quit() -> bool {
    QUIT_REQUESTED.swap(false, Ordering::Relaxed)
}

pub fn take_show() -> bool {
    SHOW_REQUESTED.swap(false, Ordering::Relaxed)
}

pub fn take_bypass_toggled() -> bool {
    BYPASS_TOGGLED.swap(false, Ordering::Relaxed)
}

pub fn take_autostart_requested() -> bool {
    AUTOSTART_REQUESTED.swap(false, Ordering::Relaxed)
}

pub fn set_visible(visible: bool) {
    UI_VISIBLE.store(visible, Ordering::Relaxed);
}

pub fn is_visible() -> bool {
    UI_VISIBLE.load(Ordering::Relaxed)
}

fn wake() {
    if !is_visible() {
        return;
    }
    let native = WAKE_HWND.load(Ordering::Relaxed);
    if native != 0 {
        unsafe {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
            const WM_WAKE: u32 = 0x8000 + 1;
            let _ = PostMessageW(
                Some(HWND(native as *mut core::ffi::c_void)),
                WM_WAKE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        return;
    }
    if let Some(ctx) = UI_CTX.get() {
        ctx.request_repaint();
    }
}

pub fn set_wake_hwnd(hwnd: isize) {
    WAKE_HWND.store(hwnd, Ordering::Relaxed);
}

/// Window position remembered while parked.
static SAVED_POS: Mutex<Option<(i32, i32)>> = Mutex::new(None);

fn park_offscreen(show: bool) {
    let raw = MAIN_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        if show {
            let saved = SAVED_POS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((x, y)) = saved {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        } else {
            let mut saved = SAVED_POS.lock().unwrap_or_else(PoisonError::into_inner);
            if saved.is_none() {
                let mut rect = RECT::default();
                if GetWindowRect(hwnd, &mut rect).is_ok() {
                    *saved = Some((rect.left, rect.top));
                }
            }
            drop(saved);
            let _ = SetWindowPos(
                hwnd,
                None,
                -30000,
                -30000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if let Ok(list) =
            CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
        {
            let _ = list.HrInit();
            let _ = if show {
                list.AddTab(hwnd)
            } else {
                list.DeleteTab(hwnd)
            };
        }
    }
}

pub fn park() {
    park_offscreen(false);
}

pub fn unpark() {
    park_offscreen(true);
}

pub fn request_show() {
    SHOW_REQUESTED.store(true, Ordering::Relaxed);
    UI_VISIBLE.store(true, Ordering::Relaxed);
    let raw = MAIN_HWND.load(Ordering::Relaxed);
    if raw != 0 {
        unsafe {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
    }
    wake();
}

/// One inbox thread for menu clicks, tray-icon clicks and the second-instance
/// wake event. Blocking `select!` keeps it wake-free until something happens;
/// the slow fallback branch polls the Win32 event.
pub fn spawn_listener() {
    let _ = std::thread::Builder::new()
        .name("noisejd-inbox".into())
        .spawn(|| {
            let menu = MenuEvent::receiver();
            let icons = TrayIconEvent::receiver();
            loop {
                select! {
                    recv(menu) -> event => {
                        if let Ok(event) = event {
                            handle_menu(event.id.as_ref());
                        }
                    },
                    recv(icons) -> event => {
                        if let Ok(event) = event {
                            handle_icon(event);
                        }
                    },
                    recv(after(Duration::from_millis(250))) -> _ => {
                        if take_show_event() {
                            request_show();
                        }
                    },
                }
            }
        });
}

fn handle_menu(id: &str) {
    match id {
        "noisejd.show" => request_show(),
        "noisejd.bypass" => {
            BYPASS_TOGGLED.store(true, Ordering::Relaxed);
            wake();
        }
        "noisejd.autostart" => {
            let enabled = platform::autostart_enabled();
            let _ = platform::set_autostart(!enabled);
            AUTOSTART_REQUESTED.store(true, Ordering::Relaxed);
            wake();
        }
        "noisejd.quit" => {
            QUIT_REQUESTED.store(true, Ordering::Relaxed);
            request_show();
        }
        _ => {}
    }
}

fn handle_icon(event: TrayIconEvent) {
    match event {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => request_show(),
        _ => {}
    }
}

const SHOW_EVENT: &str = "Local\\NoiseJD.show.v1";

static SHOW_EVENT_HANDLE: AtomicIsize = AtomicIsize::new(0);

/// Primary instance: create the event another launch signals. The wait runs
/// on the shared inbox thread.
pub fn start_show_listener() {
    use windows::Win32::System::Threading::CreateEventW;
    use windows::core::HSTRING;

    if SHOW_EVENT_HANDLE.load(Ordering::Relaxed) != 0 {
        return;
    }
    if let Ok(event) = unsafe { CreateEventW(None, false, false, &HSTRING::from(SHOW_EVENT)) } {
        // The handle stays open for the process lifetime.
        SHOW_EVENT_HANDLE.store(event.0 as isize, Ordering::Relaxed);
    }
}

fn take_show_event() -> bool {
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::WaitForSingleObject;

    let raw = SHOW_EVENT_HANDLE.load(Ordering::Relaxed);
    raw != 0
        && unsafe {
            WaitForSingleObject(HANDLE(raw as *mut core::ffi::c_void), 0) == WAIT_OBJECT_0
        }
}

/// Secondary instance: ask the running instance to show its window.
pub fn signal_show() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};
    use windows::core::HSTRING;

    let name = HSTRING::from(SHOW_EVENT);
    if let Ok(event) = unsafe { CreateEventW(None, false, false, &name) } {
        unsafe {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}