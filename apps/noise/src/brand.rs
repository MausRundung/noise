//! The Noise JD logo drawn as a cached egui texture.

use egui::{ColorImage, Rect, TextureHandle, TextureOptions, Vec2};

/// Texture for the logo at `height` points, cached per pixel size.
pub fn logo_texture(ctx: &egui::Context, height: f32) -> Option<TextureHandle> {
    let pixels = ((height * ctx.pixels_per_point()).round() as usize).max(8);
    let key = egui::Id::new(("noisejd-logo", pixels));
    if let Some(texture) = ctx.data(|data| data.get_temp::<TextureHandle>(key)) {
        return Some(texture);
    }
    let (rgba, width, height) = noisejd_brand::rgba(pixels);
    let image = ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
    let texture = ctx.load_texture(
        format!("noisejd-logo-{width}x{height}"),
        image,
        TextureOptions::LINEAR,
    );
    ctx.data_mut(|data| data.insert_temp(key, texture.clone()));
    Some(texture)
}

/// Paints the logo centred in `rect`, fitting its height.
pub fn paint_logo(ui: &egui::Ui, rect: Rect) -> Option<Rect> {
    let texture = logo_texture(ui.ctx(), rect.height())?;
    let target = Rect::from_center_size(rect.center(), Vec2::splat(rect.height()));
    ui.painter().image(
        texture.id(),
        target,
        Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
    Some(target)
}