//! Noise JD logo: the green rounded tile with the acoustic mark, rasterised
//! from the embedded SVG.
//!
//! The same artwork feeds the window icon, the notification-area icon, the
//! title-bar mark and the executable's icon resource, so every surface shows
//! the same logo.

#![forbid(unsafe_code)]

use std::io::Cursor;
use std::sync::OnceLock;

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree};

/// Sizes embedded in `NoiseJD.exe` and the installer.
pub const ICON_SIZES: &[usize] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 256];

const LOGO: &[u8] = include_bytes!("../assets/logo.svg");

fn tree() -> &'static Tree {
    static TREE: OnceLock<Tree> = OnceLock::new();
    TREE.get_or_init(|| {
        Tree::from_data(LOGO, &Options::default()).expect("embedded logo SVG parses")
    })
}

/// Renders the logo at `size` pixels square as straight-alpha RGBA.
pub fn rgba(size: usize) -> (Vec<u8>, u32, u32) {
    let size = size.max(1) as u32;
    let tree = tree();
    let mut pixmap = Pixmap::new(size, size).expect("pixmap allocation");
    let scale = size as f32 / tree.size().width().max(1.0);
    resvg::render(tree, Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for pixel in pixmap.pixels() {
        let color = pixel.demultiply();
        out.extend_from_slice(&[color.red(), color.green(), color.blue(), color.alpha()]);
    }
    (out, size, size)
}

/// Multi-size `.ico` for the executable resource and the installer. Entries
/// below 256 px are 32-bit DIBs; 256 px is stored as PNG.
pub fn ico_bytes() -> Vec<u8> {
    let images: Vec<(usize, Vec<u8>)> = ICON_SIZES
        .iter()
        .map(|&size| {
            let data = if size >= 256 {
                let (rgba, width, height) = self::rgba(size);
                let mut png = Vec::new();
                {
                    let mut encoder = png::Encoder::new(&mut png, width, height);
                    encoder.set_color(png::ColorType::Rgba);
                    encoder.set_depth(png::BitDepth::Eight);
                    let mut writer = encoder.write_header().expect("png header");
                    writer.write_image_data(&rgba).expect("png data");
                }
                png
            } else {
                dib(size)
            };
            (size, data)
        })
        .collect();

    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (size, data) in &images {
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += data.len();
    }
    for (_, data) in &images {
        out.extend_from_slice(data);
    }
    out
}

fn dib(size: usize) -> Vec<u8> {
    let (rgba, _, _) = rgba(size);
    let mask_row = size.div_ceil(32) * 4;
    let mask_len = mask_row * size;
    let mut out = Vec::with_capacity(40 + size * size * 4 + mask_len);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((size * size * 4) as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);

    for y in (0..size).rev() {
        for x in 0..size {
            let i = (y * size + x) * 4;
            out.push(rgba[i + 2]);
            out.push(rgba[i + 1]);
            out.push(rgba[i]);
            out.push(rgba[i + 3]);
        }
    }
    out.extend(std::iter::repeat_n(0u8, mask_len));
    out
}

/// 256 px logo PNG, used for the NSIS installer and documentation.
pub fn png_bytes() -> Vec<u8> {
    let (rgba, width, height) = rgba(256);
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&rgba).expect("png data");
    }
    png
}

/// Decodes the 256 px PNG back to RGBA (used by tests and exporters).
pub fn png_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut rgba = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut rgba).ok()?;
    rgba.truncate(info.buffer_size());
    Some((rgba, info.width, info.height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_renders_with_pixels() {
        for size in [16, 32, 256] {
            let (rgba, width, height) = rgba(size);
            assert_eq!((width, height), (size as u32, size as u32));
            assert_eq!(rgba.len(), size * size * 4);
            assert!(rgba.chunks(4).any(|pixel| pixel[3] > 0), "{size}px empty");
            // The tile's corner is (nearly) transparent, the centre is opaque.
            assert!(rgba[3] < 64, "{size}px corner should be transparent");
            let centre = (size * size / 2 + size / 2) * 4;
            assert_eq!(rgba[centre + 3], 255, "{size}px centre should be opaque");
        }
    }

    #[test]
    fn ico_has_every_size() {
        let ico = ico_bytes();
        assert_eq!(&ico[..4], &[0, 0, 1, 0]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(count, ICON_SIZES.len());
    }

    #[test]
    fn png_round_trips() {
        let png = png_bytes();
        let (rgba, width, height) = png_rgba(&png).expect("png decodes");
        assert_eq!((width, height), (256, 256));
        assert!(rgba.chunks(4).any(|pixel| pixel[3] == 255));
    }
}