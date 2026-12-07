//! Writes the installer icon and PNG next to the app's other assets.
//!
//! Run once after changing a brand SVG:
//! `cargo run -p noisejd-brand --example export`

use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("apps")
        .join("noise")
        .join("assets");
    std::fs::create_dir_all(&root).expect("assets directory");
    let ico = root.join("noisejd.ico");
    let png = root.join("noisejd.png");
    std::fs::write(&ico, noisejd_brand::ico_bytes()).expect("write ico");
    std::fs::write(&png, noisejd_brand::png_bytes()).expect("write png");
    println!("wrote {} and {}", ico.display(), png.display());
}