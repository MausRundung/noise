//! Windows shell integration: autostart, single instance, custom chrome.

use std::path::PathBuf;

/// `HKCU\...\Run` value keeping the app in the tray at sign-in.
const AUTOSTART_VALUE: &str = "NoiseJD";

/// Absolute path of the running executable.
pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("NoiseJD.exe"))
}

fn autostart_key() -> std::io::Result<winreg::RegKey> {
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).open_subkey_with_flags(
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        winreg::enums::KEY_SET_VALUE | winreg::enums::KEY_READ,
    )
}

/// True when the `NoiseJD` Run value exists for the current user.
pub fn autostart_enabled() -> bool {
    autostart_key()
        .and_then(|key| key.get_value::<String, _>(AUTOSTART_VALUE))
        .is_ok()
}

/// Adds or removes the `HKCU\...\Run` entry (launches minimised to the tray).
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let key = autostart_key().map_err(|error| error.to_string())?;
    if enabled {
        let value = format!("\"{}\" --minimized", exe_path().display());
        key.set_value(AUTOSTART_VALUE, &value)
            .map_err(|error| error.to_string())
    } else {
        let _ = key.delete_value(AUTOSTART_VALUE);
        Ok(())
    }
}

/// Per-session named mutex guard. `Some(handle)` means this is the only
/// instance; the handle must stay open for the process lifetime.
pub fn claim_single_instance() -> Option<isize> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(attrs: *const std::ffi::c_void, owner: i32, name: *const u16) -> isize;
        fn GetLastError() -> u32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let name: Vec<u16> = r"Local\NoiseJD.SingleInstance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: plain Win32 call with a valid, NUL-terminated name.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle != 0 && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return None;
    }
    Some(handle)
}
