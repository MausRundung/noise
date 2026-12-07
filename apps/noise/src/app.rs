//! Application state, chrome and the single-window control surface.
//!
//! The layout mirrors Light Host's control model (suppression on/off, device
//! selection, buffer size, test tone, tray icon colour) in this family's
//! visual language: one flat surface, no tabs, one switch for the thing that
//! matters.

use std::time::{Duration, Instant};

use egui::{Align, FontFamily, FontId, Layout, Margin, Rect, Sense, Stroke, pos2, vec2};
use noisejd_audio::{AudioHandle, Cleanup, StartConfig, Status};
use noisejd_core::{APP_NAME, Settings};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::brand;
use crate::platform;
use crate::theme::{self, Icon};
use crate::tray;

/// Fixed window width in points.
pub const WINDOW_WIDTH: f32 = 440.0;
/// Fixed window height in points.
pub const WINDOW_HEIGHT: f32 = 690.0;

const SYSTEM_DEFAULT: &str = "System default";
const BUFFER_CHOICES: [(u32, &str); 3] = [(240, "5 ms"), (480, "10 ms"), (960, "20 ms")];
const CLEANUP_CHOICES: [(Cleanup, &str); 3] = [
    (Cleanup::Light, "Light"),
    (Cleanup::Standard, "Standard"),
    (Cleanup::Strong, "Strong"),
];

struct Toast {
    text: String,
    error: bool,
    created: Instant,
}

#[derive(Clone, Copy)]
struct DragOrigin {
    pointer: egui::Pos2,
    window: egui::Pos2,
    started: Instant,
    manual: bool,
}

/// The main window's state.
pub struct NoiseApp {
    settings: Settings,
    handle: AudioHandle,
    status: Status,
    status_rev: u64,
    input_options: Vec<String>,
    mic_full: String,
    mic_short: String,
    input_label: String,
    last_error: Option<String>,
    toast: Option<Toast>,
    autostart_on: bool,
    dirty: bool,
    last_save: Instant,
    hidden: bool,
    pub start_hidden: bool,
    boot_park: u8,
    quit_now: bool,
    chrome_stripped: bool,
    main_hwnd: isize,
    tray: Option<tray::Tray>,
}

