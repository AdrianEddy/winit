//! The flag change's level request, visibility commands and fullscreen activation.

use std::ptr;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_TOPMOST, IsWindowVisible, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, WS_CHILD,
};
use winit_core::monitor::{Fullscreen, MonitorHandle as CoreMonitorHandle};
use winit_core::window::Window as _;

use super::*;
use crate::bands::trace::{self, Call};
use crate::{monitor, test_support as ts};

const TOP: WindowFlags = WindowFlags::ALWAYS_ON_TOP;
const BOTTOM: WindowFlags = WindowFlags::ALWAYS_ON_BOTTOM;
const EXCLUSIVE: WindowFlags = WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN;
const BORDERLESS: WindowFlags = WindowFlags::MARKER_BORDERLESS_FULLSCREEN;

/// **The owed bottom level's lifecycle**: owed when the masked level becomes always on bottom (a
/// request, or the exit from exclusive fullscreen), kept by an equal request and through exclusive
/// fullscreen, cleared by a request for another level. Plants: "newly asked for" read from the
/// diff; an equal request that sets it again; an owed level not set again at the exit from
/// exclusive fullscreen.
#[test]
fn the_bottom_level_is_owed_when_the_masked_level_becomes_always_on_bottom() {
    let none = WindowFlags::empty();
    // A request for always on bottom.
    assert!(bottom_owed_after(none, BOTTOM, false));
    assert!(bottom_owed_after(TOP, BOTTOM, false));
    // An equal request keeps it as it is.
    assert!(!bottom_owed_after(BOTTOM, BOTTOM, false));
    assert!(bottom_owed_after(BOTTOM, BOTTOM, true));
    // Another level clears it.
    assert!(!bottom_owed_after(BOTTOM, none, true));
    assert!(!bottom_owed_after(BOTTOM, TOP, true));
    // Exclusive fullscreen keeps it, entering and leaving; leaving owes it again.
    assert!(bottom_owed_after(BOTTOM, BOTTOM | EXCLUSIVE, true));
    assert!(!bottom_owed_after(BOTTOM, BOTTOM | EXCLUSIVE, false));
    assert!(bottom_owed_after(BOTTOM | EXCLUSIVE, BOTTOM, false));
    // Always on bottom asked for in exclusive fullscreen: owed only at the exit.
    assert!(!bottom_owed_after(EXCLUSIVE, BOTTOM | EXCLUSIVE, false));
    assert!(bottom_owed_after(BOTTOM | EXCLUSIVE, BOTTOM, false));
    // Borderless fullscreen leaves the level as it is.
    assert!(!bottom_owed_after(BOTTOM, BOTTOM | BORDERLESS, false));
}

/// **The frame refresh activates only when a fullscreen flag enters**: entering fullscreen, or
/// switching between exclusive and borderless; never at leaving it, nor at any other change.
/// Plant: a test on the flag's presence in the diff alone (red: leaving activates).
#[test]
fn only_an_entering_fullscreen_flag_activates() {
    let none = WindowFlags::empty();
    assert!(activates_fullscreen(none, EXCLUSIVE));
    assert!(activates_fullscreen(none, BORDERLESS));
    assert!(activates_fullscreen(EXCLUSIVE, BORDERLESS));
    assert!(activates_fullscreen(BORDERLESS, EXCLUSIVE));
    assert!(!activates_fullscreen(EXCLUSIVE, none));
    assert!(!activates_fullscreen(BORDERLESS, none));
    assert!(!activates_fullscreen(BORDERLESS, BORDERLESS | TOP));
    assert!(!activates_fullscreen(none, TOP));
}

/// **A child window in exclusive fullscreen**: both level flags send `HWND_TOPMOST`, the band the
/// mask asks for, where the level call panicked before.
#[test]
fn a_child_window_in_exclusive_fullscreen_is_put_on_top() {
    ts::Desktop::new().enter();
    let parent = ts::raw_window(ptr::null_mut(), 0);
    let class = util::encode_wide("STATIC");
    let child = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::CreateWindowExW(
            0,
            class.as_ptr(),
            ptr::null(),
            WS_CHILD,
            0,
            0,
            10,
            10,
            parent,
            ptr::null_mut(),
            util::get_instance_handle(),
            ptr::null(),
        )
    };
    assert!(!child.is_null());
    trace::start();
    let new = (WindowFlags::CHILD | TOP | BOTTOM | EXCLUSIVE).mask();
    apply_level(child, new, TOP, bands::Lifetime::default(), None);
    let flags = SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    let calls: Vec<Call> = trace::take().into_iter().map(|record| record.call).collect();
    assert_eq!(calls, [Call::SetWindowPos {
        hwnd: child as isize,
        after: HWND_TOPMOST as isize,
        flags
    }]);
}

