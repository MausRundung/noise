//! Visual language: neutral zinc palette, Segoe UI text, Phosphor icons.
//!
//! Shared with Cam | JD and Phone JD: same colours, spacing, radii and type
//! scale, so the three apps read as one family.

use std::sync::Arc;

use egui::{
    Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Rect, Response,
    Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2, pos2, vec2,
};

/// Page background, almost black.
pub const BG: Color32 = Color32::from_rgb(0x0A, 0x0A, 0x0B);
/// Default panel/card fill.
pub const SURFACE: Color32 = Color32::from_rgb(0x14, 0x14, 0x16);
/// Raised fill for hovered rows, chips and inputs.
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x20);
/// Hairline borders and dividers.
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x2F);
/// Primary text colour.
pub const INK: Color32 = Color32::from_rgb(0xF4, 0xF4, 0xF5);
/// Secondary text and icons.
pub const MUTED: Color32 = Color32::from_rgb(0xA1, 0xA1, 0xAA);
/// Selected/active fill.
pub const ACCENT: Color32 = Color32::from_rgb(0xE4, 0xE4, 0xE7);
/// Recessed input/meter background.
pub const FIELD: Color32 = Color32::from_rgb(0x0F, 0x0F, 0x11);
/// Live/suppressed state.
pub const GREEN: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);
/// Errors.
pub const RED: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
/// Bypass/warning state.
pub const AMBER: Color32 = Color32::from_rgb(0xFB, 0xBF, 0x24);

// Corner radii.
/// 6 pt radius: buttons, chips, inputs.
pub const RADIUS_S: u8 = 6;
/// 10 pt radius: cards, popovers.
pub const RADIUS_M: u8 = 10;

/// Loads Segoe UI and the Phosphor icon font and applies the dark style.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts
            .font_data
            .insert("segoe".to_owned(), Arc::new(FontData::from_owned(bytes)));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, "segoe".to_owned());
        }
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\seguisb.ttf")
        .or_else(|_| std::fs::read(r"C:\Windows\Fonts\segoeuib.ttf"))
    {
        fonts.font_data.insert(
            "segoe-bold".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        fonts.families.insert(
            FontFamily::Name("bold".into()),
            vec!["segoe-bold".to_owned(), "segoe".to_owned()],
        );
    }
    fonts.font_data.insert(
        "phosphor".to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/icons/Phosphor.ttf"
        ))),
    );
    fonts.families.insert(
        FontFamily::Name("ph".into()),
        vec!["phosphor".to_owned()],
    );
    ctx.set_fonts(fonts);

    let mut style = (*ctx.style()).clone();
    let visuals = &mut style.visuals;
    visuals.dark_mode = true;
    visuals.panel_fill = BG;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = FIELD;
    visuals.faint_bg_color = SURFACE;
    visuals.override_text_color = Some(INK);
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.22);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.noninteractive.bg_fill = SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(RADIUS_S);
    visuals.widgets.inactive.bg_fill = SURFACE_HI;
    visuals.widgets.inactive.weak_bg_fill = SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(RADIUS_S);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x27, 0x27, 0x2C);
    visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x3F, 0x3F, 0x46));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(RADIUS_S);
    visuals.widgets.active.bg_fill = Color32::from_rgb(0x2E, 0x2E, 0x33);
    visuals.widgets.active.weak_bg_fill = visuals.widgets.active.bg_fill;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x52, 0x52, 0x5B));
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, INK);
    visuals.widgets.active.corner_radius = CornerRadius::same(RADIUS_S);
    visuals.widgets.open.bg_fill = SURFACE_HI;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.open.corner_radius = CornerRadius::same(RADIUS_S);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(120),
    };

    style.spacing.item_spacing = vec2(8.0, 8.0);
    style.spacing.button_padding = vec2(12.0, 6.0);
    style.spacing.interact_size.y = 30.0;
    style.spacing.combo_width = 260.0;

    let bold = FontFamily::Name("bold".into());
    style.text_styles = [
        (TextStyle::Heading, FontId::new(21.0, bold.clone())),
        (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(12.5, FontFamily::Proportional)),
        (TextStyle::Small, FontId::new(11.0, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
    ]
    .into();
    ctx.set_style(style);
}

/// Semibold font id at `size` points.
pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

/// Floating surface for menus and toasts.
pub fn popover_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(RADIUS_M))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .shadow(egui::epaint::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(110),
        })
}

/// Uppercase, letter-spaced 9.5 pt caption above a settings group.
pub fn section_label(ui: &mut Ui, text: &str) {
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .size(9.5)
            .color(MUTED)
            .extra_letter_spacing(1.2),
    );
}

/// Full-width 1 pt horizontal rule.
pub fn divider(ui: &mut Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0_f32, BORDER),
    );
}

/// Painted vector icons.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    /// Title-bar minimise.
    Minimize,
    /// Title-bar close.
    Close,
}

