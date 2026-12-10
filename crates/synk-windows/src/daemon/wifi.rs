//! PC Wi-Fi: WLAN media-streaming mode while phone input is flowing.
//!
//! Streaming mode asks the Wi-Fi driver to prefer steady latency (no power saving between
//! packets, fewer background scans) on the connected WLAN interfaces. It lasts only as long as the
//! WLAN client handle that set it stays open. Everything is best-effort: with no WLAN service or
//! adapter nothing happens and nothing is reported.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_media_streaming_mode, WlanCloseHandle,
    WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle, WlanSetInterface, WLAN_INTERFACE_INFO_LIST,
};

/// Streaming mode turns on when a packet arrived within this long...
const ON_WITHIN: Duration = Duration::from_secs(2);
/// ...and off again once none arrived for this long (or the session ended).
const OFF_AFTER: Duration = Duration::from_secs(5);

/// Whether streaming mode should be on, given the state of input.
pub(super) fn wanted(
    session_active: bool,
    since_last_packet: Option<Duration>,
    is_on: bool,
) -> bool {
    let limit = if is_on { OFF_AFTER } else { ON_WITHIN };
    session_active && since_last_packet.is_some_and(|since| since < limit)
}

/// Owner of the WLAN client handle while streaming mode is on.
#[derive(Default)]
pub(super) struct MediaStreaming {
    /// A `HANDLE` stored as an integer so the owner can move between threads; 0 when off.
    handle: usize,
}

impl MediaStreaming {
    pub(super) const fn is_on(&self) -> bool {
        self.handle != 0
    }

    /// Switch streaming mode on or off. Blocking: call from a blocking thread.
    pub(super) fn set(&mut self, on: bool) {
        if on == self.is_on() {
            return;
        }
        if on {
            self.handle = open_and_enable().unwrap_or(0);
        } else {
            let handle = std::mem::take(&mut self.handle) as HANDLE;
            set_all_interfaces(handle, false);
            // SAFETY: `handle` came from `WlanOpenHandle` and is closed exactly once.
            unsafe { WlanCloseHandle(handle, null()) };
        }
    }
}

impl Drop for MediaStreaming {
    fn drop(&mut self) {
        self.set(false);
    }
}

fn open_and_enable() -> Option<usize> {
    let mut negotiated = 0u32;
    let mut handle: HANDLE = null_mut();
    // SAFETY: both out-pointers are valid for the call.
    if unsafe { WlanOpenHandle(2, null(), &raw mut negotiated, &raw mut handle) } != 0 {
        return None;
    }
    set_all_interfaces(handle, true);
    Some(handle as usize)
}

#[expect(clippy::cast_possible_truncation, reason = "a BOOL is 4 bytes")]
fn set_all_interfaces(handle: HANDLE, on: bool) {
    let mut list: *mut WLAN_INTERFACE_INFO_LIST = null_mut();
    // SAFETY: `handle` is an open WLAN client handle; the returned list is freed below.
    unsafe {
        if WlanEnumInterfaces(handle, null(), &raw mut list) != 0 || list.is_null() {
            return;
        }
        let interfaces = std::slice::from_raw_parts(
            (*list).InterfaceInfo.as_ptr(),
            (*list).dwNumberOfItems as usize,
        );
        let value: BOOL = on.into();
        for interface in interfaces {
            if interface.isState == wlan_interface_state_connected {
                WlanSetInterface(
                    handle,
                    &raw const interface.InterfaceGuid,
                    wlan_intf_opcode_media_streaming_mode,
                    size_of::<BOOL>() as u32,
                    (&raw const value).cast::<c_void>(),
                    null_mut(),
                );
            }
        }
        WlanFreeMemory(list.cast());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "`wanted` takes an `Option`, and this reads as the idle time it is given"
    )]
    const fn ms(n: u64) -> Option<Duration> {
        Some(Duration::from_millis(n))
    }

    #[test]
    fn turns_on_for_fresh_packets_and_off_after_five_idle_seconds() {
        assert!(wanted(true, ms(100), false));
        assert!(!wanted(true, ms(2500), false));
        assert!(wanted(true, ms(2500), true));
        assert!(wanted(true, ms(4900), true));
        assert!(!wanted(true, ms(5100), true));
        assert!(!wanted(true, None, false));
    }

    #[test]
    fn a_session_end_turns_it_off_at_once() {
        assert!(!wanted(false, ms(10), true));
    }

    #[test]
    #[ignore = "toggles the real WLAN adapter"]
    fn switching_without_a_wlan_adapter_is_harmless() {
        let mut streaming = MediaStreaming::default();
        streaming.set(true);
        streaming.set(false);
        assert!(!streaming.is_on());
    }
}
