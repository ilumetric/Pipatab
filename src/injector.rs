//! Synthetic pen injection and the Win32 contact state machine.
//!
//! The behaviours below were established empirically and are easy to break:
//!
//! * The UP frame must reuse the coordinates of the last accepted UPDATE,
//!   otherwise Windows answers ERROR_INVALID_PARAMETER and cancels the
//!   contact, cascading through every following in-contact frame.
//! * An in-contact UPDATE with no preceding DOWN (first packets after a
//!   reconnect mid-stroke) is promoted to DOWN.
//! * Back-to-back injections are transiently rejected ~0.1% of the time
//!   under coalesced bursts; yielding the quantum and retrying absorbs them.
//! * Timestamps stay system-assigned. Explicit PerformanceCount values made
//!   Windows reject MORE frames, not fewer.
//! * When a frame is finally rejected mid-stroke, contact is re-established
//!   at once with a DOWN at the same point, so the gap is zero samples.
//! * A motionless pen produces no client events, so the last contact frame
//!   is re-injected every ~25 ms to keep the contact alive inside Windows.
//! * Which end of the pen is in use is decided when it enters range, by a
//!   hover frame. PEN_FLAG_ERASER / PEN_FLAG_INVERTED on a pen that entered
//!   range tip-first — or on a DOWN that is itself the first frame — are
//!   silently dropped, and the application sees an ordinary ink stroke. To
//!   erase, the pen has to leave range and come back inverted.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::System::Threading::SwitchToThread;
use windows_sys::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE, POINTER_FEEDBACK_DEFAULT,
    POINTER_TYPE_INFO,
};
use windows_sys::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAG_DOWN, POINTER_FLAG_FIRSTBUTTON, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_PRIMARY, POINTER_FLAG_SECONDBUTTON, POINTER_FLAG_UP, POINTER_FLAG_UPDATE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, PEN_FLAG_BARREL, PEN_FLAG_ERASER, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE,
    PEN_MASK_ROTATION, PEN_MASK_TILT_X, PEN_MASK_TILT_Y, PT_PEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::log;
use crate::monitors::Geometry;
use crate::protocol::{EV_CANCEL, EV_DOWN, EV_ENTER, EV_LEAVE, EV_MOVE, EV_UP, PenEvent};

/// The flag sent with cancel frames. Numerically this is POINTER_FLAG_WHEEL;
/// the documented POINTER_FLAG_CANCELED is 0x8000. It is kept at the value the
/// original implementation shipped with, because that is the behaviour that
/// was verified against real applications (page hide, area editing).
const POINTER_FLAG_CANCEL_AS_SHIPPED: u32 = 0x0008_0000;

/// Windows pen pressure range is 0..=1024.
const WIN_PRESSURE_MAX: u32 = 1024;

/// How long a contact may go without frames before it is refreshed.
const CONTACT_KEEP_ALIVE: Duration = Duration::from_millis(25);

const PEN_MASK_BASE: u32 = PEN_MASK_ROTATION | PEN_MASK_TILT_X | PEN_MASK_TILT_Y;

/// Owns the single process-wide synthetic pen device. Lives on the injection
/// thread for its whole life (the raw handle makes it `!Send` on purpose).
pub struct Injector {
    device: HSYNTHETICPOINTERDEVICE,
    /// Mapping target: one monitor's rect, or the union box of several.
    geom: Geometry,
    /// Individual monitor rectangles inside `geom`. The union box of an
    /// L-shaped layout has dead zones with no display behind them; injecting
    /// there is invalid, so points are clamped to the nearest rect.
    rects: Vec<Geometry>,
    in_contact: bool,
    /// Whether Windows has the pen in range, and if so which end it entered
    /// with: `Some(true)` = inverted (eraser end), `None` = out of range.
    range: Option<bool>,
    last_x: i32,
    last_y: i32,

    /// The pen state of the last accepted contact frame, re-injected by
    /// keep_alive while the pen rests motionless.
    hold: PenState,
    last_inject_at: Instant,

    last_fail_log_at: Option<Instant>,
    retried_ok: u64,
}

/// Everything a pen frame carries besides pointer flags and position.
#[derive(Clone, Copy, Default)]
struct PenState {
    pen_flags: u32,
    /// 0 = no pressure reported (hover, or a contact frame without it).
    pressure: u32,
    rotation: u32,
    tilt_x: i32,
    tilt_y: i32,
}