impl Icon {
    fn glyph(self) -> u32 {
        match self {
            Icon::Minimize => 0xe32a,
            Icon::Close => 0xe4f6,
        }
    }
}

/// Paints the solid Phosphor glyph centred in `rect`.
pub fn paint_icon(painter: &egui::Painter, rect: egui::Rect, icon: Icon, color: Color32) {
    if let Some(glyph) = char::from_u32(icon.glyph()) {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            glyph,
            FontId::new(
                rect.width().min(rect.height()) * 0.96,
                FontFamily::Name("ph".into()),
            ),
            color,
        );
    }
}

/// Flat, square title-bar button.
pub fn window_button(ui: &mut Ui, icon: Icon, danger: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(38.0, 26.0), Sense::click());
    let hovered = response.hovered();
    if hovered {
        let fill = if danger {
            RED.gamma_multiply(0.85)
        } else {
            Color32::from_white_alpha(16)
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), fill);
    }
    let color = if hovered {
        if danger {
            Color32::from_rgb(0x18, 0x05, 0x05)
        } else {
            INK
        }
    } else {
        MUTED
    };
    paint_icon(
        ui.painter(),
        egui::Rect::from_center_size(rect.center(), Vec2::splat(13.0)),
        icon,
        color,
    );
    response
}

fn button_galley(ui: &Ui, label: &str, color: Color32) -> Arc<egui::Galley> {
    ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::new(12.5, FontFamily::Proportional),
        color,
    )
}

/// Outlined secondary button.
pub fn secondary_button(ui: &mut Ui, label: &str) -> Response {
    let galley = button_galley(ui, label, INK);
    let size = vec2(galley.size().x + 22.0, 30.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(RADIUS_S),
        if hovered { SURFACE_HI } else { Color32::TRANSPARENT },
        Stroke::new(1.0_f32, BORDER),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        INK,
    );
    response
}

/// Borderless muted text button (refresh, links).
pub fn text_button(ui: &mut Ui, label: &str) -> Response {
    let galley = button_galley(ui, label, MUTED);
    let size = vec2(galley.size().x + 12.0, 26.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(RADIUS_S), SURFACE_HI);
    }
    ui.painter().galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        if hovered { INK } else { MUTED },
    );
    response
}

/// shadcn-style switch.
pub fn switch(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(34.0, 19.0), Sense::click());
    if response.clicked() {
        *on = !*on;
    }
    let painter = ui.painter();
    let track = if *on { INK } else { SURFACE_HI };
    painter.rect(
        rect,
        CornerRadius::same(10),
        track,
        Stroke::new(1.0_f32, if *on { INK } else { BORDER }),
        StrokeKind::Inside,
    );
    let knob_x = if *on {
        rect.right() - 9.5
    } else {
        rect.left() + 9.5
    };
    painter.circle_filled(pos2(knob_x, rect.center().y), 7.0, if *on { BG } else { MUTED });
    response
}

/// Label + switch row.
pub fn switch_row(ui: &mut Ui, label: &str, on: &mut bool) -> Response {
    let mut response = None;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).size(12.5));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            response = Some(switch(ui, on));
        });
    });
    response.unwrap_or_else(|| ui.allocate_response(Vec2::ZERO, Sense::hover()))
}

/// Segmented control; returns the clicked index.
pub fn segmented(ui: &mut Ui, options: &[&str], current: usize) -> Option<usize> {
    let mut widths = Vec::with_capacity(options.len());
    for option in options {
        let galley = ui.painter().layout_no_wrap(
            (*option).to_owned(),
            FontId::new(11.5, FontFamily::Proportional),
            INK,
        );
        widths.push(galley.size().x + 20.0);
    }
    let height = 26.0;
    let total: f32 = widths.iter().sum::<f32>() + 4.0;
    let (rect, _) = ui.allocate_exact_size(vec2(total, height), Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(RADIUS_S),
        FIELD,
        Stroke::new(1.0_f32, BORDER),
        StrokeKind::Inside,
    );
    let mut x = rect.left() + 2.0;
    let mut clicked = None;
    for (index, option) in options.iter().enumerate() {
        let item = egui::Rect::from_min_size(
            pos2(x, rect.top() + 2.0),
            vec2(widths[index], height - 4.0),
        );
        let response = ui.interact(item, ui.id().with(("seg", index)), Sense::click());
        if response.clicked() {
            clicked = Some(index);
        }
        if index == current {
            painter.rect_filled(item, CornerRadius::same(4), SURFACE_HI);
        }
        painter.text(
            item.center(),
            Align2::CENTER_CENTER,
            *option,
            FontId::new(11.5, FontFamily::Proportional),
            if index == current {
                INK
            } else if response.hovered() {
                INK
            } else {
                MUTED
            },
        );
        x += widths[index];
    }
    clicked
}