impl NoiseApp {
    /// Builds the app, installs the theme and starts the audio engine.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings: Settings,
        audio_enabled: bool,
    ) -> Self {
        theme::install(&cc.egui_ctx);
        tray::bind(&cc.egui_ctx);

        let start = StartConfig {
            input: settings.input_device.clone(),
            output: None,
            buffer_samples: settings.buffer_samples,
        };
        let handle = AudioHandle::spawn(start, settings.bypass, settings.cleanup, audio_enabled);

        let mut app = Self {
            input_label: label_for(settings.input_device.as_deref()),
            autostart_on: platform::autostart_enabled(),
            settings,
            handle,
            status: Status::default(),
            status_rev: u64::MAX,
            input_options: vec![SYSTEM_DEFAULT.to_string()],
            mic_full: "CABLE Output (VB-Audio Virtual Cable)".to_string(),
            mic_short: "CABLE Output".to_string(),
            last_error: None,
            toast: None,
            dirty: false,
            last_save: Instant::now(),
            hidden: false,
            start_hidden: false,
            boot_park: 0,
            quit_now: false,
            chrome_stripped: false,
            main_hwnd: 0,
            tray: None,
        };
        if std::env::args().skip(1).any(|arg| arg == "--tone") {
            app.handle.test_tone();
        }
        app
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            created: Instant::now(),
        });
    }

    fn set_bypass(&mut self, bypass: bool) {
        self.settings.bypass = bypass;
        self.handle.set_bypass(bypass);
        if let Some(tray) = &self.tray {
            tray.set_bypass_checked(bypass);
        }
        self.dirty = true;
    }

    fn set_cleanup(&mut self, cleanup: Cleanup) {
        if self.settings.cleanup == cleanup {
            return;
        }
        self.settings.cleanup = cleanup;
        self.handle.set_cleanup(cleanup);
        self.dirty = true;
    }

    fn set_autostart(&mut self, enabled: bool) {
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

    fn apply_audio(&mut self) {
        self.dirty = true;
        self.handle.start(StartConfig {
            input: self.settings.input_device.clone(),
            output: None,
            buffer_samples: self.settings.buffer_samples,
        });
    }

    /// Rebuilds the device labels shown by the UI. Only called when the audio
    /// status actually changed, so steady-state repaints allocate nothing.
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
        self.mic_short = mic
            .split(" (")
            .next()
            .unwrap_or("CABLE Output")
            .to_string();
        self.mic_full = mic;
        self.input_options = options;
    }

    fn poll_audio(&mut self) {
        let rev = self.handle.status_rev();
        if rev == self.status_rev {
            return;
        }
        self.status_rev = rev;
        self.status = self.handle.status();
        self.rebuild_labels();
        if let Some(error) = self.status.error.clone() {
            if self.last_error.as_deref() != Some(error.as_str()) {
                self.toast(error.clone(), true);
                self.last_error = Some(error);
            }
        } else {
            self.last_error = None;
        }
    }

    fn begin_hide(&mut self, ctx: &egui::Context) {
        if self.hidden {
            return;
        }
        self.capture_position(ctx);
        let _ = self.settings.save();
        self.dirty = false;
        self.hidden = true;
        self.boot_park = 0;
        tray::set_visible(false);
        tray::park();
    }

    fn reveal(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        self.start_hidden = false;
        self.boot_park = 0;
        tray::unpark();
        for command in [
            egui::ViewportCommand::Minimized(false),
            egui::ViewportCommand::Visible(true),
            egui::ViewportCommand::Focus,
        ] {
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, command);
        }
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    fn capture_position(&mut self, ctx: &egui::Context) {
        let Some(rect) = ctx.input(|input| input.viewport().outer_rect) else {
            return;
        };
        if self.hidden || rect.min.x < -10_000.0 {
            return;
        }
        let position = [rect.min.x.round(), rect.min.y.round()];
        let changed = self
            .settings
            .window_pos
            .map(|old| (old[0] - position[0]).abs() > 2.0 || (old[1] - position[1]).abs() > 2.0)
            .unwrap_or(true);
        if changed {
            self.settings.window_pos = Some(position);
            self.dirty = true;
        }
    }

    fn persist(&mut self, ctx: &egui::Context) {
        self.capture_position(ctx);
        if self.dirty && self.last_save.elapsed() >= Duration::from_millis(500) {
            self.last_save = Instant::now();
            self.dirty = false;
            if let Err(error) = self.settings.save() {
                self.toast(format!("Could not save settings: {error}"), true);
            }
        }
    }

    fn titlebar(&mut self, ctx: &egui::Context) {
        let mut hide = false;
        egui::TopBottomPanel::top("titlebar")
            .exact_height(44.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(10, 7)),
            )
            .show(ctx, |ui| {
                let bar = ui.max_rect().expand2(vec2(10.0, 7.0));
                let drag = ui.interact(bar, egui::Id::new("titlebar-drag"), Sense::click_and_drag());
                if drag.drag_started_by(egui::PointerButton::Primary) && !titlebar_drag(ctx, &drag) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                ui.horizontal_centered(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                    brand::paint_logo(ui, rect);
                    ui.add_space(9.0);
                    ui.label(egui::RichText::new(APP_NAME).font(theme::bold(13.5)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::window_button(ui, Icon::Close, true).clicked() {
                            hide = true;
                        }
                        if theme::window_button(ui, Icon::Minimize, false).clicked() {
                            hide = true;
                        }
                    });
                });
            });
        if hide {
            if self.tray.is_some() {
                self.begin_hide(ctx);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn status_card(&mut self, ui: &mut egui::Ui) {
        let bypassed = self.settings.bypass;
        let running = self.status.running;
        let error = self.status.error.clone();
        let input_level = self.handle.input_level();
        let output_level = self.handle.output_level();
        let mut enabled = !bypassed;
        let mut toggled = false;
        let mut choice = None;

        egui::Frame::new()
            .fill(theme::SURFACE)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .corner_radius(egui::CornerRadius::same(theme::RADIUS_M))
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    theme::section_label(ui, "Noise suppression");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        toggled = theme::switch(ui, &mut enabled).clicked();
                    });
                });
                ui.add_space(8.0);

                let (dot, title) = if !running {
                    (theme::MUTED, "Audio off")
                } else if bypassed {
                    (theme::AMBER, "Bypassed")
                } else {
                    (theme::GREEN, "Suppressing noise")
                };
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.0, dot);
                    ui.add_space(1.0);
                    ui.label(egui::RichText::new(title).font(theme::bold(20.0)));
                });

                let detail = if !running {
                    "Choose your microphone below.".to_string()
                } else if bypassed {
                    "The microphone passes through untouched.".to_string()
                } else {
                    format!(
                        "DeepFilterNet3 · 48 kHz · {:.0} ms → {}",
                        self.settings.buffer_ms(),
                        self.mic_short
                    )
                };
                ui.label(egui::RichText::new(detail).size(11.5).color(theme::MUTED));

                if let Some(error) = &error {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(error).size(11.0).color(theme::RED));
                }

                ui.add_space(10.0);
                let current = CLEANUP_CHOICES
                    .iter()
                    .position(|(level, _)| *level == self.settings.cleanup)
                    .unwrap_or(1);
                let labels: Vec<&str> = CLEANUP_CHOICES.iter().map(|(_, label)| *label).collect();
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Cleanup")
                            .size(11.5)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(index) = theme::segmented(ui, &labels, current) {
                            choice = Some(CLEANUP_CHOICES[index].0);
                        }
                    });
                });

                ui.add_space(12.0);
                meter(ui, "Mic", input_level);
                ui.add_space(6.0);
                meter(ui, "Out", output_level);
            });

        if let Some(cleanup) = choice {
            self.set_cleanup(cleanup);
        }
        if toggled {
            self.set_bypass(!enabled);
        }
    }

    fn audio_section(&mut self, ui: &mut egui::Ui) {
        theme::section_label(ui, "Audio");
        ui.add_space(6.0);

        let mut input_changed = false;
        ui.horizontal(|ui| {
            field_label(ui, "Input");
            let width = ui.available_width();
            input_changed = theme::select(
                ui,
                "input-device",
                &mut self.input_label,
                &self.input_options,
                Some(width),
                32.0,
            );
        });
        if input_changed {
            self.settings.input_device = selection(&self.input_label);
            self.apply_audio();
        }

        let mut copied = false;
        ui.horizontal(|ui| {
            field_label(ui, "Virtual mic");
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&self.mic_full).size(12.0).color(theme::INK),
                )
                .truncate(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                copied = theme::text_button(ui, "Copy").clicked();
            });
        });
        if copied {
            ui.ctx().copy_text(self.mic_full.clone());
            self.toast("Virtual microphone name copied", false);
        }
        ui.horizontal(|ui| {
            ui.add_space(64.0);
            ui.label(
                egui::RichText::new("Select this as the microphone in Discord, OBS or Windows.")
                    .size(10.5)
                    .color(theme::MUTED),
            );
        });

        let mut buffer_choice = None;
        ui.horizontal(|ui| {
            field_label(ui, "Buffer");
            let current = BUFFER_CHOICES
                .iter()
                .position(|(samples, _)| *samples == self.settings.buffer_samples)
                .unwrap_or(1);
            let labels: Vec<&str> = BUFFER_CHOICES.iter().map(|(_, label)| *label).collect();
            if let Some(index) = theme::segmented(ui, &labels, current) {
                buffer_choice = Some(BUFFER_CHOICES[index].0);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(egui::RichText::new("48 kHz").size(11.0).color(theme::MUTED));
            });
        });
        if let Some(samples) = buffer_choice {
            self.settings.buffer_samples = samples;
            self.apply_audio();
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if theme::text_button(ui, "Rescan devices").clicked() {
                self.handle.refresh_devices();
                self.apply_audio();
                self.toast("Rescanning audio devices", false);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::secondary_button(ui, "Test tone").clicked() {
                    self.handle.test_tone();
                }
            });
        });
    }

    fn options_section(&mut self, ui: &mut egui::Ui) {
        theme::section_label(ui, "Options");
        ui.add_space(4.0);

        let mut autostart = self.autostart_on;
        if theme::switch_row(ui, "Start with Windows", &mut autostart).clicked() {
            self.set_autostart(autostart);
        }
    }

    fn footer(&self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        theme::divider(ui);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("DeepFilterNet3 model · Rikorose")
                    .size(10.0)
                    .color(theme::MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .size(10.0)
                        .color(theme::MUTED),
                );
            });
        });
    }

    fn draw_toast(&mut self, ctx: &egui::Context) {
        let expired = self
            .toast
            .as_ref()
            .map(|toast| toast.created.elapsed() > Duration::from_secs(4))
            .unwrap_or(false);
        if expired {
            self.toast = None;
        }
        let Some(toast) = &self.toast else {
            return;
        };
        egui::Area::new(egui::Id::new("toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -14.0])
            .interactable(false)
            .show(ctx, |ui| {
                theme::popover_frame().show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(&toast.text)
                            .size(11.5)
                            .color(if toast.error { theme::RED } else { theme::INK }),
                    );
                });
            });
        ctx.request_repaint_after(Duration::from_millis(100));
    }
}