fn pen_frame(flags: u32, x: i32, y: i32, state: PenState) -> POINTER_TYPE_INFO {
    // SAFETY: POINTER_TYPE_INFO is plain data; all-zero is a valid value.
    let mut info: POINTER_TYPE_INFO = unsafe { std::mem::zeroed() };
    info.r#type = PT_PEN;
    // SAFETY: the union is being initialised as its pen member.
    let pen = unsafe { &mut info.Anonymous.penInfo };
    pen.pointerInfo.pointerType = PT_PEN;
    pen.pointerInfo.pointerFlags = flags;
    pen.pointerInfo.ptPixelLocation = POINT { x, y };
    pen.pointerInfo.ptPixelLocationRaw = POINT { x, y };
    pen.pointerInfo.historyCount = 1;
    pen.penFlags = state.pen_flags;
    pen.penMask = if state.pressure > 0 { PEN_MASK_BASE | PEN_MASK_PRESSURE } else { PEN_MASK_BASE };
    pen.pressure = state.pressure;
    pen.rotation = state.rotation;
    pen.tiltX = state.tilt_x;
    pen.tiltY = state.tilt_y;
    info
}

impl Injector {
    pub fn new(geom: Geometry, rects: Vec<Geometry>) -> Result<Self, String> {
        // POINTER_FEEDBACK_DEFAULT respects the user's pen visualisation
        // settings (keeps the hover cursor dot artists rely on).
        // SAFETY: no pointers involved.
        let device = unsafe { CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT) };
        if device.is_null() {
            return Err(format!("CreateSyntheticPointerDevice failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Self {
            device,
            geom,
            rects,
            in_contact: false,
            range: None,
            last_x: 0,
            last_y: 0,
            hold: PenState::default(),
            last_inject_at: Instant::now(),
            last_fail_log_at: None,
            retried_ok: 0,
        })
    }

    /// Switches the mapping target. Any active contact is released first so
    /// the stroke doesn't teleport across screens. A no-op when nothing
    /// changed (monitor list refreshes must not interrupt a stroke).
    pub fn set_geometry(&mut self, geom: Geometry, rects: Vec<Geometry>) {
        if geom == self.geom && rects == self.rects {
            return;
        }
        self.force_pen_up();
        self.geom = geom;
        self.rects = rects;
    }

    /// Converts normalized u16 coordinates to virtual-screen-relative pixels
    /// inside the mapping target, then snaps points that landed in a dead
    /// zone to the nearest selected monitor.
    fn map_to_screen(&self, nx: u16, ny: u16) -> (i32, i32) {
        map_point(&self.geom, &self.rects, nx, ny)
    }

