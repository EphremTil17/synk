//! Keeping a thread that passes input on fast.

use std::ffi::c_void;

use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, ProcessPowerThrottling, SetProcessInformation,
    SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    THREAD_PRIORITY_HIGHEST,
};

#[expect(
    clippy::cast_possible_truncation,
    reason = "the size of a small struct"
)]
const THREAD_STATE_SIZE: u32 = size_of::<THREAD_POWER_THROTTLING_STATE>() as u32;

#[expect(
    clippy::cast_possible_truncation,
    reason = "the size of a small struct"
)]
const PROCESS_STATE_SIZE: u32 = size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32;

/// Raise this thread's priority and keep Windows from throttling it (`EcoQoS`) or the process it
/// belongs to for power saving. Each step that fails is skipped; its text for the log is returned.
pub fn prefer_speed() -> impl Iterator<Item = &'static str> {
    // SAFETY: plain call on the current thread's pseudo handle.
    let priority = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };

    let thread = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: the pointer and size describe a live THREAD_POWER_THROTTLING_STATE.
    let thread = unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const thread).cast::<c_void>(),
            THREAD_STATE_SIZE,
        )
    };

    let process = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: the pointer and size describe a live PROCESS_POWER_THROTTLING_STATE.
    let process = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const process).cast::<c_void>(),
            PROCESS_STATE_SIZE,
        )
    };

    [
        (priority, "could not raise the input thread priority"),
        (
            thread,
            "could not opt the input thread out of power throttling",
        ),
        (process, "could not opt the process out of power throttling"),
    ]
    .into_iter()
    .filter_map(|(ok, failure)| (ok == 0).then_some(failure))
}
