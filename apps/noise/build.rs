//! Embeds the Noise JD mark and version info into NoiseJD.exe so Explorer,
//! the taskbar and Alt+Tab resolve the icon from the binary itself.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let icon = out.join("noisejd.ico");
    std::fs::write(&icon, noisejd_brand::ico_bytes()).expect("write icon");

    let mut res = winresource::WindowsResource::new();
    res.set_icon(icon.to_str().expect("icon path"));
    res.set("ProductName", "Noise JD");
    res.set("FileDescription", "Noise JD");
    res.set("CompanyName", "Jansky Design");
    res.set("OriginalFilename", "NoiseJD.exe");
    res.compile().expect("compile Windows resources");
}