impl Drop for NoiseApp {
    fn drop(&mut self) {
        let _ = self.settings.save();
    }
}

impl eframe::App for NoiseApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let Ok(handle) = frame.window_handle() {
            if let RawWindowHandle::Win32(window) = handle.as_raw() {
                let hwnd = window.hwnd.get() as isize;
                if !self.chrome_stripped {
                    platform::strip_window_decorations(hwnd);
                    self.chrome_stripped = true;
                }
                if self.main_hwnd != hwnd {
                    self.main_hwnd = hwnd;
                    tray::set_hwnd(hwnd);
                }
                if self.tray.is_none() {
                    match tray::install(self.settings.bypass) {
                        Ok(tray) => {
                            tray::spawn_listener();
                            self.tray = Some(tray);
                        }
                        Err(error) => eprintln!("[tray] {error}"),
                    }
                    if self.start_hidden && self.tray.is_some() {
                        self.hidden = true;
                        self.boot_park = 2;
                        tray::set_visible(false);
                    }
                }
            }
        }

        if self.tray.is_some() && tray::take_autostart_requested() {
            self.autostart_on = platform::autostart_enabled();
            self.settings.start_with_windows = self.autostart_on;
            if let Some(tray) = &self.tray {
                tray.set_autostart_checked(self.autostart_on);
            }
            self.dirty = true;
        }
        if tray::take_quit() {
            self.quit_now = true;
            self.capture_position(ctx);
            let _ = self.settings.save();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if !self.quit_now && tray::take_show() {
            self.reveal(ctx);
        }
        if !self.quit_now && tray::take_bypass_toggled() {
            self.set_bypass(!self.settings.bypass);
        }

        // eframe re-shows the window after its first painted frame, so a hidden
        // start parks it twice; the second pass also drops the taskbar tab.
        if self.hidden && self.boot_park > 0 {
            self.boot_park -= 1;
            tray::park();
            if self.boot_park > 0 {
                ctx.request_repaint();
            }
        }
        if ctx.input(|input| input.viewport().close_requested())
            && !self.quit_now
            && self.tray.is_some()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.begin_hide(ctx);
        }

        self.poll_audio();
        self.titlebar(ctx);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .inner_margin(Margin {
                                left: 20,
                                right: 20,
                                top: 14,
                                bottom: 16,
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                self.status_card(ui);
                                ui.add_space(12.0);
                                self.audio_section(ui);
                                ui.add_space(12.0);
                                self.options_section(ui);
                                ui.add_space(12.0);
                                self.footer(ui);
                            });
                    });
            });
        self.draw_toast(ctx);
        self.persist(ctx);

        let on_screen = !self.hidden
            && !ctx.input(|input| input.viewport().minimized.unwrap_or(false));
        tray::set_visible(on_screen);
        if on_screen {
            // Smooth meters only while the window is being looked at (focused
            // or hovered); otherwise repaint at 2 Hz, and back off further
            // when the window is fully occluded. Input events still repaint
            // immediately.
            let busy = self.toast.is_some()
                || self.status.running
                || self.handle.input_level() > 0.001
                || self.handle.output_level() > 0.001;
            let (focused, hovered) = ctx.input(|input| {
                (
                    input.viewport().focused.unwrap_or(false),
                    input.pointer.hover_pos().is_some(),
                )
            });
            let interval = if busy && (focused || hovered) {
                100
            } else {
                500
            };
            ctx.request_repaint_after(Duration::from_millis(interval));
        }
    }
}

