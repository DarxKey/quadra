//! The title's clocks counted from the start of the run
//! (`VICTORY_CLOCK_FROM_START=1`; off by default: the host's own, as before).
//!
//! Why: on the console a title runs in a system of its own that starts with
//! it, so `QueryPerformanceCounter` and `GetTickCount64` are small when it
//! starts. On a PC they count from the PC's start, and with the PC on for
//! 5 h 58 min (2^31 hundredths of a millisecond: 21,474.8 s) the title no
//! longer reached its first frame, run after run, until the PC was started
//! again (seen 2026-11-26 and 27 on an i9-13900K, counter at 10 MHz).
//!
//! What changes: both are given less what they read when the run began, plus
//! ten seconds (a console's own start; never zero). The card's timestamps
//! were counted from the start of the run already (`victory_gpu::queue`); the
//! counter the title reads by `rdpru` and the one written with a card
//! timestamp follow (`victory_loader::COUNTER_BASE`,
//! `victory_gpu::queue::COUNTER_BASE`). Wall-clock time
//! (`GetSystemTimeAsFileTime`) is the host's, as before.
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use crate::{HleModule, hle_export};

/// The switch.
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CLOCK_FROM_START").is_some_and(|v| v == "1"))
}

/// What a console's clocks read when a title starts, about: seconds.
const HEAD_START_S: i64 = 10;

/// What is taken off the host's counter and off its tick count (ms).
fn base() -> (i64, u64) {
    static BASE: OnceLock<(i64, u64)> = OnceLock::new();
    *BASE.get_or_init(|| {
        let (mut count, mut frequency) = (0i64, 0i64);
        // SAFETY: valid out pointers.
        let ticks = unsafe {
            windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count);
            windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency);
            windows_sys::Win32::System::SystemInformation::GetTickCount64()
        };
        let base = (
            count.saturating_sub(HEAD_START_S * frequency.max(1)).max(0),
            ticks.saturating_sub(HEAD_START_S as u64 * 1000),
        );
        victory_gpu::queue::COUNTER_BASE.store(base.0, Ordering::Relaxed);
        victory_loader::COUNTER_BASE.store(base.0, Ordering::Relaxed);
        tracing::info!(
            counter = base.0,
            ticks_ms = base.1,
            "the title's clocks are counted from the start of the run (VICTORY_CLOCK_FROM_START=1)"
        );
        base
    })
}

pub extern "system" fn QueryPerformanceCounter(count: *mut i64) -> i32 {
    let mut now = 0i64;
    // SAFETY: a valid out pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut now) };
    // SAFETY: the title's out pointer, as the host's own call would write it.
    unsafe { count.write_unaligned(now - base().0) };
    1
}

pub extern "system" fn GetTickCount64() -> u64 {
    // SAFETY: no preconditions.
    let now = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    now - base().1
}

pub(crate) fn module() -> HleModule {
    let exports = if on() {
        // Taken now, before the title runs.
        base();
        vec![hle_export!(QueryPerformanceCounter), hle_export!(GetTickCount64)]
    } else {
        Vec::new()
    };
    HleModule {
        name: "clock",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-profile-*", "api-ms-win-core-sysinfo-*"],
        exports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The counter the title is given is the host's less one fixed amount,
    /// and goes forward.
    #[test]
    fn the_counter_is_the_hosts_less_the_base() {
        let (mut ours, mut host, mut again) = (0i64, 0i64, 0i64);
        QueryPerformanceCounter(&mut ours);
        // SAFETY: a valid out pointer.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut host) };
        QueryPerformanceCounter(&mut again);
        assert!(ours > 0 && again >= ours);
        assert!(ours + base().0 <= host && host <= again + base().0);
        assert!(GetTickCount64() >= HEAD_START_S as u64 * 1000 || base().1 == 0);
    }
}
