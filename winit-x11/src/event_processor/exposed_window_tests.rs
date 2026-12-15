//! Unit tests for a window's exposed flag, set by the `Expose` events about the window and taken by
//! the application, which run without an X server.

use super::*;
use crate::window::ExposedFlag;

const WINDOW: xproto::Window = 0x0060_0001;
const OTHER_WINDOW: xproto::Window = 0x0060_0002;

/// An `Expose` event about `window`, with `count` more following it in its series.
fn expose_event(window: xproto::Window, count: c_int) -> XExposeEvent {
    XExposeEvent {
        type_: xlib::Expose,
        serial: 0,
        send_event: xlib::False,
        display: std::ptr::null_mut(),
        window: XWindow::from(window),
        x: 0,
        y: 0,
        width: 10,
        height: 10,
        count,
    }
}

/// Handles `xev` as [`EventProcessor::expose`] does for the application's `windows`: marks the
/// flag of the window registered under the XID [`exposed_window`] answers.
fn handle(windows: &[(xproto::Window, &ExposedFlag)], xev: &XExposeEvent) {
    if let Some(exposed) = exposed_window(xev) {
        for (_, flag) in windows.iter().filter(|(window, _)| *window == exposed) {
            flag.set();
        }
    }
}

#[test]
fn a_window_is_not_exposed_without_an_expose() {
    let flag = ExposedFlag::default();

    assert!(!flag.take());
}

#[test]
fn an_expose_that_more_follow_does_not_mark_its_window() {
    let flag = ExposedFlag::default();
    let windows = [(WINDOW, &flag)];

    handle(&windows, &expose_event(WINDOW, 2));
    handle(&windows, &expose_event(WINDOW, 1));
    assert!(!flag.take());

    // The series ends.
    handle(&windows, &expose_event(WINDOW, 0));
    assert!(flag.take());
}

#[test]
fn taking_the_flag_clears_it() {
    let flag = ExposedFlag::default();
    let windows = [(WINDOW, &flag)];

    handle(&windows, &expose_event(WINDOW, 0));
    assert!(flag.take());
    assert!(!flag.take());
}

#[test]
fn two_series_before_a_take_are_taken_once() {
    let flag = ExposedFlag::default();
    let windows = [(WINDOW, &flag)];

    handle(&windows, &expose_event(WINDOW, 0));
    handle(&windows, &expose_event(WINDOW, 0));
    assert!(flag.take());
    assert!(!flag.take());
}

#[test]
fn an_expose_marks_only_the_window_it_names() {
    let flag = ExposedFlag::default();
    let other_flag = ExposedFlag::default();
    let windows = [(WINDOW, &flag), (OTHER_WINDOW, &other_flag)];

    handle(&windows, &expose_event(OTHER_WINDOW, 0));
    assert!(!flag.take());
    assert!(other_flag.take());
}