fn label_for(device: Option<&str>) -> String {
    device.unwrap_or(SYSTEM_DEFAULT).to_string()
}

fn selection(label: &str) -> Option<String> {
    if label == SYSTEM_DEFAULT || label.trim().is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.allocate_ui_with_layout(
        vec2(64.0, 32.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_width(64.0);
            ui.label(egui::RichText::new(text).size(11.5).color(theme::MUTED));
        },
    );
}

/// 26-segment level meter with a 28 pt label column.
fn meter(ui: &mut egui::Ui, label: &str, level: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 10.0), Sense::hover());
    let painter = ui.painter();
    painter.text(
        pos2(rect.left(), rect.center().y),
        egui::Align2::LEFT_CENTER,
        label.to_uppercase(),
        FontId::new(9.0, FontFamily::Proportional),
        theme::MUTED,
    );
    let segments = 26;
    let gap = 2.0;
    let track = Rect::from_min_max(
        pos2(rect.left() + 32.0, rect.top() + 2.0),
        rect.right_bottom(),
    );
    let width = (track.width() - gap * (segments - 1) as f32) / segments as f32;
    let lit = (level.clamp(0.0, 1.0).sqrt() * segments as f32).round() as usize;
    for index in 0..segments {
        let x = track.left() + index as f32 * (width + gap);
        let segment = Rect::from_min_size(pos2(x, track.top()), vec2(width, track.height()));
        let color = if index < lit {
            if index >= segments - 4 {
                theme::AMBER
            } else {
                theme::GREEN
            }
        } else {
            theme::SURFACE_HI
        };
        painter.rect_filled(segment, egui::CornerRadius::same(1), color);
    }
}

