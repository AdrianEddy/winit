//! A monitor that is gone: a handle kept from before it was unplugged or switched off.

use std::cell::Cell;
use std::ptr;
use std::sync::Arc;

use windows_sys::Win32::Graphics::Gdi::HMONITOR;
use winit_core::monitor::{Fullscreen, MonitorHandle as CoreMonitorHandle, MonitorHandleProvider};
use winit_core::window::Window as _;

use super::{MonitorHandle, current_monitor, get_monitor_info, primary_monitor};
use crate::bands::trace::{self, Call};
use crate::test_support as ts;
use crate::util::WindowArea;

thread_local! {
    /// The displays refuse every mode (`change_display_settings`), as one does that goes meanwhile.
    pub(crate) static REFUSED: Cell<bool> = const { Cell::new(false) };
}

/// A handle that names no monitor, as one of a monitor that was unplugged.
fn gone() -> MonitorHandle {
    let handle = MonitorHandle::new(0x7fff_fff0_usize as HMONITOR);
    assert!(get_monitor_info(handle.0).is_err(), "gate: the handle names no monitor");
    handle
}

/// Every read of a monitor that is gone answers that there is nothing to read.
#[test]
fn a_monitor_that_is_gone_has_no_name_and_no_place() {
    let gone = gone();
    assert_eq!(gone.name(), None);
    assert_eq!(gone.position(), None);
    assert_eq!(gone.bounds(), None);
    assert_eq!(gone.work_area(), None);
    assert_eq!(gone.current_video_mode(), None);
    assert_eq!(gone.video_modes().count(), 0);
    let _ = (gone.scale_factor(), format!("{:?}", CoreMonitorHandle(Arc::new(gone))));

    let there = primary_monitor();
    assert!(there.name().is_some_and(|name| !name.is_empty()));
    let (position, size) = there.bounds().unwrap();
    assert_eq!(there.position(), Some(position));
    assert!(size.width > 0 && size.height > 0, "{size:?}");
}

/// Fullscreen on a monitor that is gone: borderless, the window takes the monitor it is on;
/// exclusive, there is no mode to set and no display's mode changes.
#[test]
fn fullscreen_on_a_monitor_that_is_gone_ends_no_application() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(ptr::null_mut()).with_visible(true));
        let gone = CoreMonitorHandle(Arc::new(gone()));

        let (position, size) = current_monitor(w.hwnd()).bounds().unwrap();
        w.set_fullscreen(Some(Fullscreen::Borderless(Some(gone.clone()))));
        let rect = WindowArea::Outer.get_rect(w.hwnd()).unwrap();
        assert_eq!((rect.left, rect.top), (position.x, position.y));
        assert_eq!(
            (rect.right - rect.left, rect.bottom - rect.top),
            (size.width as i32, size.height as i32)
        );
        w.set_fullscreen(None);

        let mode = primary_monitor().current_video_mode().expect("gate: a video mode");
        trace::start();
        w.set_fullscreen(Some(Fullscreen::Exclusive(gone, mode)));
        let changed =
            |record: &trace::Record| matches!(record.call, Call::ChangeDisplaySettings { .. });
        assert!(!trace::take().iter().any(changed), "no display changes its mode");
        assert_eq!(w.fullscreen(), None);
    });
}

/// Exclusive fullscreen on a display that refuses the mode, as one that goes meanwhile: the window
/// is what it was before the request, and says so.
#[test]
fn a_display_that_refuses_the_mode_leaves_the_window_as_it_was() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(ptr::null_mut()).with_visible(true));
        let there = primary_monitor();
        let mode = there.current_video_mode().expect("gate: a video mode");
        let monitor = CoreMonitorHandle(Arc::new(there));
        let exclusive = Some(Fullscreen::Exclusive(monitor, mode));
        let bounds = || {
            let rect = WindowArea::Outer.get_rect(w.hwnd()).unwrap();
            (rect.left, rect.top, rect.right, rect.bottom)
        };
        let before = bounds();

        REFUSED.set(true);
        w.set_fullscreen(exclusive.clone());
        assert_eq!((w.fullscreen(), bounds()), (None, before));

        let borderless = Some(Fullscreen::Borderless(None));
        w.set_fullscreen(borderless.clone());
        let covers = bounds();
        let entered = w.fullscreen();
        w.set_fullscreen(exclusive.clone());
        assert_eq!((w.fullscreen(), bounds()), (entered, covers), "still borderless");
        w.set_fullscreen(None);
        assert_eq!((w.fullscreen(), bounds()), (None, before));

        REFUSED.set(false);
        w.set_fullscreen(exclusive.clone());
        assert_eq!(w.fullscreen(), exclusive, "gate: the display takes the mode");
        w.set_fullscreen(None);
    });
}
