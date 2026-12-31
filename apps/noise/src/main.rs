//! Noise JD — native microphone denoiser (Win32/GDI+, no GPU context).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod native;
mod platform;
mod tray;

fn main() {
    // Must run before any window exists so the shell never bitmap-scales us.
    unsafe {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let start_hidden = args.iter().any(|arg| {
        matches!(
            arg.trim().to_ascii_lowercase().as_str(),
            "/minimize" | "/minimized" | "--tray" | "--minimize" | "--minimized"
        )
    });
    // Verification hook: run the UI without touching a device.
    let audio_enabled = !args.iter().any(|arg| arg == "--no-audio");
    let start_lab = args.iter().any(|arg| arg == "--lab");
    let start_audio = args.iter().any(|arg| arg == "--audio");

    if args.iter().any(|arg| arg == "--list-devices") {
        for device in noisejd_audio::input_devices() {
            println!(
                "in   {}{}",
                device.name,
                if device.is_default { " (default)" } else { "" }
            );
        }
        for device in noisejd_audio::output_devices() {
            println!(
                "out  {}{}",
                device.name,
                if device.is_default { " (default)" } else { "" }
            );
        }
        return;
    }

    let Some(instance) = platform::claim_single_instance() else {
        // Another Noise JD is running: bring it up instead of opening the
        // microphone twice.
        tray::signal_show();
        return;
    };
    let _instance = instance;
    tray::start_show_listener();

    if let Err(error) = native::run(audio_enabled, start_hidden, start_lab, start_audio) {
        eprintln!("[native] {error}");
    }
}