/// Moves the window while the title bar is held. `StartDrag` is the normal
/// path; winit silently skips it when it thinks the window lacks focus, so
/// after a short grace period the window is moved directly.
fn titlebar_drag(ctx: &egui::Context, drag: &egui::Response) -> bool {
    let id = egui::Id::new("titlebar-drag-origin");
    if !drag.is_pointer_button_down_on() {
        ctx.data_mut(|data| data.remove::<DragOrigin>(id));
        return false;
    }
    let (Some(pointer), Some(outer)) = (
        ctx.input(|input| input.pointer.interact_pos()),
        ctx.input(|input| input.viewport().outer_rect),
    ) else {
        return false;
    };
    let global = outer.min + pointer.to_vec2();
    let now = Instant::now();
    let mut origin = ctx
        .data(|data| data.get_temp::<DragOrigin>(id))
        .unwrap_or(DragOrigin {
            pointer: global,
            window: outer.min,
            started: now,
            manual: false,
        });
    if !origin.manual
        && now.saturating_duration_since(origin.started) >= Duration::from_millis(180)
        && outer.min.distance(origin.window) < 1.0
    {
        origin.manual = true;
    }
    if origin.manual {
        let target = origin.window + (global - origin.pointer);
        if target.distance(outer.min) > 0.25 {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target));
        }
    }
    ctx.data_mut(|data| data.insert_temp(id, origin));
    origin.manual
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_default_maps_to_none() {
        assert_eq!(selection(SYSTEM_DEFAULT), None);
        assert_eq!(selection(""), None);
        assert_eq!(
            selection("CABLE Input (VB-Audio Virtual Cable)"),
            Some("CABLE Input (VB-Audio Virtual Cable)".to_string())
        );
    }

    #[test]
    fn labels_show_system_default() {
        assert_eq!(label_for(None), SYSTEM_DEFAULT);
        assert_eq!(label_for(Some("Mic")), "Mic");
    }
}