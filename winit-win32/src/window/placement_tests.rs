//! Where a top-level window given a position is created: the corner a logical position converts
//! to, the DPI its size and frame are taken at, and the frame for a DPI, computed for desktops of
//! mixed DPIs; and real windows created on each monitor of the machine's desktop, at their
//! rectangle and their monitor's DPI from `WM_CREATE` on, never moved there afterwards.

use std::cell::Cell;
use std::ptr;
use std::rc::Rc;

use dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize, Position, Size};
use windows_sys::Win32::Foundation::RECT;
use winit_common::placement::MonitorArea;
use winit_core::window::{Window as _, WindowAttributes};

use super::placement::{
    creation_corner, creation_outer_size, creation_rect, outer_size, primary_first,
};
use crate::bands::trace::{self, Call};
use crate::dpi::hwnd_dpi;
use crate::test_support as ts;
use crate::util::{self, WindowArea};
use crate::window_state::WindowFlags;

/// The styles winit creates a decorated, resizable top-level window with.
fn decorated_styles() -> (u32, u32) {
    let flags = WindowFlags::MARKER_DECORATIONS
        | WindowFlags::RESIZABLE
        | WindowFlags::MINIMIZABLE
        | WindowFlags::MAXIMIZABLE
        | WindowFlags::CLOSABLE;
    flags.to_window_styles()
}

