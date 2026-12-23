// SPDX-License-Identifier: Apache-2.0
//! Real-time scheduling hints for the streaming threads.
//!
//! A streaming pipeline is a chain of short hand-offs: packet in, frame out. Each
//! thread in it does very little work, but it has to run **now** — if the OS
//! leaves it runnable-but-waiting behind a busy machine's other work, the frame
//! is late by however long that wait was.
//!
//! What it buys, measured on the host with 28 busy-loop processes running
//! beside the stream (off / on interleaved, same build): desktop image presented
//! -> frame sent fell from 19.6-22.6 ms to 16.9-18.6 ms at the median, the
//! capture+encode stage stopped stretching (15.3-19.5 ms -> 14.7-15.1 ms), and
//! the stream held 52-58 fps instead of 46-55. The 99th percentile was lower in
//! most windows but not cleanly. On a machine with idle cores it changes
//! nothing measurable, and the client showed no clear effect in that test.
//!
//! [`promote_current_thread`] asks the OS to schedule the calling thread ahead
//! of ordinary work. It is a hint and never fails the caller: on a platform or
//! account where it is not allowed, the thread simply stays as it was.
//!
//! # Safety
//! This crate is the single home of the OS calls involved, so the crates that
//! use it need no `unsafe`. Each call takes plain integers / a pseudo-handle for
//! the *current* thread and has no memory-safety preconditions.

use std::sync::atomic::{AtomicBool, Ordering};

/// What a thread does, which decides how hard to promote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Moves packets: blocks almost all the time and does microseconds of work
    /// when woken (network receive, paced send, input forwarding). Being
    /// scheduled immediately is the whole point, and it cannot starve anything.
    Network,
    /// Does bounded per-frame work (reassemble + decode, capture + encode).
    /// Runs ahead of ordinary work, below the network threads.
    Frame,
}

static ENABLED: AtomicBool = AtomicBool::new(true);

/// Turn promotion on or off process-wide (on by default). Off makes
/// [`promote_current_thread`] a no-op — the A/B switch for measuring what the
/// promotion buys on a given machine.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Whether promotion is enabled.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Ask the OS to schedule the **calling** thread ahead of ordinary work, as
/// appropriate for `role`. Returns whether the OS accepted the request. Call it
/// once, first thing, on the thread itself.
pub fn promote_current_thread(role: Role) -> bool {
    if !enabled() {
        return false;
    }
    imp::promote(role)
}

/// Ask the OS for fine timer resolution for this process, once. On Windows a timed wait
/// (channel and condition-variable timeouts) otherwise rounds up to the 15.6 ms system tick:
/// the control thread's 2 ms `recv_timeout` really took 15 ms, which delayed ENet's
/// acknowledgements and retransmits and inflated the reported round trip (10 ms on loopback,
/// 2 ms with this). It does not change how fast input is sent, which wakes the thread at once,
/// nor `thread::sleep`, which already uses high-resolution timers. Also opts the process out of
/// the power throttling that makes Windows 11 ignore the request with no visible window.
/// `STARFIRE_TIMER_RES=0` leaves the OS default (the A/B baseline). A no-op elsewhere.
pub fn raise_timer_resolution() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var("STARFIRE_TIMER_RES").as_deref() != Ok("0") {
            imp::raise_timer_resolution();
        }
    });
}

#[cfg(windows)]
mod imp {
    use super::Role;

    // Win32 thread priority levels (relative to the process priority class).
    const THREAD_PRIORITY_HIGHEST: i32 = 2;
    const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    }

    pub fn promote(role: Role) -> bool {
        let level = match role {
            Role::Network => THREAD_PRIORITY_TIME_CRITICAL,
            Role::Frame => THREAD_PRIORITY_HIGHEST,
        };
        // SAFETY: `GetCurrentThread` returns a pseudo-handle that is always valid
        // for the calling thread and needs no closing; `SetThreadPriority` takes
        // that handle and an integer and touches no caller memory.
        unsafe { SetThreadPriority(GetCurrentThread(), level) != 0 }
    }

    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(period_ms: u32) -> u32;
    }

    #[repr(C)]
    struct ProcessPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessInformation(
            process: isize,
            class: i32,
            info: *const ProcessPowerThrottlingState,
            size: u32,
        ) -> i32;
    }

    pub fn raise_timer_resolution() {
        // ProcessPowerThrottling = 4; version 1; EXECUTION_SPEED = 0x1, IGNORE_TIMER_RESOLUTION = 0x4.
        // A control bit with its state bit clear means "do not throttle this".
        let state = ProcessPowerThrottlingState {
            version: 1,
            control_mask: 0x1 | 0x4,
            state_mask: 0,
        };
        // SAFETY: `state` is a live, correctly laid-out PROCESS_POWER_THROTTLING_STATE for the
        // duration of the call; the pseudo-handle from `GetCurrentProcess` is always valid.
        // `timeBeginPeriod` takes one integer. Both only change this process's own settings.
        unsafe {
            let _ = SetProcessInformation(
                GetCurrentProcess(),
                4,
                &state,
                core::mem::size_of::<ProcessPowerThrottlingState>() as u32,
            );
            let _ = timeBeginPeriod(1);
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Role;

    /// `QOS_CLASS_USER_INTERACTIVE` from `<sys/qos.h>`: the class the scheduler
    /// runs first and keeps on the performance cores.
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

    extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }

    pub fn promote(_role: Role) -> bool {
        // SAFETY: sets the QoS class of the calling thread only; takes two
        // integers and touches no caller memory.
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) == 0 }
    }

    /// macOS timers are already fine-grained.
    pub fn raise_timer_resolution() {}
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::Role;

    /// No portable unprivileged way to raise a thread above normal priority on
    /// other platforms; leave the thread as it is.
    pub fn promote(_role: Role) -> bool {
        false
    }

    pub fn raise_timer_resolution() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Promotion is accepted for both roles where the platform supports it, is
    /// declined harmlessly elsewhere, and is a no-op when switched off (the A/B
    /// baseline). One test, because the switch is process-wide.
    #[test]
    fn promotion_is_accepted_or_harmlessly_declined() {
        let supported = cfg!(any(windows, target_os = "macos"));
        let outcome = std::thread::spawn(move || {
            let net = promote_current_thread(Role::Network);
            let frame = promote_current_thread(Role::Frame);
            set_enabled(false);
            let off = promote_current_thread(Role::Network);
            set_enabled(true);
            (net, frame, off)
        })
        .join();
        let Ok((net, frame, off)) = outcome else {
            panic!("promoting a thread must not panic it");
        };
        assert_eq!((net, frame), (supported, supported));
        assert!(!off, "disabled means no-op");
        assert!(enabled());
    }
}