    /// Translates one pen event into a synthetic pointer frame, maintaining
    /// the Win32 contact state machine.
    pub fn inject(&mut self, ev: &PenEvent) {
        let (mut x, mut y) = self.map_to_screen(ev.x, ev.y);

        let contact = ev.contact();
        let mut flags = match ev.kind {
            EV_DOWN => POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
            EV_MOVE if contact => POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE,
            EV_MOVE | EV_ENTER => POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE,
            EV_UP => POINTER_FLAG_INRANGE | POINTER_FLAG_UP,
            EV_LEAVE => POINTER_FLAG_UPDATE,
            EV_CANCEL if contact => POINTER_FLAG_UP | POINTER_FLAG_CANCEL_AS_SHIPPED,
            EV_CANCEL => POINTER_FLAG_UPDATE | POINTER_FLAG_CANCEL_AS_SHIPPED,
            _ => return, // unknown event type
        };

        let wants_contact = flags & POINTER_FLAG_INCONTACT != 0;
        if wants_contact {
            flags |= if ev.barrel() { POINTER_FLAG_SECONDBUTTON } else { POINTER_FLAG_FIRSTBUTTON };
        }
        flags |= POINTER_FLAG_PRIMARY;

        let mut is_down = flags & POINTER_FLAG_DOWN != 0;
        let is_up = flags & POINTER_FLAG_UP != 0;

        // The pen end can only change out of range. When a sample asks for
        // the other end than the one Windows has, take the pen out and bring
        // it back the right way round before going on. (A tip-first pen that
        // is simply not in range yet needs nothing: any frame brings it in.)
        if flags & POINTER_FLAG_INRANGE != 0 && !is_up {
            let inverted = ev.eraser();
            if self.range.unwrap_or(false) != inverted {
                self.enter_range(x, y, inverted);
            }
        }
        let inverted = self.range == Some(true);

        let mut pen_flags = 0;
        if ev.barrel() {
            pen_flags |= PEN_FLAG_BARREL;
        }
        if inverted {
            // What Windows reports for real hardware: INVERTED while the
            // eraser end is in range, plus ERASER while it touches.
            pen_flags |= if wants_contact { PEN_FLAG_INVERTED | PEN_FLAG_ERASER } else { PEN_FLAG_INVERTED };
        }

        // Pressure is reported only for contact frames that have some; a
        // non-zero client value never rounds down to "none".
        let pressure = if wants_contact && ev.pressure > 0 {
            ((ev.pressure as u32 * WIN_PRESSURE_MAX + 32767) / 65535).max(1)
        } else {
            0
        };

        // The UP frame must sit exactly where the last accepted UPDATE was.
        // iPad pointerup events often land a fraction off the final move.
        if is_up && self.in_contact {
            x = self.last_x;
            y = self.last_y;
        }

        // A DOWN while already in contact, or a hover frame while in contact,
        // means an UP went missing (dropped packet, reconnect). Close the old
        // contact first, at its last accepted position.
        if self.in_contact && (is_down || (!wants_contact && !is_up)) {
            self.inject_pen_up();
        }

        // In-contact UPDATE without a DOWN: promote so Win32 accepts it.
        if !is_down && !is_up && wants_contact && !self.in_contact {
            flags = (flags & !POINTER_FLAG_UPDATE) | POINTER_FLAG_DOWN;
            is_down = true;
        }

        // An UP without an active contact is a no-op for Win32; skip it.
        if is_up && !self.in_contact {
            return;
        }

        let state = PenState {
            pen_flags,
            pressure,
            rotation: (ev.twist % 360) as u32,
            tilt_x: (ev.tilt_x as i32).clamp(-90, 90),
            tilt_y: (ev.tilt_y as i32).clamp(-90, 90),
        };
        let mut frame = pen_frame(flags, x, y, state);

        if !self.inject_frame(&frame) {
            self.log_failure(ev.kind as i32, flags, x, y);
            // Win32 cancels the active contact on a validation failure. Drop
            // our belief, then, if a stroke was in progress, re-establish it
            // right now as a DOWN at this position instead of waiting for the
            // next sample — that keeps the visible gap to a single point.
            self.in_contact = false;
            if wants_contact && !is_down {
                let mut down = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN | POINTER_FLAG_PRIMARY;
                down |= if ev.barrel() { POINTER_FLAG_SECONDBUTTON } else { POINTER_FLAG_FIRSTBUTTON };
                frame.Anonymous.penInfo.pointerInfo.pointerFlags = down;
                if self.inject_frame(&frame) {
                    self.in_contact = true;
                    self.last_x = x;
                    self.last_y = y;
                    self.hold = state;
                }
            }
            return;
        }

        self.last_x = x;
        self.last_y = y;
        if is_down {
            self.in_contact = true;
        } else if is_up {
            self.in_contact = false;
        }
        if self.in_contact {
            self.hold = state;
        }
        // In range keeps the end it entered with; a frame without INRANGE
        // (leave, cancel) takes the pen out.
        self.range = if flags & POINTER_FLAG_INRANGE != 0 { Some(inverted) } else { None };
    }

    /// Takes the pen out of range (ending any contact) and brings it back
    /// hovering at `(x, y)` with the requested end.
    fn enter_range(&mut self, x: i32, y: i32, inverted: bool) {
        self.force_pen_up();
        if self.range.is_some() {
            let leave = pen_frame(POINTER_FLAG_UPDATE | POINTER_FLAG_PRIMARY, x, y, PenState::default());
            self.inject_frame(&leave);
        }
        let state = PenState { pen_flags: if inverted { PEN_FLAG_INVERTED } else { 0 }, ..PenState::default() };
        let hover = pen_frame(POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE | POINTER_FLAG_PRIMARY, x, y, state);
        self.range = self.inject_frame(&hover).then_some(inverted);
    }

