//! The flag change's level request, visibility commands and fullscreen activation.

use std::cell::RefCell;
use std::ptr;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus, SetActiveWindow};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HCBT_ACTIVATE, HCBT_SETFOCUS, HWND_TOPMOST, IsWindowVisible, SW_SHOW,
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowsHookExW,
    ShowWindow, UnhookWindowsHookEx, WH_CBT, WS_CHILD,
};
use winit_core::monitor::{Fullscreen, MonitorHandle as CoreMonitorHandle};
use winit_core::window::Window as _;

use super::*;
use crate::bands::trace::{self, Call};
use crate::window::Window;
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

/// **The frame refresh activates only when a fullscreen flag enters, on a visible window to be
/// activated**: entering fullscreen, or switching between exclusive and borderless; never at
/// leaving it, nor at any other change; and never for a hidden window, nor for one that is not to
/// be activated (`WindowAttributes::active`). Plants: a test on the flag's presence in the diff
/// alone (red: leaving activates); a test on the flags alone, as before the visibility was read
/// (red: a hidden window and one not to be activated are activated).
#[test]
fn only_an_entering_fullscreen_flag_activates() {
    let shown = WindowFlags::VISIBLE | WindowFlags::MARKER_ACTIVATE;
    assert!(activates_fullscreen(shown, shown | EXCLUSIVE));
    assert!(activates_fullscreen(shown, shown | BORDERLESS));
    assert!(activates_fullscreen(shown | EXCLUSIVE, shown | BORDERLESS));
    assert!(activates_fullscreen(shown | BORDERLESS, shown | EXCLUSIVE));
    assert!(!activates_fullscreen(shown | EXCLUSIVE, shown));
    assert!(!activates_fullscreen(shown | BORDERLESS, shown));
    assert!(!activates_fullscreen(shown | BORDERLESS, shown | BORDERLESS | TOP));
    assert!(!activates_fullscreen(shown, shown | TOP));
    // Hidden, or not to be activated.
    for flags in [WindowFlags::empty(), WindowFlags::MARKER_ACTIVATE, WindowFlags::VISIBLE] {
        assert!(!activates_fullscreen(flags, flags | EXCLUSIVE), "{flags:?}");
        assert!(!activates_fullscreen(flags, flags | BORDERLESS), "{flags:?}");
        assert!(!activates_fullscreen(flags | EXCLUSIVE, flags | BORDERLESS), "{flags:?}");
    }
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
    apply_level(child, new, TOP, bands::Lifetime::default());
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

thread_local! {
    /// The windows of the thread Windows was about to activate or give the keyboard focus
    /// (`HCBT_ACTIVATE`, `HCBT_SETFOCUS`) while [`reached_during`]'s hook is installed.
    static REACHED: RefCell<Vec<(&'static str, HWND)>> = const { RefCell::new(Vec::new()) };
}

/// The thread's `WH_CBT` hook for [`reached_during`].
unsafe extern "system" fn record_reached(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let what = match code as u32 {
        HCBT_ACTIVATE => Some("activate"),
        HCBT_SETFOCUS => Some("focus"),
        _ => None,
    };
    if let Some(what) = what {
        REACHED.with_borrow_mut(|reached| reached.push((what, wparam as HWND)));
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

/// Each window Windows was about to activate or give the keyboard focus while `f` ran, with
/// which, in order: a thread `WH_CBT` hook, so a passing activation counts too, not only the
/// state `f` leaves.
fn reached_during(f: impl FnOnce()) -> Vec<(&'static str, HWND)> {
    REACHED.with_borrow_mut(Vec::clear);
    let thread = unsafe { GetCurrentThreadId() };
    let hook = unsafe { SetWindowsHookExW(WH_CBT, Some(record_reached), ptr::null_mut(), thread) };
    assert!(!hook.is_null(), "gate: SetWindowsHookExW");
    f();
    unsafe { UnhookWindowsHookEx(hook) };
    REACHED.with_borrow_mut(std::mem::take)
}

/// **Entering fullscreen activates no hidden window, and no window that is not to be activated**,
/// neither by the frame refresh nor by the bounds call, with another window of the thread active:
/// Windows is about to activate or focus none of them through `set_fullscreen` (a `WH_CBT` hook,
/// whose control is an activation it sees), and
/// - a hidden window to be activated is neither active nor focused after `set_fullscreen`, the
///   other window still active, and its show activates it;
/// - a window not to be activated (`WindowAttributes::active`) made fullscreen hidden, then
///   shown, one shown, then made fullscreen, and one shown maximized, then made fullscreen (the
///   flag change keeps its maximized flag and asks `SW_MAXIMIZE` of the maximized window again),
///   are never active nor focused.
///
/// Plants: the refresh activating whenever a fullscreen flag enters, as before the visibility was
/// read (red: the hidden window active after `set_fullscreen`); the bounds call without
/// `SWP_NOACTIVATE` for every window, the refresh's rule kept (red: the same).
#[test]
fn entering_fullscreen_activates_no_hidden_window_and_no_window_not_to_be_activated() {
    ts::run(|fx| {
        let other = || {
            let x = ts::raw_window(ptr::null_mut(), 0);
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                    x,
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW,
                );
            }
            assert_eq!(unsafe { GetActiveWindow() }, x, "gate: another window active");
            x
        };
        let reached = |w: &Window| {
            let (active, focus) = unsafe { (GetActiveWindow(), GetFocus()) };
            active == w.hwnd() || focus == w.hwnd()
        };
        let borderless = || Some(Fullscreen::Borderless(None));
        // `set_fullscreen` on `w`, and what Windows was about to activate or focus of `w`.
        let enter = |w: &Window| {
            let all = reached_during(|| {
                w.set_fullscreen(borderless());
                ts::pump();
            });
            all.into_iter().filter(|&(_, hwnd)| hwnd == w.hwnd()).collect::<Vec<_>>()
        };

        let w = fx.window(ts::attributes(ptr::null_mut()));
        let x = other();
        assert_eq!(enter(&w), [], "hidden: nothing reached through set_fullscreen");
        assert!(!reached(&w), "hidden: neither active nor focused after set_fullscreen");
        assert_eq!(unsafe { GetActiveWindow() }, x, "hidden: the other window still active");
        assert_eq!(unsafe { IsWindowVisible(w.hwnd()) }, 0, "gate: still hidden");
        w.set_visible(true);
        ts::pump();
        assert_eq!(unsafe { GetActiveWindow() }, w.hwnd(), "hidden: activated by its show");

        let n = fx.window(ts::attributes(ptr::null_mut()).with_active(false));
        let x = other();
        assert_eq!(enter(&n), [], "not to be activated, hidden: nothing reached");
        assert!(!reached(&n), "not to be activated, hidden: not after set_fullscreen");
        n.set_visible(true);
        ts::pump();
        assert!(!reached(&n), "not to be activated, hidden: not after its show");
        assert_eq!(unsafe { GetActiveWindow() }, x, "not to be activated, hidden: the other");
        assert!(n.fullscreen().is_some() && n.is_visible() == Some(true), "gate: shown fullscreen");

        let m = fx.window(ts::attributes(ptr::null_mut()).with_active(false));
        m.set_visible(true);
        let x = other();
        assert_eq!(enter(&m), [], "not to be activated, shown: nothing reached");
        assert!(!reached(&m), "not to be activated, shown: not after set_fullscreen");
        assert_eq!(unsafe { GetActiveWindow() }, x, "not to be activated, shown: the other");

        let z = fx.window(ts::attributes(ptr::null_mut()).with_active(false));
        z.set_visible(true);
        z.set_maximized(true);
        ts::pump();
        assert_ne!(unsafe { IsZoomed(z.hwnd()) }, 0, "gate: maximized");
        let x = other();
        assert_eq!(enter(&z), [], "not to be activated, shown maximized: nothing reached");
        assert!(!reached(&z), "not to be activated, shown maximized: not after set_fullscreen");
        let other_active = unsafe { GetActiveWindow() } == x;
        assert!(other_active, "not to be activated, shown maximized: the other still active");

        // The instrument: the hook sees an activation of the window.
        let control = reached_during(|| unsafe {
            SetActiveWindow(z.hwnd());
        });
        assert!(control.contains(&("activate", z.hwnd())), "instrument: {control:?}");
    });
}

/// Another window of the thread, shown and active.
fn another_active_window() -> HWND {
    let x = ts::raw_window(ptr::null_mut(), 0);
    unsafe { ShowWindow(x, SW_SHOW) };
    assert_eq!(unsafe { GetActiveWindow() }, x, "gate: another window active");
    x
}

/// The window's outer rectangle's edges.
fn outer_edges(w: &Window) -> (i32, i32, i32, i32) {
    let rect = util::WindowArea::Outer.get_rect(w.hwnd()).unwrap();
    (rect.left, rect.top, rect.right, rect.bottom)
}

/// **A hidden window leaving fullscreen stays hidden and inactive until its show**, with another
/// window of the thread active: neither visible, active nor focused after `set_fullscreen(None)`;
/// one not maximized before fullscreen is at its rectangle from before (one maximized before is
/// at its maximized rectangle while hidden, as before fullscreen, whatever its flag). Then its
/// show activates a window to be activated, and not one that is not, and applies the window's
/// maximized flag: a window maximized before fullscreen is maximized at its show, and back at its
/// normal rectangle from before it was maximized when restored; one un-maximized while hidden in
/// fullscreen is shown at that normal rectangle.
/// Cases: shown fullscreen then hidden, to be activated and not; made fullscreen while hidden and
/// never shown; maximized, then fullscreen, then hidden; the same, then un-maximized while hidden.
/// Plants: the saved show command applied to a hidden window (red: shown, active and focused
/// after `set_fullscreen(None)`); the flag cleared by the restore (red: the window maximized before
/// fullscreen is not maximized at its show); the flag set from the saved show command (red: the
/// window un-maximized while hidden is maximized at its show); the saved normal rectangle of a
/// window maximized before fullscreen moved by the restore (red: the window shown maximized not at
/// its normal rectangle once restored).
#[test]
fn leaving_fullscreen_keeps_a_hidden_window_hidden_until_its_show() {
    ts::run(|fx| {
        let borderless = || Some(Fullscreen::Borderless(None));
        let reached = |w: &Window| {
            let (active, focus) = unsafe { (GetActiveWindow(), GetFocus()) };
            active == w.hwnd() || focus == w.hwnd()
        };
        let visible = |w: &Window| unsafe { IsWindowVisible(w.hwnd()) } != 0;
        let zoomed = |w: &Window| unsafe { IsZoomed(w.hwnd()) } != 0;
        // (case, to be activated, shown before fullscreen, maximized before fullscreen,
        // un-maximized while hidden in fullscreen)
        let cases = [
            ("shown, then hidden", true, true, false, false),
            ("not to be activated, shown, then hidden", false, true, false, false),
            ("made fullscreen hidden", true, false, false, false),
            ("maximized, then hidden", true, true, true, false),
            ("maximized, then hidden, then un-maximized", true, true, true, true),
        ];
        for (case, to_be_activated, shown, maximized, unmaximized) in cases {
            let w = fx.window(ts::attributes(ptr::null_mut()).with_active(to_be_activated));
            if shown {
                w.set_visible(true);
            }
            let normal = outer_edges(&w);
            if maximized {
                w.set_maximized(true);
                ts::pump();
                assert!(zoomed(&w), "{case}: gate: maximized");
            }
            let before = outer_edges(&w);
            w.set_fullscreen(borderless());
            w.set_visible(false);
            ts::pump();
            if unmaximized {
                w.set_maximized(false);
                ts::pump();
            }
            let x = another_active_window();
            w.set_fullscreen(None);
            ts::pump();
            assert!(!visible(&w), "{case}: still hidden after set_fullscreen(None)");
            assert!(!reached(&w), "{case}: neither active nor focused after set_fullscreen(None)");
            assert_eq!(unsafe { GetActiveWindow() }, x, "{case}: the other window still active");
            // While hidden, a window maximized before fullscreen is at its maximized rectangle,
            // natively maximized, whatever its flag says; the others at their normal rectangle.
            if maximized {
                assert!(zoomed(&w), "{case}: natively maximized while hidden");
                let at = outer_edges(&w);
                assert_eq!(at, before, "{case}: at its maximized rectangle while hidden");
            } else {
                assert_eq!(outer_edges(&w), normal, "{case}: at its normal rectangle from before");
            }
            w.set_visible(true);
            ts::pump();
            let active = unsafe { GetActiveWindow() } == w.hwnd();
            assert_eq!(active, to_be_activated, "{case}: activated by its show if to be activated");
            let expected = maximized && !unmaximized;
            assert_eq!(zoomed(&w), expected, "{case}: its maximized flag applied at its show");
            if expected {
                w.set_maximized(false);
                ts::pump();
            }
            let shown_at = outer_edges(&w);
            assert_eq!(shown_at, normal, "{case}: shown, or restored, at its normal rectangle");
            drop(w);
            ts::destroy(x);
            ts::pump();
        }
    });
}

/// **A visible window leaving fullscreen is restored as before**, the restore applying the show
/// command saved on entering: back at its rectangle, or maximized when it was maximized before
/// fullscreen; and a window not to be activated is not activated by the restore, another window of
/// the thread active. Plant: every window restored with `SW_HIDE`, as a hidden one is (red: the
/// window hidden after `set_fullscreen(None)`).
#[test]
fn leaving_fullscreen_restores_a_visible_window_as_before() {
    ts::run(|fx| {
        let borderless = || Some(Fullscreen::Borderless(None));
        let zoomed = |w: &Window| unsafe { IsZoomed(w.hwnd()) } != 0;
        for (case, to_be_activated, maximized) in [
            ("normal", true, false),
            ("maximized", true, true),
            ("not to be activated", false, false),
        ] {
            let w = fx.window(ts::attributes(ptr::null_mut()).with_active(to_be_activated));
            w.set_visible(true);
            if maximized {
                w.set_maximized(true);
                ts::pump();
                assert!(zoomed(&w), "{case}: gate: maximized");
            }
            let before = outer_edges(&w);
            w.set_fullscreen(borderless());
            ts::pump();
            let x = another_active_window();
            w.set_fullscreen(None);
            ts::pump();
            assert_ne!(unsafe { IsWindowVisible(w.hwnd()) }, 0, "{case}: visible");
            assert_eq!(zoomed(&w), maximized, "{case}: maximized as before");
            assert_eq!(outer_edges(&w), before, "{case}: at its rectangle from before");
            if !to_be_activated {
                let (active, focus) = unsafe { (GetActiveWindow(), GetFocus()) };
                assert!(active == x && focus != w.hwnd(), "{case}: not activated");
            }
            drop(w);
            ts::destroy(x);
            ts::pump();
        }
    });
}

/// **A window created fullscreen is activated only when it is visible and to be activated**, as
/// `set_fullscreen` activates one, with another window of the thread active: one created hidden is
/// neither active nor focused after its creation, the other window still active, and its show
/// activates it; one created visible but not to be activated is never active nor focused; one
/// created visible and to be activated is active after its creation, as before. Plant: the
/// creation's activation made for every window created fullscreen (red: the hidden window, and the
/// window not to be activated, active and focused after their creation). The last case holds the
/// outcome, which its first show gives too: without the creation's activation it is active as well.
#[test]
fn a_window_created_fullscreen_is_activated_only_if_visible_and_to_be_activated() {
    ts::run(|fx| {
        let borderless = Some(Fullscreen::Borderless(None));
        let reached = |w: &Window| {
            let (active, focus) = unsafe { (GetActiveWindow(), GetFocus()) };
            active == w.hwnd() || focus == w.hwnd()
        };
        // (case, created visible, to be activated)
        for (case, visible, to_be_activated) in [
            ("hidden", false, true),
            ("visible, not to be activated", true, false),
            ("visible, to be activated", true, true),
        ] {
            let x = another_active_window();
            let attributes = ts::attributes(ptr::null_mut())
                .with_visible(visible)
                .with_active(to_be_activated)
                .with_fullscreen(borderless.clone());
            let w = fx.window(attributes);
            ts::pump();
            assert!(w.fullscreen().is_some(), "{case}: gate: fullscreen");
            if visible && to_be_activated {
                assert_eq!(unsafe { GetActiveWindow() }, w.hwnd(), "{case}: active, as before");
            } else {
                assert!(!reached(&w), "{case}: neither active nor focused after its creation");
                let other = unsafe { GetActiveWindow() } == x;
                assert!(other, "{case}: the other window still active");
            }
            if !visible {
                w.set_visible(true);
                ts::pump();
                assert_eq!(unsafe { GetActiveWindow() }, w.hwnd(), "{case}: activated by its show");
            }
            drop(w);
            ts::destroy(x);
            ts::pump();
        }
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
