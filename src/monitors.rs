//! Display enumeration: geometry for mapping pen coordinates, plus friendly
//! names for the client's monitor picker.

use std::collections::HashMap;

use serde::Serialize;
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows_sys::core::BOOL;

/// One display: identity for the client UI plus the geometry needed to map
/// normalized pen coordinates into injection coordinates.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Monitor {
    /// GDI device name, e.g. `\\.\DISPLAY1` — stable across reconnects.
    pub id: String,
    /// Friendly name, e.g. "DELL U2720Q".
    pub name: String,
    pub width: i32,
    pub height: i32,
    /// Position relative to the virtual-screen origin (always >= 0).
    pub left: i32,
    pub top: i32,
    pub primary: bool,
}

impl Monitor {
    /// The monitor's rectangle in injection space. InjectSyntheticPointerInput
    /// takes coordinates relative to the top-left of the virtual screen (the
    /// bounding box of all monitors) — NOT primary-origin screen coordinates —
    /// which is exactly how `left`/`top` are stored.
    pub fn geometry(&self) -> Geometry {
        Geometry { offset_x: self.left, offset_y: self.top, width: self.width, height: self.height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Geometry {
    pub offset_x: i32,
    pub offset_y: i32,
    pub width: i32,
    pub height: i32,
}

struct RawMonitor {
    device: String,
    rect: RECT,
    primary: bool,
}

fn utf16_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

unsafe extern "system" fn enum_proc(monitor: HMONITOR, _hdc: HDC, _clip: *mut RECT, data: LPARAM) -> BOOL {
    // SAFETY: `data` is the `&mut Vec<RawMonitor>` passed by enumerate(), which
    // outlives the synchronous EnumDisplayMonitors call.
    let out = unsafe { &mut *(data as *mut Vec<RawMonitor>) };
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: cbSize announces the EX layout, so the MONITORINFO* cast is the documented usage.
    if unsafe { GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) } != 0 {
        out.push(RawMonitor {
            device: utf16_to_string(&info.szDevice),
            rect: info.monitorInfo.rcMonitor,
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    1 // continue enumeration
}

fn raw_monitors() -> Vec<RawMonitor> {
    let mut raw: Vec<RawMonitor> = Vec::new();
    // SAFETY: enum_proc only touches `raw` during this call.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            &mut raw as *mut Vec<RawMonitor> as LPARAM,
        );
    }
    raw
}

/// A cheap fingerprint of the display layout (device, rectangle, primary),
/// for noticing that it changed without the cost of a full enumeration.
pub fn layout() -> Vec<(String, [i32; 4], bool)> {
    let mut layout: Vec<_> = raw_monitors()
        .into_iter()
        .map(|m| (m.device, [m.rect.left, m.rect.top, m.rect.right, m.rect.bottom], m.primary))
        .collect();
    layout.sort();
    layout
}

/// Lists all active displays, primary first, with positions rebased to the
/// virtual-screen origin.
pub fn enumerate() -> Vec<Monitor> {
    let mut raw = raw_monitors();
    if raw.is_empty() {
        return Vec::new();
    }

    let virtual_left = raw.iter().map(|m| m.rect.left).min().unwrap_or(0);
    let virtual_top = raw.iter().map(|m| m.rect.top).min().unwrap_or(0);

    // Stable sort: primary first, then left-to-right, then top-to-bottom.
    raw.sort_by(|a, b| {
        b.primary.cmp(&a.primary).then(a.rect.left.cmp(&b.rect.left)).then(a.rect.top.cmp(&b.rect.top))
    });

    let friendly = friendly_names();

    // Identical models produce identical friendly names; number the
    // duplicates so the picker stays unambiguous.
    let mut name_count: HashMap<String, u32> = HashMap::new();
    raw.iter()
        .enumerate()
        .map(|(i, m)| {
            let mut name = friendly.get(&m.device).cloned().unwrap_or_else(|| fallback_name(&m.device, i));
            let n = name_count.entry(name.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                name = format!("{name} ({n})");
            }
            Monitor {
                id: m.device.clone(),
                name,
                width: m.rect.right - m.rect.left,
                height: m.rect.bottom - m.rect.top,
                left: m.rect.left - virtual_left,
                top: m.rect.top - virtual_top,
                primary: m.primary,
            }
        })
        .collect()
}

fn fallback_name(device: &str, index: usize) -> String {
    match device.strip_prefix(r"\\.\DISPLAY").and_then(|n| n.parse::<u32>().ok()) {
        Some(n) => format!("Display {n}"),
        None => format!("Display {}", index + 1),
    }
}

/// Maps GDI device names (`\\.\DISPLAY1`) to EDID friendly names
/// ("DELL U2720Q") via QueryDisplayConfig. Best-effort: empty on any failure.
fn friendly_names() -> HashMap<String, String> {
    let mut names = HashMap::new();

    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: plain out-parameters.
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) } != 0
        || path_count == 0
    {
        return names;
    }

    // SAFETY: both structs are plain data; all-zero is a valid value.
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = vec![unsafe { std::mem::zeroed() }; path_count as usize];
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![unsafe { std::mem::zeroed() }; mode_count.max(1) as usize];
    // SAFETY: the counts describe the buffers' real capacities.
    let status = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return names;
    }