/// **A window hidden while minimized, then `set_minimized(false)`, ends hidden**: the hide runs at
/// every flag change of a hidden window, after the minimize block's restore. Plant: the hide gated
/// on a visibility change (red: the window shown by the restore).
#[test]
fn a_window_hidden_while_minimized_stays_hidden_when_restored() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(ptr::null_mut()));
        w.set_visible(true);
        w.set_minimized(true);
        w.set_visible(false);
        assert_eq!(unsafe { IsWindowVisible(w.hwnd()) }, 0, "gate: hidden");
        w.set_minimized(false);
        assert_eq!(unsafe { IsWindowVisible(w.hwnd()) }, 0, "still hidden");
    });
}

/// **Only a change of visibility shows a window**: a flag change on a visible window sends no
/// `ShowWindow`, so it activates nothing. Plant: the show at every flag change (red: a show).
#[test]
fn a_flag_change_on_a_visible_window_shows_nothing() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(ptr::null_mut()));
        w.set_visible(true);
        trace::start();
        w.set_resizable(false);
        w.set_decorations(false);
        let shows = trace::take()
            .iter()
            .filter(|record| matches!(record.call, Call::ShowWindow { .. }))
            .count();
        assert_eq!(shows, 0);
    });
}

/// **Only a fullscreen flag that enters activates**: the frame refresh, which the recording seam
/// knows by its `SWP_FRAMECHANGED`, leaves out `SWP_NOACTIVATE` entering borderless fullscreen and
/// switching between exclusive and borderless, and keeps it at leaving fullscreen and at a level
/// change in fullscreen. The end
/// state alone cannot tell which call activated: `set_fullscreen`'s own bounds call after the
/// refresh lacks `SWP_NOACTIVATE` too. Plants: the refresh without `SWP_NOACTIVATE` at every diff
/// (red: the level change's refresh activates); an activation lost when a flag enters.
#[test]
fn only_entering_fullscreen_activates_the_window() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(ptr::null_mut()));
        w.set_visible(true);
        let other = || {
            let xa = ts::raw_window(ptr::null_mut(), 0);
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                    xa,
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW,
                );
            }
            assert_eq!(unsafe { GetActiveWindow() }, xa, "gate: another window active");
            xa
        };
        let active = || unsafe { GetActiveWindow() } == w.hwnd();
        // Whether the frame refresh of the change just made activates the window.
        let hwnd = w.hwnd() as isize;
        let refresh_activates = || {
            let refreshes: Vec<bool> = trace::take()
                .into_iter()
                .filter_map(|record| match record.call {
                    Call::SetWindowPos { hwnd: h, flags, .. }
                        if h == hwnd && flags & SWP_FRAMECHANGED != 0 =>
                    {
                        Some(flags & SWP_NOACTIVATE == 0)
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(refreshes.len(), 1, "gate: one frame refresh");
            refreshes[0]
        };
        trace::start();

        other();
        trace::take();
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        assert!(refresh_activates(), "entering borderless fullscreen activates");
        assert!(active(), "entering borderless fullscreen activates");

        other();
        trace::take();
        w.set_window_level(winit_core::window::WindowLevel::AlwaysOnTop);
        assert!(!refresh_activates(), "a level change in fullscreen does not");
        assert!(!active(), "a level change in fullscreen does not");

        let monitor = monitor::current_monitor(w.hwnd());
        let mode = monitor.video_mode_handles().next().expect("a video mode").mode;
        let monitor = CoreMonitorHandle(std::sync::Arc::new(monitor));
        let exclusive = Fullscreen::Exclusive(monitor, mode);
        other();
        trace::take();
        w.set_fullscreen(Some(exclusive));
        assert!(refresh_activates(), "switching to exclusive activates");
        other();
        trace::take();
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        assert!(refresh_activates(), "switching to borderless activates");

        other();
        trace::take();
        w.set_fullscreen(None);
        assert!(!refresh_activates(), "leaving fullscreen does not");
        assert!(!active(), "leaving fullscreen does not");
    });
}