    /// Performs the syscall, retrying briefly on transient rejections.
    fn inject_frame(&mut self, frame: &POINTER_TYPE_INFO) -> bool {
        let mut attempt = 0;
        loop {
            // SAFETY: `frame` is a valid POINTER_TYPE_INFO and count is 1 as
            // PT_PEN requires; the device handle is owned by self.
            if unsafe { InjectSyntheticPointerInput(self.device, frame, 1) } != 0 {
                self.last_inject_at = Instant::now();
                if attempt > 0 {
                    self.retried_ok += 1;
                    if self.retried_ok == 1 || self.retried_ok.is_multiple_of(1000) {
                        log!("inject retry absorbed a transient rejection ({} so far)", self.retried_ok);
                    }
                }
                return true;
            }
            if attempt >= 2 {
                return false;
            }
            attempt += 1;
            // SAFETY: no arguments.
            unsafe { SwitchToThread() };
        }
    }

    /// Reports injection errors at most once per second: failures come in
    /// bursts (a UAC prompt rejects everything) and log I/O must never become
    /// the bottleneck of the injection path.
    fn log_failure(&mut self, kind: i32, flags: u32, x: i32, y: i32) {
        let now = Instant::now();
        if self.last_fail_log_at.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
            return;
        }
        self.last_fail_log_at = Some(now);
        log!("inject failed (type={kind} flags=0x{flags:08X} pos=({x},{y}) contact={})", self.in_contact);
    }

    /// Re-injects the last accepted contact frame while the pen is held still.
    pub fn keep_alive(&mut self) {
        if !self.in_contact || self.last_inject_at.elapsed() < CONTACT_KEEP_ALIVE {
            return;
        }

        let mut flags = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE | POINTER_FLAG_PRIMARY;
        flags |= if self.hold.pen_flags & PEN_FLAG_BARREL != 0 { POINTER_FLAG_SECONDBUTTON } else { POINTER_FLAG_FIRSTBUTTON };

        let mut frame = pen_frame(flags, self.last_x, self.last_y, self.hold);
        if self.inject_frame(&frame) {
            return;
        }
        self.log_failure(-1, flags, self.last_x, self.last_y);

        // Windows dropped the contact. The pen is still physically down (we
        // only get here between client events), so re-establish it with a
        // DOWN at the same spot.
        frame.Anonymous.penInfo.pointerInfo.pointerFlags = (flags & !POINTER_FLAG_UPDATE) | POINTER_FLAG_DOWN;
        if !self.inject_frame(&frame) {
            self.in_contact = false;
        }
    }

    /// Releases an active contact, e.g. on disconnect or monitor switch.
    pub fn force_pen_up(&mut self) {
        if self.in_contact {
            self.inject_pen_up();
        }
    }

    fn inject_pen_up(&mut self) {
        let frame = pen_frame(
            POINTER_FLAG_INRANGE | POINTER_FLAG_UP | POINTER_FLAG_PRIMARY,
            self.last_x,
            self.last_y,
            PenState::default(),
        );
        self.inject_frame(&frame);
        self.in_contact = false;
    }

    /// Hovers the pen at the current cursor position and lifts it again: a
    /// no-click, no-movement check that injection works on this machine.
    pub fn self_test(&mut self) -> Result<(), String> {
        let mut cursor = POINT { x: 0, y: 0 };
        // SAFETY: plain out-parameter / no pointers.
        let (origin_x, origin_y) = unsafe {
            if GetCursorPos(&mut cursor) == 0 {
                return Err(format!("GetCursorPos failed: {}", std::io::Error::last_os_error()));
            }
            (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN))
        };
        // Injection space is rebased to the virtual-screen origin.
        let (x, y) = (cursor.x - origin_x, cursor.y - origin_y);

        let hover = pen_frame(POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE | POINTER_FLAG_PRIMARY, x, y, PenState::default());
        if !self.inject_frame(&hover) {
            return Err(format!("hover frame rejected at ({x},{y}): {}", std::io::Error::last_os_error()));
        }
        let leave = pen_frame(POINTER_FLAG_UPDATE | POINTER_FLAG_PRIMARY, x, y, PenState::default());
        if !self.inject_frame(&leave) {
            return Err(format!("leave frame rejected at ({x},{y}): {}", std::io::Error::last_os_error()));
        }
        Ok(())
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.force_pen_up();
        // SAFETY: the handle came from CreateSyntheticPointerDevice and is destroyed once.
        unsafe { DestroySyntheticPointerDevice(self.device) };
    }
}

