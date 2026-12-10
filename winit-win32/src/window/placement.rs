//! Where a top-level window given a position is created: on the monitor that holds the position,
//! at that monitor's DPI, with its size and frame for that DPI.
//!
//! A window created where Windows puts a new one (`CW_USEDEFAULT`) and moved to its position
//! afterwards gets the DPI of the default monitor first. When the position is on a monitor of
//! another DPI, the move brings `WM_DPICHANGED`, and the window is rescaled to keep its logical
//! size: a physical size comes back multiplied by the ratio of the two DPIs, and the frame
//! Windows suggests for the new DPI leaves the surface off by however much the frame's thickness
//! does not scale. Created at its rectangle on the right monitor, the window has that monitor's
//! DPI from the start and is never moved.

use dpi::{PhysicalPosition, PhysicalSize, Position};
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromRect,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CAPTION, WS_SIZEBOX,
};
use winit_common::placement::{DesktopUnit, MonitorArea, monitor_holding};
use winit_core::monitor::MonitorHandleProvider;
use winit_core::window::WindowAttributes;

use crate::dpi::{dpi_to_scale_factor, get_monitor_dpi, system_dpi};
use crate::{monitor, util};

/// The DPI of `monitor`: the system's where the system has no DPI per monitor.
fn monitor_dpi(monitor: HMONITOR) -> u32 {
    get_monitor_dpi(monitor).unwrap_or_else(system_dpi)
}

/// The desktop's monitors, the primary monitor first, then the others in the order Windows lists
/// them: a logical position that lands on the primary monitor at its scale factor is placed there,
/// as a window created on the primary monitor and moved to that position was. Each monitor is read
/// once; one gone since Windows listed it is left out.
pub(super) fn desktop_monitors() -> Vec<MonitorArea> {
    let primary = monitor::primary_monitor();
    let monitors = primary_first(monitor::available_monitors().into(), &primary);
    monitors
        .iter()
        .filter_map(|monitor| {
            let hmonitor = monitor.native_id() as usize as HMONITOR;
            let rect = monitor::get_monitor_info(hmonitor).ok()?.monitorInfo.rcMonitor;
            Some(MonitorArea {
                x: rect.left.into(),
                y: rect.top.into(),
                width: (rect.right - rect.left).into(),
                height: (rect.bottom - rect.top).into(),
                scale_factor: dpi_to_scale_factor(monitor_dpi(hmonitor)),
            })
        })
        .collect()
}

/// `monitors` with `primary` moved to the front, the others in their order.
pub(super) fn primary_first<M: PartialEq>(mut monitors: Vec<M>, primary: &M) -> Vec<M> {
    if let Some(index) = monitors.iter().position(|monitor| monitor == primary) {
        let primary = monitors.remove(index);
        monitors.insert(0, primary);
    }
    monitors
}

/// The top-left corner of the frame of a window created at `position`, in physical pixels.
/// `monitors` are the desktop's ([`desktop_monitors`]), the primary first.
///
/// A physical position is the corner. A logical position is converted at the scale factor of the
/// monitor it lands on at that scale factor ([`monitor_holding`]), the primary monitor's first;
/// one that lands on no monitor at the primary monitor's.
pub(super) fn creation_corner(
    position: Position,
    monitors: &[MonitorArea],
) -> PhysicalPosition<i32> {
    let holder = monitor_holding(position, DesktopUnit::Physical, monitors).unwrap_or(0);
    let scale_factor = monitors.get(holder).map_or(1.0, |monitor| monitor.scale_factor);
    position.to_physical(scale_factor)
}