/// Select field drawn like an input; clicking opens a searchable popover.
/// Returns true when `selected` changed.
pub fn select(
    ui: &mut Ui,
    id: &str,
    selected: &mut String,
    options: &[String],
    width: Option<f32>,
    height: f32,
) -> bool {
    let width = width.unwrap_or_else(|| ui.available_width());
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), SURFACE_HI);
    let text_rect = Rect::from_min_max(
        pos2(rect.left() + 10.0, rect.top()),
        pos2((rect.right() - 24.0).max(rect.left() + 10.0), rect.bottom()),
    );
    let (text, color) = if selected.is_empty() {
        ("Select…".to_string(), MUTED)
    } else {
        (selected.clone(), INK)
    };
    let text_painter = painter.with_clip_rect(text_rect);
    let galley = text_painter.layout(
        text,
        FontId::new(12.5, FontFamily::Proportional),
        color,
        text_rect.width(),
    );
    text_painter.galley(
        pos2(text_rect.left(), rect.center().y - galley.size().y * 0.5),
        galley,
        color,
    );
    let caret = rect.right_center() + vec2(-14.0, 0.0);
    painter.add(egui::Shape::convex_polygon(
        vec![
            caret + vec2(-4.0, -2.0),
            caret + vec2(4.0, -2.0),
            caret + vec2(0.0, 3.0),
        ],
        if response.hovered() { INK } else { MUTED },
        Stroke::NONE,
    ));
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

    let salt = egui::Id::new(id);
    let popup_id = egui::Popup::default_response_id(&response);
    let open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let was_open = ui
        .data(|data| data.get_temp::<bool>(salt.with("open")))
        .unwrap_or(false);
    ui.data_mut(|data| data.insert_temp(salt.with("open"), open));

    let mut changed = false;
    egui::Popup::menu(&response)
        .width(width.max(190.0))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(popover_frame())
        .show(|ui| {
            ui.set_width(ui.available_width());
            let query_id = salt.with("query");
            if !was_open {
                ui.data_mut(|data| data.insert_temp(query_id, String::new()));
            }
            let mut query = ui
                .data(|data| data.get_temp::<String>(query_id))
                .unwrap_or_default();
            let search = egui::Frame::new()
                .fill(SURFACE_HI)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add_sized(
                        [ui.available_width(), 28.0],
                        egui::TextEdit::singleline(&mut query)
                            .frame(false)
                            .margin(egui::Margin::ZERO)
                            .vertical_align(egui::Align::Center)
                            .hint_text(
                                egui::RichText::new("Search…").size(12.0).color(MUTED),
                            ),
                    )
                })
                .inner;
            if !was_open {
                search.request_focus();
            }
            ui.data_mut(|data| data.insert_temp(query_id, query.clone()));
            ui.add_space(4.0);

            let needle = query.trim().to_lowercase();
            let filtered: Vec<&String> = options
                .iter()
                .filter(|option| needle.is_empty() || option.to_lowercase().contains(&needle))
                .collect();
            if !filtered.is_empty() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                if selected.as_str() != filtered[0].as_str() {
                    *selected = filtered[0].to_string();
                    changed = true;
                }
                search.surrender_focus();
                egui::Popup::close_id(ui.ctx(), popup_id);
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt(salt.with("options"))
                .max_height(220.0)
                .show(ui, |ui| {
                    if filtered.is_empty() {
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("No matches").size(11.5).color(MUTED));
                        ui.add_space(4.0);
                    }
                    for option in filtered {
                        let (row, row_response) =
                            ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
                        let row_painter = ui.painter();
                        if row_response.hovered() {
                            row_painter.rect_filled(row, CornerRadius::same(6), SURFACE_HI);
                        }
                        let current = option.as_str() == selected.as_str();
                        let label_rect = Rect::from_min_max(
                            pos2(row.left() + 10.0, row.top()),
                            pos2(row.right() - 24.0, row.bottom()),
                        );
                        row_painter.with_clip_rect(label_rect).text(
                            pos2(row.left() + 10.0, row.center().y),
                            Align2::LEFT_CENTER,
                            option.as_str(),
                            FontId::new(12.0, FontFamily::Proportional),
                            if current || row_response.hovered() {
                                INK
                            } else {
                                INK.gamma_multiply(0.75)
                            },
                        );
                        if current {
                            let check = pos2(row.right() - 14.0, row.center().y);
                            row_painter.add(egui::Shape::line(
                                vec![
                                    check + vec2(-4.0, 0.0),
                                    check + vec2(-1.0, 3.0),
                                    check + vec2(4.0, -3.0),
                                ],
                                Stroke::new(1.5_f32, INK),
                            ));
                        }
                        if row_response.clicked() {
                            if !current {
                                *selected = option.to_string();
                                changed = true;
                            }
                            search.surrender_focus();
                            egui::Popup::close_id(ui.ctx(), popup_id);
                        }
                    }
                });
        });
    changed
}