fn map_point(geom: &Geometry, rects: &[Geometry], nx: u16, ny: u16) -> (i32, i32) {
    let max_x = (geom.width - 1).max(0);
    let max_y = (geom.height - 1).max(0);
    // +32767 rounds to nearest (the divisor is 65535).
    let x = geom.offset_x + ((nx as u32 * max_x as u32 + 32767) / 65535) as i32;
    let y = geom.offset_y + ((ny as u32 * max_y as u32 + 32767) / 65535) as i32;
    let x = x.clamp(geom.offset_x, geom.offset_x + max_x);
    let y = y.clamp(geom.offset_y, geom.offset_y + max_y);

    let mut best = (x, y);
    let mut best_dist = i64::MAX;
    for r in rects {
        let cx = x.clamp(r.offset_x, r.offset_x + (r.width - 1).max(0));
        let cy = y.clamp(r.offset_y, r.offset_y + (r.height - 1).max(0));
        if cx == x && cy == y {
            return (x, y); // inside a real monitor — no snapping needed
        }
        let (dx, dy) = ((cx - x) as i64, (cy - y) as i64);
        let d = dx * dx + dy * dy;
        if d < best_dist {
            best_dist = d;
            best = (cx, cy);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn g(x: i32, y: i32, w: i32, h: i32) -> Geometry {
        Geometry { offset_x: x, offset_y: y, width: w, height: h }
    }

    #[test]
    fn maps_corners_and_centre() {
        let m = g(2160, 1088, 3840, 2160);
        assert_eq!(map_point(&m, &[m], 0, 0), (2160, 1088));
        assert_eq!(map_point(&m, &[m], 65535, 65535), (2160 + 3839, 1088 + 2159));
        assert_eq!(map_point(&m, &[m], 32768, 32768), (2160 + 1920, 1088 + 1080));
    }

    #[test]
    fn snaps_dead_zone_to_nearest_monitor() {
        // Portrait monitor on the left, landscape lower right: the union box
        // has a dead zone above the landscape one.
        let portrait = g(0, 0, 2160, 3840);
        let landscape = g(2160, 1088, 3840, 2160);
        let union = g(0, 0, 6000, 3840);
        let rects = [portrait, landscape];
        // Top-right corner of the union is not on any display.
        let (x, y) = map_point(&union, &rects, 65535, 0);
        assert_eq!((x, y), (5999, 1088));
        // A point inside the portrait monitor is left alone.
        assert_eq!(map_point(&union, &rects, 100, 100), map_point(&union, &[], 100, 100));
    }

    #[test]
    fn pointer_type_info_layout_matches_win32() {
        // x64/ARM64 ABI: 4-byte tag padded to 8, then a union whose largest
        // member is the 144-byte touch info; the pen info is 120 bytes.
        use windows_sys::Win32::UI::Input::Pointer::POINTER_PEN_INFO;
        assert_eq!(size_of::<POINTER_PEN_INFO>(), 120);
        assert_eq!(size_of::<POINTER_TYPE_INFO>(), 152);
    }

    /// End-to-end check against the real OS: draws a pen stroke into a small
    /// window of our own and verifies what Windows delivered to it. Needs an
    /// interactive desktop, so it only runs on request:
    /// `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore = "opens a window on the desktop and injects real pen input into it"]
    fn a_stroke_reaches_a_real_window() {
        use std::cell::RefCell;
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::Input::Pointer::{GetPointerPenInfo, POINTER_PEN_INFO};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
            RegisterClassW, WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE, WNDCLASSW, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE, WindowFromPoint,
        };

        /// One pointer message as the window saw it.
        #[derive(Clone, Copy, Debug)]
        struct Seen {
            msg: u32,
            pointer_flags: u32,
            pen_flags: u32,
            pressure: u32,
            x: i32,
            y: i32,
            /// Samples this message stands for: Windows merges queued updates.
            history: u32,
        }
        thread_local! { static SEEN: RefCell<Vec<Seen>> = const { RefCell::new(Vec::new()) }; }

        unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            if matches!(msg, WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP) {
                let mut info: POINTER_PEN_INFO = unsafe { std::mem::zeroed() };
                if unsafe { GetPointerPenInfo((wparam & 0xFFFF) as u32, &mut info) } != 0 {
                    SEEN.with_borrow_mut(|v| {
                        v.push(Seen {
                            msg,
                            pointer_flags: info.pointerInfo.pointerFlags,
                            pen_flags: info.penFlags,
                            pressure: info.pressure,
                            x: info.pointerInfo.ptPixelLocation.x,
                            y: info.pointerInfo.ptPixelLocation.y,
                            history: info.pointerInfo.historyCount.max(1),
                        })
                    });
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        fn pump(ms: u64) {
            let until = Instant::now() + Duration::from_millis(ms);
            loop {
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                    unsafe { DispatchMessageW(&msg) };
                }
                if Instant::now() >= until {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        crate::platform::init_dpi_awareness();
        let monitors = crate::monitors::enumerate();
        let primary = monitors.iter().find(|m| m.primary).expect("a primary monitor");
        let geom = primary.geometry();

        // A 240 px square near the top-left corner of the primary monitor,
        // whose own origin is (0,0) in screen coordinates.
        const LEFT: i32 = 80;
        const TOP: i32 = 80;
        const SIZE: i32 = 240;
        let class: Vec<u16> = "PipatabStrokeTest\0".encode_utf16().collect();
        let hwnd = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(wndproc);
            wc.hInstance = instance;
            wc.lpszClassName = class.as_ptr();
            assert_ne!(RegisterClassW(&wc), 0, "RegisterClassW");
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                LEFT,
                TOP,
                SIZE,
                SIZE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "CreateWindowExW");
        pump(150);

        // Never inject contact unless our window really is what is under the
        // pen: a tap must not land on somebody else's window.
        let centre = POINT { x: LEFT + SIZE / 2, y: TOP + SIZE / 2 };
        let on_top = unsafe { WindowFromPoint(centre) } == hwnd;
        if !on_top {
            unsafe { DestroyWindow(hwnd) };
            panic!("the test window is covered by another window; nothing was injected");
        }

        // Screen pixel on the primary monitor → the normalized coordinate the
        // client would send for it.
        let norm = |px: i32, size: i32| ((px as i64 * 65535 + (size as i64 - 1) / 2) / (size as i64 - 1)) as u16;
        let ev = |kind: u8, contact: bool, px: i32, py: i32, pressure: u16| PenEvent {
            kind,
            flags: if contact { 1 } else { 0 },
            x: norm(px, geom.width),
            y: norm(py, geom.height),
            pressure,
            tilt_x: 20,
            tilt_y: -10,
            twist: 45,
        };

        let mut inj = Injector::new(geom, vec![geom]).expect("create the pen device");
        let (x0, y0) = (LEFT + 60, TOP + 60);

        // Hover in, touch, draw a diagonal, rest (keep-alive), lift.
        inj.inject(&ev(EV_MOVE, false, x0, y0, 0));
        inj.inject(&ev(EV_DOWN, true, x0, y0, 20000));
        for i in 1..=12 {
            inj.inject(&ev(EV_MOVE, true, x0 + i * 8, y0 + i * 8, 32768));
        }
        assert!(inj.in_contact, "contact was not established");
        let rest_until = Instant::now() + Duration::from_millis(150);
        while Instant::now() < rest_until {
            inj.keep_alive();
            pump(5);
        }
        assert!(inj.in_contact, "contact was lost while resting");
        // A pointerup a few pixels off the last move, as an iPad reports it.
        inj.inject(&ev(EV_UP, false, x0 + 99, y0 + 97, 0));
        assert!(!inj.in_contact);
        pump(150);

        let stroke: Vec<Seen> = SEEN.with_borrow_mut(std::mem::take);
        let downs: Vec<_> = stroke.iter().filter(|s| s.msg == WM_POINTERDOWN).collect();
        let ups: Vec<_> = stroke.iter().filter(|s| s.msg == WM_POINTERUP).collect();
        let contact_moves: Vec<_> = stroke
            .iter()
            .filter(|s| s.msg == WM_POINTERUPDATE && s.pointer_flags & POINTER_FLAG_INCONTACT != 0)
            .collect();
        let contact_samples: u32 = contact_moves.iter().map(|s| s.history).sum();
        println!(
            "stroke: {} down, {} contact samples in {} updates, {} up, {} messages in all; retries absorbed: {}",
            downs.len(),
            contact_samples,
            contact_moves.len(),
            ups.len(),
            stroke.len(),
            inj.retried_ok
        );

        // A second contact ended the way the client ends one when the page
        // hides: a cancel sample without the contact flag.
        inj.inject(&ev(EV_DOWN, true, x0, y0, 20000));
        inj.inject(&ev(EV_MOVE, true, x0 + 10, y0 + 10, 30000));
        inj.inject(&ev(EV_CANCEL, false, x0 + 10, y0 + 10, 0));
        let cancelled_cleanly = !inj.in_contact;
        pump(150);
        let cancel: Vec<Seen> = SEEN.with_borrow_mut(std::mem::take);
        let cancel_ups = cancel.iter().filter(|s| s.msg == WM_POINTERUP).count();
        // Is the cancel frame itself something Windows accepts?
        let cancel_frame = pen_frame(
            POINTER_FLAG_UPDATE | POINTER_FLAG_CANCEL_AS_SHIPPED | POINTER_FLAG_PRIMARY,
            geom.offset_x + x0,
            geom.offset_y + y0,
            PenState::default(),
        );
        println!("cancel: pen released = {cancelled_cleanly}, ups seen = {cancel_ups}, bare cancel frame accepted = {}", inj.inject_frame(&cancel_frame));

        // Eraser end: a contact that arrives with no hover before it, as a
        // browser reports one. Then the tip again.
        let mut eraser_down = ev(EV_DOWN, true, x0, y0, 20000);
        eraser_down.flags |= 0b100;
        let mut eraser_move = ev(EV_MOVE, true, x0 + 8, y0 + 8, 20000);
        eraser_move.flags |= 0b100;
        inj.inject(&eraser_down);
        inj.inject(&eraser_move);
        inj.inject(&ev(EV_UP, false, x0 + 8, y0 + 8, 0));
        pump(150);
        let erase: Vec<Seen> = SEEN.with_borrow_mut(std::mem::take);
        let erase_downs: Vec<u32> = erase.iter().filter(|s| s.msg == WM_POINTERDOWN).map(|s| s.pen_flags).collect();
        let erase_ups = erase.iter().filter(|s| s.msg == WM_POINTERUP).count();
        println!("eraser: pen flags on down = {erase_downs:?}, ups = {erase_ups}");

        inj.inject(&ev(EV_MOVE, false, x0, y0, 0));
        inj.inject(&ev(EV_DOWN, true, x0, y0, 20000));
        inj.inject(&ev(EV_UP, false, x0, y0, 0));
        inj.inject(&ev(EV_LEAVE, false, x0, y0, 0));
        assert_eq!(inj.range, None, "a leave takes the pen out of range");
        pump(150);
        let tip: Vec<Seen> = SEEN.with_borrow_mut(std::mem::take);
        let tip_downs: Vec<u32> = tip.iter().filter(|s| s.msg == WM_POINTERDOWN).map(|s| s.pen_flags).collect();
        println!("tip after eraser: pen flags on down = {tip_downs:?}");

        drop(inj);
        unsafe { DestroyWindow(hwnd) };

        assert_eq!(downs.len(), 1, "exactly one pen-down: {stroke:?}");
        assert_eq!(ups.len(), 1, "exactly one pen-up: {stroke:?}");
        assert!(contact_samples >= 12, "all 12 moves plus keep-alives must arrive, got {contact_samples}");
        assert!(contact_samples > 12, "resting in contact must produce keep-alive frames");
        // 20000/65535 and 32768/65535 of the 0..1024 range.
        assert_eq!(downs[0].pressure, 313);
        assert!(contact_moves.iter().any(|s| s.pressure == 512), "pressure 0.5 must arrive as 512");
        let last = contact_moves.last().unwrap();
        assert_eq!((last.x, last.y), (x0 + 96, y0 + 96), "the stroke must end where the last move was");
        assert_eq!((ups[0].x, ups[0].y), (last.x, last.y), "pen-up must reuse the last accepted position");
        assert!(cancelled_cleanly, "a cancel must release the pen");
        assert_eq!(cancel_ups, 1, "a cancel must lift the pen exactly once");
        assert_eq!(erase_downs, [PEN_FLAG_INVERTED | PEN_FLAG_ERASER], "the eraser end must reach the window as an eraser");
        assert_eq!(erase_ups, 1, "the eraser stroke must end exactly once");
        assert_eq!(tip_downs, [0], "the tip must draw again after the eraser was used");
    }
}