/// **A move owes the always-on-bottom level again**: a change of place in the z-order of a window
/// recorded always on bottom; a move that keeps its place (`SWP_NOZORDER`) owes nothing, nor does
/// a child window, nor another level. Plant: `SWP_NOZORDER` ignored (red: the frame refresh owes).
#[test]
fn a_move_off_the_bottom_owes_the_level() {
    use windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOZORDER;
    let moved = SWP_NOMOVE | SWP_NOSIZE;
    assert!(bottom_owed_by_move(BOTTOM, moved));
    assert!(!bottom_owed_by_move(BOTTOM, moved | SWP_NOZORDER), "no change of place");
    assert!(!bottom_owed_by_move(BOTTOM | WindowFlags::CHILD, moved), "a child window");
    assert!(!bottom_owed_by_move(WindowFlags::empty(), moved), "another level");
    assert!(bottom_owed_by_move(BOTTOM | EXCLUSIVE, moved), "kept through fullscreen");
}

/// **The bottom call's own messages**: with the messages whose flags carry `SWP_NOZORDER` left
/// out, the call owes nothing when what remains is exactly one `WM_WINDOWPOSCHANGING` that moves
/// the window to `HWND_BOTTOM`, followed by nothing (a window already at the bottom) or by one
/// `WM_WINDOWPOSCHANGED` with the same move; anything else owes, whatever the order, no message at
/// all included; outside the call the move rule alone decides. Plants: the own message told by
/// nesting (red: a nested move settled); a mark the first message consumes (red: a nested
/// `SWP_NOSENDCHANGING` move owes nothing); a lone `WM_WINDOWPOSCHANGING` counted as owing (red:
/// the window already at the bottom owes); a message carrying `SWP_NOZORDER` counted (red: a
/// neutral nested call owes).
#[test]
fn the_bottom_call_s_own_messages_are_counted() {
    let mut call = BottomCall::default();
    call.changing(true, true);
    assert!(call.changed(true, true, true), "outside the call, the move rule");
    assert!(!call.end(), "outside the call nothing is the call's own");

    call.start();
    call.changing(true, true);
    assert!(call.end(), "a window already at the bottom: the call's WM_WINDOWPOSCHANGING alone");

    call.start();
    call.changing(true, true);
    assert!(!call.changed(true, true, true), "during the call nothing owes at once");
    assert!(call.end(), "the call's own pair");

    call.start();
    assert!(!call.end(), "no message at all");

    call.start();
    call.changing(false, false);
    assert!(!call.end(), "a veto before the message reached winit: nothing remains");

    call.start();
    call.changing(true, false);
    assert!(!call.end(), "a redirect before the message reached winit");

    call.start();
    call.changing(true, true);
    assert!(!call.changed(true, true, false));
    assert!(!call.end(), "a redirect after: the own message moved the window elsewhere");

    // A neutral nested call, and a frame change a procedure added: left out.
    call.start();
    call.changing(true, true);
    call.changing(false, false);
    assert!(!call.changed(false, false, false));
    assert!(!call.changed(true, true, true));
    assert!(call.end(), "SWP_NOZORDER messages are left out");

    // A lift nested inside the call's WM_WINDOWPOSCHANGING, and one a procedure makes before
    // passing the call's own WM_WINDOWPOSCHANGED on: winit sees the same messages.
    call.start();
    call.changing(true, true);
    call.changing(true, false);
    assert!(!call.changed(true, true, false));
    assert!(!call.changed(true, true, true));
    assert!(!call.end(), "two z-order pairs");

    // A nested z-order move with SWP_NOSENDCHANGING sends WM_WINDOWPOSCHANGED alone.
    call.start();
    call.changing(true, true);
    assert!(!call.changed(true, true, false));
    assert!(!call.changed(true, true, true));
    assert!(!call.end(), "an extra WM_WINDOWPOSCHANGED");
    assert!(call.changed(true, true, true), "after the call, the move rule");
}
