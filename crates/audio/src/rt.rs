#![allow(unsafe_code)]
//! Real-time setup for the WASAPI callback threads.
//!
//! cpal calls the data callbacks on its own threads. Two OS behaviours hurt
//! them: Windows 11 can place a background process in EcoQoS and throttle its
//! threads, and without MMCSS a callback competes with normal work for the CPU.
//! Both are fixed once per thread on its first callback:
//!
//! * execution-speed power throttling is disabled, so a hidden to-tray app
//!   keeps the same clocks as a visible one;
//! * the thread joins the `Audio` MMCSS class at critical priority, which the
//!   Windows scheduler treats like a real-time audio thread.
//!
//! The MMCSS handle is kept in a thread-local that reverts it when the stream
//! thread exits.

use std::cell::RefCell;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    GetCurrentThread, SetThreadDescription, SetThreadInformation, ThreadPowerThrottling,
    AVRT_PRIORITY_CRITICAL, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
};
use windows::core::{PCWSTR, w};

struct Mmcss(HANDLE);

impl Drop for Mmcss {
    fn drop(&mut self) {
        // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on this
        // same thread, and thread-local destruction runs on that thread.
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

thread_local! {
    static STARTED: RefCell<Option<Mmcss>> = const { RefCell::new(None) };
    static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Prepares the current thread once; later calls are a TLS flag read.
pub(crate) fn begin_callback(thread_name: &str) {
    DONE.with(|done| {
        if done.get() {
            return;
        }
        done.set(true);
        name_thread(thread_name);
        disable_power_throttling();
        attach_mmcss();
    });
}

fn name_thread(name: &str) {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is null-terminated and outlives the call.
    unsafe {
        let _ = SetThreadDescription(GetCurrentThread(), PCWSTR(wide.as_ptr()));
    }
}

fn disable_power_throttling() {
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        // Zero means "do not throttle"; the mask says this bit is meaningful.
        StateMask: 0,
    };
    // SAFETY: `state` is a valid THREAD_POWER_THROTTLING_STATE for the size
    // passed, and the call only reads it.
    unsafe {
        let _ = SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            &state as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

fn attach_mmcss() {
    let mut task_index = 0u32;
    // SAFETY: called on the callback thread; `task_index` is a valid out
    // parameter. Failure (MMCSS disabled) leaves the thread merely normal.
    let Ok(handle) = (unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_index) })
    else {
        return;
    };
    // SAFETY: `handle` is a live MMCSS task handle from the call above.
    unsafe {
        let _ = AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL);
    }
    STARTED.with(|slot| {
        *slot.borrow_mut() = Some(Mmcss(handle));
    });
}