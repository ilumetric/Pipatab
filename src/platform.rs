//! Process-wide Windows setup: DPI awareness, scheduling priority, logging.

use std::ffi::c_void;
use std::net::TcpStream;
use std::os::windows::io::AsRawSocket;

use windows_sys::Win32::Media::timeBeginPeriod;
use windows_sys::Win32::Networking::WinSock::{SIO_TCP_SET_ACK_FREQUENCY, SOCKET, WSAIoctl};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, HIGH_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
    SetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};

/// `HH:MM:SS` local time for log lines.
pub fn clock() -> String {
    // SAFETY: plain out-parameter.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
}

/// Timestamped line on stderr.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} {}", $crate::platform::clock(), format_args!($($arg)*))
    };
}

/// Opts into Per-Monitor V2 DPI awareness so monitor rectangles come back in
/// physical pixels regardless of per-monitor scaling.
pub fn init_dpi_awareness() {
    // SAFETY: no pointers involved.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Raises the process above ordinary desktop work so a render or bake pinning
/// every core cannot starve the pen path, and asks for 1 ms timer granularity
/// (the default 15.6 ms tick would stretch the keep-alive interval).
pub fn raise_process_priority() {
    // SAFETY: pseudo-handle of the current process; no pointers.
    unsafe {
        SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
        timeBeginPeriod(1);
    }

    // The server spends its life as a minimised console behind a painting
    // application — exactly the kind of process Windows 11 slows down
    // (efficiency mode) and whose timer resolution request it ignores. Opt
    // out of both. Each is a separate call: Windows 10 does not know the
    // timer flag and would reject a combined request.
    for control in [PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION] {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: control,
            StateMask: 0, // controlled and off = never throttle
        };
        // SAFETY: `state` is a valid PROCESS_POWER_THROTTLING_STATE of the announced size.
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &state as *const PROCESS_POWER_THROTTLING_STATE as *const c_void,
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }
}

/// Makes Windows acknowledge every TCP segment at once instead of delaying
/// the ACK (up to 40 ms, or until a second segment arrives). Pen frames are
/// single small segments: if the tablet's TCP stack waits for an ACK before
/// sending the next one, a delayed ACK stalls the stroke. Immediate ACKs
/// also let the tablet detect and repair a lost packet sooner.
pub fn ack_every_segment(stream: &TcpStream) -> bool {
    let frequency: u32 = 1;
    let mut returned = 0u32;
    // SAFETY: the socket is open for the duration of the call; the input
    // buffer is a live u32 and there is no output buffer.
    let status = unsafe {
        WSAIoctl(
            stream.as_raw_socket() as SOCKET,
            SIO_TCP_SET_ACK_FREQUENCY,
            &frequency as *const u32 as *const c_void,
            size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    status == 0
}

#[derive(Clone, Copy)]
pub enum ThreadRole {
    /// The injection thread: preempts everything short of real-time processes.
    Inject,
    /// Network readers feeding the injection thread.
    Network,
}

pub fn set_thread_role(role: ThreadRole) {
    let priority = match role {
        ThreadRole::Inject => THREAD_PRIORITY_TIME_CRITICAL,
        ThreadRole::Network => THREAD_PRIORITY_HIGHEST,
    };
    // SAFETY: pseudo-handle of the current thread; no pointers.
    unsafe {
        SetThreadPriority(GetCurrentThread(), priority);
    }
}