/// `size` with the frame `AdjustWindowRectExForDpi` gives the styles at `dpi`: the reference the
/// computed checks compare with.
fn adjusted(
    size: PhysicalSize<u32>,
    (style, ex_style): (u32, u32),
    menu: bool,
    dpi: u32,
) -> PhysicalSize<u32> {
    let adjust = util::ADJUST_WINDOW_RECT_EX_FOR_DPI.expect("gate: AdjustWindowRectExForDpi");
    let mut rect = RECT { left: 0, top: 0, right: size.width as i32, bottom: size.height as i32 };
    let done = unsafe { adjust(&mut rect, style, menu.into(), ex_style, dpi) };
    assert_ne!(done, 0, "gate: AdjustWindowRectExForDpi");
    PhysicalSize::new((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32)
}

/// **The outer size is the surface plus the frame for the DPI given**, whatever the DPI of the
/// machine's monitors: `AdjustWindowRectExForDpi`'s frame for the styles at 96, 120, 144 and 192
/// DPI, with and without a menu; an undecorated window has none. Instrument: the frame at 192 DPI
/// is larger than at 96. Plant: the frame at the system DPI, `AdjustWindowRectEx` (red: a frame of
/// the wrong size at every DPI but the system's).
#[test]
fn the_outer_size_adds_the_frame_for_the_dpi_given() {
    let styles = decorated_styles();
    let size = PhysicalSize::new(640, 480);
    for dpi in [96, 120, 144, 192] {
        for menu in [false, true] {
            let expected = adjusted(size, styles, menu, dpi);
            assert_eq!(outer_size(size, styles.0, styles.1, true, menu, dpi), expected, "{dpi}");
        }
        assert_eq!(outer_size(size, styles.0, styles.1, false, false, dpi), size, "{dpi}");
    }
    let (at_96, at_192) = (adjusted(size, styles, false, 96), adjusted(size, styles, false, 192));
    assert!(at_192.width > at_96.width && at_192.height > at_96.height, "instrument");
}

/// A synthetic monitor: its rectangle in physical pixels, and its DPI.
#[derive(Clone, Copy)]
struct Monitor {
    rect: RECT,
    dpi: u32,
}

fn monitor(left: i32, top: i32, width: i32, height: i32, dpi: u32) -> Monitor {
    Monitor { rect: RECT { left, top, right: left + width, bottom: top + height }, dpi }
}

fn intersection(a: &RECT, b: &RECT) -> i64 {
    let width = (a.right.min(b.right) - a.left.max(b.left)).max(0) as i64;
    let height = (a.bottom.min(b.bottom) - a.top.max(b.top)).max(0) as i64;
    width * height
}

/// The DPI of the monitor that has the largest area of intersection with `rect`, as
/// `MonitorFromRect` picks it; one that intersects none is not asked for here.
fn dpi_at(monitors: &[Monitor], rect: &RECT) -> u32 {
    let (area, monitor) = monitors
        .iter()
        .map(|monitor| (intersection(&monitor.rect, rect), monitor))
        .max_by_key(|(area, _)| *area)
        .unwrap();
    assert!(area > 0, "gate: the rectangle is on a monitor");
    monitor.dpi
}

fn rect_at(corner: PhysicalPosition<i32>, size: PhysicalSize<u32>) -> RECT {
    RECT {
        left: corner.x,
        top: corner.y,
        right: corner.x + size.width as i32,
        bottom: corner.y + size.height as i32,
    }
}

/// A rectangle's left, top, right and bottom edges.
fn edges(rect: &RECT) -> (i32, i32, i32, i32) {
    (rect.left, rect.top, rect.right, rect.bottom)
}

/// **A window is created with its size and frame at the DPI of the monitor that holds it**, its
/// size the requested one clamped to its limits at that DPI (`creation_outer_size`, the size
/// `init` creates a window with), on desktops of two DPIs computed here. On a 1920x1080 monitor at
/// 96 DPI with a 2880x1620 one at 144 DPI to its right, a 640x480 logical surface:
/// - with its corner on the 144-DPI monitor, is 960x720 with the frame at 144 DPI;
/// - with its corner on the 96-DPI monitor, 220 pixels from the edge, makes a rectangle mostly on
///   the 144-DPI monitor at 96 DPI: it takes 144 DPI, the corner kept;
/// - with its corner well inside the 96-DPI monitor, is 640x480 with the frame at 96 DPI;
/// - with a minimum of 800x600 logical, is 1200x900 on the 144-DPI monitor.
///
/// A 1000x700 physical surface 70 pixels from the edge keeps its size, with the frame at 144 DPI.
/// A window across the edge of a 192-DPI monitor and a 96-DPI one to its right, mostly on the
/// 96-DPI one at 192 DPI and mostly on the 192-DPI one at 96 DPI, has no DPI of its own: the
/// corner's is kept. A window across three monitors at 96, 144 and 192 DPI, mostly on the next
/// one at each of the first two DPIs, takes the third. Plants: every size taken at the first
/// monitor's DPI, where a window created by default and moved was sized (red: the first two cases
/// at 96 DPI); the size taken at the corner's DPI alone (red: the second case at 96 DPI); the DPI
/// the rectangle at the corner's is mostly on, taken without checking that its own rectangle is
/// on a monitor of that DPI (red: the windows across the edge at 96 DPI); two DPIs tried at most
/// (red: the window across three monitors at 96 DPI); the requested size converted at 96 DPI
/// whatever the DPI (red: the first case 640x480).
#[test]
fn a_window_s_size_and_frame_are_taken_at_the_dpi_of_the_monitor_holding_it() {
    let monitors = [monitor(0, 0, 1920, 1080, 96), monitor(1920, 0, 2880, 1620, 144)];
    let styles = decorated_styles();
    let outer_at = |attributes: WindowAttributes, decorated: bool| {
        move |dpi: u32| creation_outer_size(&attributes, styles.0, styles.1, decorated, false, dpi)
    };
    let surface = |size: Size| WindowAttributes::default().with_surface_size(size);
    let logical = surface(LogicalSize::new(640.0, 480.0).into());
    let physical = surface(PhysicalSize::new(1000, 700).into());
    let clamped = surface(LogicalSize::new(640.0, 480.0).into())
        .with_min_surface_size(LogicalSize::new(800.0, 600.0));
    let corner_dpi = |corner: PhysicalPosition<i32>| {
        dpi_at(&monitors, &rect_at(corner, PhysicalSize::new(1, 1)))
    };
    let logical_at_144 = adjusted(PhysicalSize::new(960, 720), styles, false, 144);
    let logical_at_96 = adjusted(PhysicalSize::new(640, 480), styles, false, 96);
    let physical_at_144 = adjusted(PhysicalSize::new(1000, 700), styles, false, 144);
    let clamped_at_144 = adjusted(PhysicalSize::new(1200, 900), styles, false, 144);
    let cases = [
        ("on the 144-DPI monitor", PhysicalPosition::new(2100, 100), &logical, logical_at_144),
        ("across, mostly at 144 DPI", PhysicalPosition::new(1700, 100), &logical, logical_at_144),
        ("on the 96-DPI monitor", PhysicalPosition::new(100, 100), &logical, logical_at_96),
        ("physical", PhysicalPosition::new(1850, 100), &physical, physical_at_144),
        ("clamped", PhysicalPosition::new(2100, 100), &clamped, clamped_at_144),
    ];
    for (case, corner, attributes, expected) in cases {
        let dpi_at_rect = |rect: &RECT| dpi_at(&monitors, rect);
        let outer = outer_at(attributes.clone(), true);
        let rect = creation_rect(corner, corner_dpi(corner), outer, dpi_at_rect);
        assert_eq!(edges(&rect), edges(&rect_at(corner, expected)), "{case}");
    }
    // The second case's rectangle at 96 DPI is mostly on the 144-DPI monitor.
    let at_96 = rect_at(PhysicalPosition::new(1700, 100), outer_at(logical.clone(), true)(96));
    assert_eq!(dpi_at(&monitors, &at_96), 144, "gate: the second case straddles");

    // Windows across the edge with no DPI of their own, a 192-DPI monitor and a 96-DPI one to its
    // right, undecorated: a 200x150 logical surface at x = 3700 beside a 3840-pixel monitor (at 192
    // DPI 400 wide, 140 pixels on the first monitor and 260 on the second; at 96 DPI 200 wide, 140
    // and 60), and a 400x300 one at x = 1620 beside a 1920-pixel monitor (at 192 DPI 800 wide, 300
    // and 500; at 96 DPI 400 wide, 300 and 100).
    let cases = [
        (3840, PhysicalPosition::new(3700, 100), LogicalSize::new(200.0, 150.0)),
        (1920, PhysicalPosition::new(1620, 100), LogicalSize::new(400.0, 300.0)),
    ];
    for (edge_x, corner, size) in cases {
        let edge = [monitor(0, 0, edge_x, 2160, 192), monitor(edge_x, 0, 1920, 1080, 96)];
        let attributes = surface(size.into());
        let rect = creation_rect(corner, 192, outer_at(attributes, false), |r| dpi_at(&edge, r));
        let at_192 = rect_at(corner, size.to_physical(2.0));
        let at_96 = rect_at(corner, size.to_physical(1.0));
        assert_eq!(dpi_at(&edge, &at_192), 96, "gate: at 192 DPI mostly on the 96-DPI monitor");
        assert_eq!(dpi_at(&edge, &at_96), 192, "gate: at 96 DPI mostly on the 192-DPI monitor");
        assert_eq!(edges(&rect), edges(&at_192), "across the edge at {corner:?}: the corner's DPI");
    }

    // A window across three monitors, at 96, 144 and 192 DPI from left to right, the middle one
    // 720 pixels wide, undecorated: a 1200x100 logical surface 100 pixels before the first edge is
    // mostly on the 144-DPI monitor at 96 DPI (100, 720 and 380 pixels), mostly on the 192-DPI one
    // at 144 DPI (100, 720 and 980), and mostly on that one at 192 DPI (100, 720 and 1580): it
    // takes 192 DPI, the corner kept.
    let three = [
        monitor(0, 0, 1920, 2160, 96),
        monitor(1920, 0, 720, 2160, 144),
        monitor(2640, 0, 3840, 2160, 192),
    ];
    let (corner, size) = (PhysicalPosition::new(1820, 100), LogicalSize::new(1200.0, 100.0));
    let outer = outer_at(surface(size.into()), false);
    let rect = creation_rect(corner, 96, outer, |r| dpi_at(&three, r));
    for (dpi, mostly) in [(96, 144), (144, 192), (192, 192)] {
        let at = rect_at(corner, size.to_physical(f64::from(dpi) / 96.0));
        assert_eq!(dpi_at(&three, &at), mostly, "gate: at {dpi} DPI mostly on {mostly} DPI");
    }
    let at_192 = rect_at(corner, size.to_physical(2.0));
    assert_eq!(edges(&rect), edges(&at_192), "across three monitors: 192 DPI");
}

fn area(x: f64, y: f64, width: f64, height: f64, scale_factor: f64) -> MonitorArea {
    MonitorArea { x, y, width, height, scale_factor }
}

/// **A logical position is converted at the scale factor of the monitor it lands on at that scale
/// factor, the primary monitor's first**; a physical one is the corner as it is. On a 1920x1080
/// primary at scale 1 with a 2880x1620 monitor at scale 1.5 to its right: (1500, 200) lands on
/// both, and the primary's scale is kept, as a window created on the primary and moved there had;
/// (2000, 200) lands only on the second, at (3000, 300); (4000, 2000) on none, and takes the
/// primary's scale. On a 2880x1620 primary at scale 1.5 with a 1920x1080 monitor at scale 1 to
/// its left, (-1000, 100) lands only on that monitor, at (-1000, 100). Plant: every logical
/// position converted at the primary's scale (red: (2000, 200) at (2000, 200), and (-1000, 100)
/// at (-1500, 150)).
#[test]
fn a_logical_position_is_converted_at_the_scale_of_the_monitor_it_lands_on() {
    let desktop = [area(0.0, 0.0, 1920.0, 1080.0, 1.0), area(1920.0, 0.0, 2880.0, 1620.0, 1.5)];
    let corner = |position: Position| creation_corner(position, &desktop);
    let logical = |x, y| Position::from(LogicalPosition::new(x, y));
    assert_eq!(corner(PhysicalPosition::new(2100, 100).into()), PhysicalPosition::new(2100, 100));
    assert_eq!(corner(logical(1000.0, 500.0)), PhysicalPosition::new(1000, 500));
    assert_eq!(corner(logical(1500.0, 200.0)), PhysicalPosition::new(1500, 200));
    assert_eq!(corner(logical(2000.0, 200.0)), PhysicalPosition::new(3000, 300));
    assert_eq!(corner(logical(4000.0, 2000.0)), PhysicalPosition::new(4000, 2000));

    let desktop = [area(0.0, 0.0, 2880.0, 1620.0, 1.5), area(-1920.0, 0.0, 1920.0, 1080.0, 1.0)];
    let corner = |position: Position| creation_corner(position, &desktop);
    assert_eq!(corner(logical(-1000.0, 100.0)), PhysicalPosition::new(-1000, 100));
    assert_eq!(corner(logical(100.0, 100.0)), PhysicalPosition::new(150, 150));
}

/// **A window given a position is created at its rectangle, at the DPI of its monitor, on each
/// monitor of the machine's desktop**: decorated and undecorated, a physical position with a
/// physical size and a logical position with a logical size, 100 by 80 pixels into each monitor.
/// At `WM_CREATE` the window is at the requested corner, at its rectangle at the DPI its size is
/// taken at, and has the DPI of the monitor most of that rectangle is on: the DPI taken is the
/// holder's (for a logical position, the first monitor, primary first, it lands on at its own
/// scale factor), or the first DPI found from it, from monitor to monitor, that the rectangle at it
/// is mostly on a monitor of, both rules written out in the test. Where the two DPIs agree, that
/// rectangle is its final one and its corner the requested one. Its surface size is the requested
/// one at the scale of its own DPI, and its configuration requests no position after creation. A
/// tie between monitors of different DPIs, which Windows breaks unspecified, leaves the DPI to the
/// window (the corner still checked); where no DPI is found, the window's resize after creation is
/// owed to a desktop of mixed DPIs. The mixed-DPI case is the computed check above: the machine's
/// monitors may share one DPI. Plants: the window created where Windows puts a new one
/// (`CW_USEDEFAULT`) and moved to its position afterwards (red: another rectangle at `WM_CREATE`,
/// and a position request); the surface size left to the first `WM_SIZE` (red: 0x0 after the
/// creation).
#[test]
fn a_window_given_a_position_is_created_there_at_its_monitor_s_dpi() {
    ts::run(|fx| {
        let monitors = super::placement::desktop_monitors();
        assert!(!monitors.is_empty(), "gate: the desktop's monitors");
        let dpi_of = |h: &MonitorArea| (h.scale_factor * 96.0).round() as u32;
        // The DPI of the monitor most of `rect` is on, as `MonitorFromRect` picks it; `None` where
        // monitors of different DPIs share the largest area, a tie Windows breaks unspecified.
        let mostly_at = |rect: &RECT| {
            let area = |h: &MonitorArea| {
                let (left, top) = (h.x as i32, h.y as i32);
                let (right, bottom) = (left + h.width as i32, top + h.height as i32);
                intersection(&RECT { left, top, right, bottom }, rect)
            };
            let most = monitors.iter().map(area).max().expect("gate: a monitor");
            let largest = |h: &&MonitorArea| area(h) == most;
            let mut dpis: Vec<u32> = monitors.iter().filter(largest).map(dpi_of).collect();
            dpis.sort_unstable();
            dpis.dedup();
            (dpis.len() == 1).then(|| dpis[0])
        };
        for (index, m) in monitors.iter().enumerate() {
            let at = format!("({}, {}) {}x{} at {} DPI", m.x, m.y, m.width, m.height, dpi_of(m));
            let corner = PhysicalPosition::new(m.x as i32 + 100, m.y as i32 + 80);
            let logical_corner = corner.to_logical::<f64>(m.scale_factor);
            let requests: [(&str, Position, Size); 2] = [
                ("physical", corner.into(), PhysicalSize::new(400, 300).into()),
                ("logical", logical_corner.into(), LogicalSize::new(400.0, 300.0).into()),
            ];
            for decorated in [true, false] {
                for (unit, position, size) in requests {
                    let case = format!("monitor {index} {at}, {unit}, decorated {decorated}");
                    let at_create = Rc::new(Cell::new(None));
                    let seen = at_create.clone();
                    trace::start();
                    trace::at_mark("WM_CREATE", move |hwnd| {
                        let rect = edges(&WindowArea::Outer.get_rect(hwnd).unwrap());
                        seen.set(Some((rect, unsafe { hwnd_dpi(hwnd) })));
                    });
                    let attributes = ts::attributes(ptr::null_mut())
                        .with_position(position)
                        .with_surface_size(size)
                        .with_decorations(decorated);
                    let w = fx.window(attributes);
                    let records = trace::take();
                    // The monitor that holds the position, by the rule written out here: the
                    // first, primary first, whose rectangle holds the whole pixel the position
                    // makes at its own scale factor. A physical position is held where it is.
                    let holder = monitors
                        .iter()
                        .find(|h| {
                            let p = position.to_physical::<i32>(h.scale_factor);
                            let (x, y) = (f64::from(p.x), f64::from(p.y));
                            x >= h.x && x < h.x + h.width && y >= h.y && y < h.y + h.height
                        })
                        .expect("gate: a monitor holds the position");
                    let expected_corner = position.to_physical::<i32>(holder.scale_factor);
                    let at_dpi = |dpi: u32| {
                        let surface = size.to_physical::<u32>(f64::from(dpi) / 96.0);
                        let outer = match decorated {
                            true => adjusted(surface, decorated_styles(), false, dpi),
                            false => surface,
                        };
                        rect_at(expected_corner, outer)
                    };
                    // The DPI its size is taken at, by the rule written out here: from the
                    // holder's, the DPI of the monitor most of the rectangle at a DPI is on,
                    // until the rectangle at a DPI is mostly on a monitor of that DPI; the
                    // holder's if a DPI comes back. A tie between monitors of different DPIs
                    // leaves it to Windows (`None`).
                    let (holder_dpi, mut tried) = (dpi_of(holder), Vec::new());
                    let mut dpi = holder_dpi;
                    let sized_at = loop {
                        match mostly_at(&at_dpi(dpi)) {
                            Some(mostly) if mostly == dpi => break Some(dpi),
                            Some(mostly) => {
                                tried.push(dpi);
                                if tried.contains(&mostly) {
                                    break Some(holder_dpi);
                                }
                                dpi = mostly;
                            }
                            None => break None,
                        }
                    };
                    let (created, created_dpi) = at_create.get().expect("gate: WM_CREATE seen");
                    let created_at = PhysicalPosition::new(created.0, created.1);
                    assert_eq!(created_at, expected_corner, "{case}: created at its corner");
                    let rect = edges(&WindowArea::Outer.get_rect(w.hwnd()).unwrap());
                    let client = WindowArea::Inner.get_rect(w.hwnd()).unwrap();
                    let client_size = PhysicalSize::new(
                        (client.right - client.left) as u32,
                        (client.bottom - client.top) as u32,
                    );
                    // It is created at its rectangle at that DPI, and Windows gives it the DPI of
                    // the monitor most of that rectangle is on: the same one, its final rectangle
                    // then the created one; or, where no DPI is found, another, which the size
                    // request after creation applies its size at (the window's resize and any
                    // `WM_DPICHANGED` after it are owed to a desktop of mixed DPIs).
                    if let Some(sized_at) = sized_at {
                        let at = edges(&at_dpi(sized_at));
                        assert_eq!(created, at, "{case}: created at its rectangle");
                        if let Some(dpi) = mostly_at(&at_dpi(sized_at)) {
                            assert_eq!(created_dpi, dpi, "{case}: its monitor's DPI at WM_CREATE");
                        }
                        if created_dpi == sized_at {
                            assert_eq!(created, rect, "{case}: its final rectangle at WM_CREATE");
                            assert_eq!(w.outer_position().unwrap(), expected_corner, "{case}");
                        }
                    }
                    let scale_factor = w.scale_factor();
                    let own = f64::from(unsafe { hwnd_dpi(w.hwnd()) }) / 96.0;
                    assert_eq!(scale_factor, own, "{case}: the scale of its own DPI");
                    let expected_size = size.to_physical::<u32>(scale_factor);
                    assert_eq!(w.surface_size(), expected_size, "{case}");
                    assert_eq!(client_size, expected_size, "{case}: its client area");
                    let wh = w.hwnd() as isize;
                    let moved = records
                        .iter()
                        .any(|r| r.call == Call::Native { what: "position", hwnd: wh });
                    assert!(!moved, "{case}: no position request after creation: {records:?}");
                    drop(w);
                    ts::pump();
                }
            }
        }
    });
}

/// **The desktop's monitors are listed with the primary first, the others in their order**, the
/// order a logical position's holder is chosen in. Plant: the primary swapped with the first (red:
/// the others reordered).
#[test]
fn the_primary_monitor_is_listed_first() {
    assert_eq!(primary_first(vec![1, 2, 3, 4], &3), [3, 1, 2, 4]);
    assert_eq!(primary_first(vec![1, 2, 3, 4], &1), [1, 2, 3, 4]);
    assert_eq!(primary_first(vec![1, 2, 3, 4], &9), [1, 2, 3, 4]);
}