/// The rectangle a window is created with, its frame's top-left at `corner`, its size the outer
/// size `outer_size` gives for a DPI. `corner_dpi` is the DPI of the monitor that holds `corner`,
/// and `dpi_at` gives the DPI of the monitor that holds a rectangle.
///
/// Windows gives a window the DPI of the monitor it is on, the one "that has the largest area of
/// intersection with the bounding rectangle" of the window (`MonitorFromWindow`). The size is
/// taken at a DPI the rectangle it makes is mostly on a monitor of, the corner kept: the DPI of
/// the monitor that holds the corner, if the rectangle at it is mostly on a monitor of that DPI;
/// else the DPI of the monitor that rectangle is mostly on, and so on from DPI to DPI until one
/// is. If that comes back to a DPI already tried, none of those is (a window across the edge of
/// two monitors, smaller at one DPI and larger at the other, can be mostly on the other monitor
/// at either size): the corner's DPI is kept, and the size request after creation applies the
/// surface size at the DPI the window gets, which resizes it.
pub(super) fn creation_rect(
    corner: PhysicalPosition<i32>,
    corner_dpi: u32,
    outer_size: impl Fn(u32) -> PhysicalSize<u32>,
    dpi_at: impl Fn(&RECT) -> u32,
) -> RECT {
    let rect = |dpi: u32| {
        let size = outer_size(dpi);
        RECT {
            left: corner.x,
            top: corner.y,
            right: corner.x.saturating_add(size.width as i32),
            bottom: corner.y.saturating_add(size.height as i32),
        }
    };
    // Each DPI is tried once: the monitors' DPIs are finitely many.
    let mut tried = Vec::new();
    let mut dpi = corner_dpi;
    loop {
        let at = rect(dpi);
        let mostly = dpi_at(&at);
        if mostly == dpi {
            return at;
        }
        tried.push(dpi);
        if tried.contains(&mostly) {
            return rect(corner_dpi);
        }
        dpi = mostly;
    }
}

/// The DPI of the monitor that holds `corner`, or of the one nearest to it.
pub(super) fn dpi_at_point(corner: PhysicalPosition<i32>) -> u32 {
    let point = POINT { x: corner.x, y: corner.y };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    monitor_dpi(monitor)
}

/// The DPI of the monitor that has the largest area of intersection with `rect`, or of the one
/// nearest to it.
pub(super) fn dpi_at_rect(rect: &RECT) -> u32 {
    let monitor = unsafe { MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST) };
    monitor_dpi(monitor)
}

/// The outer size of a window whose surface is `size`, at `dpi`: its frame added as
/// `AdjustWindowRectExForDpi` gives it for `style`, `ex_style` and a menu, as
/// `WindowFlags::adjust_rect` gives an existing window's. An undecorated window has no frame: its
/// `WM_NCCALCSIZE` makes the whole window its client area.
pub(super) fn outer_size(
    size: PhysicalSize<u32>,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    decorated: bool,
    has_menu: bool,
    dpi: u32,
) -> PhysicalSize<u32> {
    let mut rect = RECT { left: 0, top: 0, right: size.width as i32, bottom: size.height as i32 };
    let mut frame_style = style;
    if !decorated {
        frame_style &= !(WS_CAPTION | WS_SIZEBOX);
    }
    let has_menu = has_menu.into();
    unsafe {
        match *util::ADJUST_WINDOW_RECT_EX_FOR_DPI {
            Some(adjust) => adjust(&mut rect, frame_style, has_menu, ex_style, dpi),
            None => AdjustWindowRectEx(&mut rect, frame_style, has_menu, ex_style),
        }
    };
    PhysicalSize::new((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32)
}

/// The outer size of a window created with `attributes` at `dpi`: its surface size, the requested
/// size clamped to its limits at that DPI's scale factor (`initial_surface_size`), with its frame
/// ([`outer_size`]).
pub(super) fn creation_outer_size(
    attributes: &WindowAttributes,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    decorated: bool,
    has_menu: bool,
    dpi: u32,
) -> PhysicalSize<u32> {
    let scale_factor = dpi_to_scale_factor(dpi);
    let size = super::initial_surface_size(attributes, scale_factor);
    outer_size(size.to_physical(scale_factor), style, ex_style, decorated, has_menu, dpi)
}