    for path in paths.iter().take(path_count as usize) {
        // SAFETY: plain data, zero-initialised then given a correct header.
        let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { std::mem::zeroed() };
        src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        src.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        src.header.adapterId = path.sourceInfo.adapterId;
        src.header.id = path.sourceInfo.id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut src.header) } != 0 {
            continue;
        }

        let mut tgt: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { std::mem::zeroed() };
        tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        tgt.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
        tgt.header.adapterId = path.targetInfo.adapterId;
        tgt.header.id = path.targetInfo.id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut tgt.header) } != 0 {
            continue;
        }

        let gdi_name = utf16_to_string(&src.viewGdiDeviceName);
        let mut friendly = utf16_to_string(&tgt.monitorFriendlyDeviceName);
        if friendly.is_empty() && tgt.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL {
            friendly = "Built-in Display".to_string();
        }
        if !gdi_name.is_empty() && !friendly.is_empty() {
            names.insert(gdi_name, friendly);
        }
    }
    names
}

/// The mapping target for a set of monitor IDs.
pub struct Selection {
    /// Union bounding box — what the pad area maps onto.
    pub union: Geometry,
    /// Individual monitor rectangles, for dead-zone clamping in L-shaped layouts.
    pub rects: Vec<Geometry>,
    /// The IDs that were actually found, in request order, without duplicates.
    pub ids: Vec<String>,
}

/// Resolves monitor IDs into a mapping target. Unknown IDs are dropped; an
/// empty result falls back to the primary monitor.
pub fn selection(monitors: &[Monitor], ids: &[String]) -> Selection {
    let mut selected: Vec<&Monitor> = Vec::new();
    for id in ids {
        if selected.iter().any(|m| &m.id == id) {
            continue;
        }
        if let Some(m) = monitors.iter().find(|m| &m.id == id) {
            selected.push(m);
        }
    }
    if selected.is_empty() {
        match monitors.first() {
            Some(first) => selected.push(first),
            None => {
                return Selection {
                    union: Geometry { offset_x: 0, offset_y: 0, width: 1920, height: 1080 },
                    rects: Vec::new(),
                    ids: Vec::new(),
                };
            }
        }
    }

    let min_l = selected.iter().map(|m| m.left).min().unwrap_or(0);
    let min_t = selected.iter().map(|m| m.top).min().unwrap_or(0);
    let max_r = selected.iter().map(|m| m.left + m.width).max().unwrap_or(0);
    let max_b = selected.iter().map(|m| m.top + m.height).max().unwrap_or(0);

    Selection {
        union: Geometry { offset_x: min_l, offset_y: min_t, width: max_r - min_l, height: max_b - min_t },
        rects: selected.iter().map(|m| m.geometry()).collect(),
        ids: selected.iter().map(|m| m.id.clone()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(id: &str, left: i32, top: i32, w: i32, h: i32) -> Monitor {
        Monitor { id: id.into(), name: id.into(), width: w, height: h, left, top, primary: false }
    }

    #[test]
    fn selection_falls_back_to_first_monitor() {
        let mons = [mon("a", 2160, 1088, 3840, 2160), mon("b", 0, 0, 2160, 3840)];
        let s = selection(&mons, &["nope".to_string()]);
        assert_eq!(s.ids, ["a"]);
        assert_eq!(s.union, mons[0].geometry());
    }

    #[test]
    fn selection_unions_and_dedups() {
        let mons = [mon("a", 2160, 1088, 3840, 2160), mon("b", 0, 0, 2160, 3840)];
        let ids = ["b".to_string(), "a".to_string(), "b".to_string()];
        let s = selection(&mons, &ids);
        assert_eq!(s.ids, ["b", "a"]);
        assert_eq!(s.rects.len(), 2);
        assert_eq!(s.union, Geometry { offset_x: 0, offset_y: 0, width: 6000, height: 3840 });
    }

    #[test]
    fn fallback_names() {
        assert_eq!(fallback_name(r"\\.\DISPLAY3", 0), "Display 3");
        assert_eq!(fallback_name("weird", 1), "Display 2");
    }
}
