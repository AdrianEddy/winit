//! The creation path's level and order: no level call inside `WM_NCCREATE`, the creation-time
//! bottom level once `CreateWindowExW` has returned, and the first show after it, for a top-level
//! window; a `CHILD` window's creation in today's order, inside `WM_CREATE`, with no level call.

use std::cell::RefCell;
use std::ptr;
use std::rc::Rc;

use dpi::{PhysicalPosition, PhysicalSize};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetActiveWindow;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GW_CHILD, GW_HWNDNEXT, GetWindow, HWND_BOTTOM, HWND_TOP, HWND_TOPMOST,
    IsZoomed, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    ShowWindow, WM_SHOWWINDOW, WM_WINDOWPOSCHANGED, WS_CHILD, WS_CLIPSIBLINGS, WS_VISIBLE,
};
use winit_core::window::{Window as _, WindowAttributes, WindowId, WindowLevel, WindowType};

use crate::bands::trace::{self, Call, Record};
use crate::test_support as ts;
use crate::window::Window;
use crate::window_state::WindowFlags;

/// The position in `records` of the mark `name`.
fn mark(records: &[Record], name: &'static str) -> usize {
    records.iter().position(|record| record.call == Call::Mark(name)).expect(name)
}

/// The positions of the calls in `records` that `pick` matches.
fn calls(records: &[Record], pick: impl Fn(&Call) -> bool) -> Vec<usize> {
    (0..records.len()).filter(|&i| pick(&records[i].call)).collect()
}

fn order_call(call: &Call) -> bool {
    matches!(*call, Call::SetWindowPos { flags, .. } if flags & SWP_NOZORDER == 0)
}

/// **No `SetWindowPos` with an insert-after constant inside `WM_NCCREATE`**, at any level, hidden
/// or visible: the flags start with the window's level, so the first flag change has no level in
/// it. Plant: the level replay restored (the flags starting empty; red: `HWND_TOPMOST` or
/// `HWND_BOTTOM` inside `WM_NCCREATE`).
#[test]
fn creation_sends_no_level_call_inside_wm_nccreate() {
    ts::run(|fx| {
        for level in [WindowLevel::Normal, WindowLevel::AlwaysOnTop, WindowLevel::AlwaysOnBottom] {
            for visible in [false, true] {
                trace::start();
                let attributes =
                    ts::attributes(ptr::null_mut()).with_window_level(level).with_visible(visible);
                let w = fx.window(attributes);
                let records = trace::take();
                let begin = mark(&records, "WM_NCCREATE");
                let end = mark(&records, "WM_NCCREATE end");
                let inside = calls(&records[begin..end], order_call);
                assert!(inside.is_empty(), "{level:?}, visible {visible}: {records:?}");
                assert_eq!(ts::topmost(w.hwnd()), level == WindowLevel::AlwaysOnTop, "{level:?}");
            }
        }
    });
}

/// **An unowned always-on-bottom window is at the bottom after creation**, created hidden, and
/// created visible with `active = false`; the bottom call comes after `CreateWindowExW` returns.
/// Plants: the creation flags without the bottom bit (red: not at the bottom); the creation's
/// bottom level dropped.
#[test]
fn an_always_on_bottom_window_is_created_at_the_bottom() {
    ts::run(|fx| {
        for visible in [false, true] {
            let x = ts::raw_window(ptr::null_mut(), 0);
            ts::show(x);
            trace::start();
            let attributes = ts::attributes(ptr::null_mut())
                .with_window_level(WindowLevel::AlwaysOnBottom)
                .with_visible(visible)
                .with_active(false);
            let w = fx.window(attributes);
            let records = trace::take();
            let returned = mark(&records, "CreateWindowExW returned");
            let bottom = calls(&records, |call| {
                matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                    if hwnd == w.hwnd() as isize && after == HWND_BOTTOM as isize)
            });
            assert!(!bottom.is_empty(), "visible {visible}: a bottom call");
            assert!(bottom[0] > returned, "visible {visible}: after CreateWindowExW returned");
            assert!(ts::at_bottom(w.hwnd()), "visible {visible}: at the bottom");
            assert!(!w.state().bottom_owed, "visible {visible}");
            ts::destroy(x);
        }
    });
}

/// **A window created visible is first shown after `CreateWindowExW` has returned and its
/// creation-time level is applied.** Plants: the show left in `WM_CREATE` (red: a show before the
/// return); the creation's bottom level after the show.
#[test]
fn a_window_created_visible_is_first_shown_after_its_creation_level() {
    ts::run(|fx| {
        for level in [WindowLevel::Normal, WindowLevel::AlwaysOnBottom] {
            trace::start();
            let attributes =
                ts::attributes(ptr::null_mut()).with_window_level(level).with_visible(true);
            let w = fx.window(attributes);
            let records = trace::take();
            let returned = mark(&records, "CreateWindowExW returned");
            // The shows; a hidden window gets `SW_HIDE` at its first flag change, as before.
            let shows = calls(
                &records,
                |call| matches!(*call, Call::ShowWindow { command, .. } if command != SW_HIDE),
            );
            assert!(!shows.is_empty(), "{level:?}: gate: shown");
            assert!(shows[0] > returned, "{level:?}: shown after CreateWindowExW returned");
            if level == WindowLevel::AlwaysOnBottom {
                let bottom = calls(&records, |call| {
                    matches!(*call, Call::SetWindowPos { after, .. }
                        if after == HWND_BOTTOM as isize)
                });
                assert!(bottom[0] < shows[0], "the creation's bottom level before the first show");
                assert!(ts::at_bottom(w.hwnd()), "at the bottom after the first show");
            }
        }
    });
}

/// **The geometry of a window created visible**: a window created visible with a position and a
/// size has both, as before, and its configuration requests them after its first show, in today's
/// order: "Set visible before setting the size", and the position after the show, since a position
/// set before it is overridden by the default cascade. Plant: a reordering that applies the size or
/// position before the show (red: the size and position requested before the first show).
#[test]
fn a_window_created_visible_has_its_position_and_size() {
    ts::run(|fx| {
        let attributes = ts::attributes(ptr::null_mut())
            .with_visible(true)
            .with_position(PhysicalPosition::new(123, 87))
            .with_surface_size(PhysicalSize::new(320, 240));
        trace::start();
        let w = fx.window(attributes);
        let records = trace::take();
        assert_eq!(w.outer_position().unwrap(), PhysicalPosition::new(123, 87));
        assert_eq!(w.surface_size(), PhysicalSize::new(320, 240));
        assert!(w.is_visible().unwrap());
        let wh = w.hwnd() as isize;
        let shown = calls(&records, |call| {
            matches!(*call, Call::ShowWindow { hwnd, command } if hwnd == wh && command != SW_HIDE)
        });
        let asked = |what| calls(&records, |call| *call == Call::Native { what, hwnd: wh });
        let (size, position) = (asked("size"), asked("position"));
        let gate = !shown.is_empty() && !size.is_empty() && !position.is_empty();
        assert!(gate, "gate: shown, sized and positioned: {records:?}");
        assert!(shown[0] < size[0], "the first show before the size: {records:?}");
        assert!(shown[0] < position[0], "the first show before the position: {records:?}");
    });
}

/// **An always-on-bottom window's first show**: an always-on-bottom window created visible and
/// active, and one created visible and maximized: at the bottom after the first show, and after
/// the maximize that follows it. Plant: the show-time bottom level at the level block, before the
/// maximize command (red: the maximized window at the top).
#[test]
fn an_always_on_bottom_window_created_visible_is_at_the_bottom() {
    ts::run(|fx| {
        for maximized in [false, true] {
            let x = ts::raw_window(ptr::null_mut(), 0);
            ts::show(x);
            let attributes = ts::attributes(ptr::null_mut())
                .with_window_level(WindowLevel::AlwaysOnBottom)
                .with_visible(true)
                .with_maximized(maximized);
            let w = fx.window(attributes);
            assert!(ts::at_bottom(w.hwnd()), "maximized {maximized}: at the bottom");
            assert!(!ts::topmost(w.hwnd()), "maximized {maximized}");
            if maximized {
                assert_ne!(unsafe { IsZoomed(w.hwnd()) }, 0, "gate: maximized");
            }
            ts::destroy(x);
        }
    });
}

/// **The creation's bottom call consumes the owed level before it and restores it on failure**: a
/// creation whose bottom call fails leaves the level owed, and the next equal request applies it.
/// Plant: the owed level cleared before the call and not restored (red: nothing owed after the
/// failure).
#[test]
fn a_failed_creation_bottom_call_keeps_the_level_owed() {
    ts::run(|fx| {
        let x = ts::raw_window(ptr::null_mut(), 0);
        ts::show(x);
        let attributes = ts::attributes(ptr::null_mut());
        let bottom = HWND_BOTTOM as isize;
        trace::start();
        trace::fail_when(
            move |call| matches!(*call, Call::SetWindowPos { after, .. } if after == bottom),
        );
        let w = fx.window(attributes.with_window_level(WindowLevel::AlwaysOnBottom));
        trace::heal();
        let failed = trace::take().iter().any(|record| {
            record.failed
                && matches!(record.call, Call::SetWindowPos { after, .. }
                    if after == HWND_BOTTOM as isize)
        });
        assert!(failed, "gate: the creation's bottom call made to fail");
        assert!(w.state().bottom_owed, "restored after the failure");

        w.set_window_level(WindowLevel::AlwaysOnBottom);
        assert!(!w.state().bottom_owed && ts::at_bottom(w.hwnd()), "applied by the next request");
    });
}

/// A window procedure of the application's, as a subclass, that puts its window in the topmost
/// band inside its first `WM_WINDOWPOSCHANGED`, then removes itself.
unsafe extern "system" fn lift_at_changed(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe {
            RemoveWindowSubclass(hwnd, Some(lift_at_changed), id);
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, crate::bands::NOZ);
        }
    }
    result
}

/// **The creation's bottom call is followed by a read of the window's band**, as the bottom step's
/// is: "If the hWnd parameter identifies a topmost window, the window loses its topmost status", so
/// a topmost bit after it is another procedure's doing, and is reported. An always-on-bottom window
/// is created with a window procedure, installed through a seam just before its creation's bottom
/// call, that makes it topmost inside that call: the band is read after the call, and the topmost
/// bit reported. Plant: no read after the bottom call (red: no read, nothing reported).
#[test]
fn the_creation_bottom_call_is_followed_by_a_band_read() {
    ts::run(|fx| {
        trace::start();
        trace::at_mark("bottom call", |w| unsafe {
            SetWindowSubclass(w, Some(lift_at_changed), 1, 0);
        });
        let attributes = ts::attributes(ptr::null_mut());
        let w = fx.window(attributes.with_window_level(WindowLevel::AlwaysOnBottom));
        let records = trace::take();
        let wh = id(w.hwnd());
        let bottom = calls(&records, |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == wh && after == HWND_BOTTOM as isize)
        });
        assert!(!bottom.is_empty(), "gate: the creation's bottom call: {records:?}");
        // The procedure's move owes the level again, which the configuration's next flag change
        // applies with a bottom call of its own.
        let after_it = |at: &usize| *at > bottom[0] && *at < *bottom.get(1).unwrap_or(&usize::MAX);
        let read = calls(&records, |call| *call == Call::ReadExStyle(wh));
        assert!(read.iter().any(after_it), "the band read after it: {records:?}");
        let reported = calls(&records, |call| *call == Call::Mark("topmost after the bottom call"));
        assert!(reported.iter().any(after_it), "the topmost bit reported: {records:?}");
    });
}

// ---------------------------------------------------------------------------------------------
// The second creation order: a `CHILD` window keeps today's
// ---------------------------------------------------------------------------------------------

const NONE: HWND = ptr::null_mut();

fn id(hwnd: HWND) -> isize {
    hwnd as isize
}

/// An unrelated window made the thread's active window: an activation on a desktop of its own
/// takes about two seconds when no window of the thread is active, so later ones start from it.
fn anchor() -> HWND {
    let k = ts::raw_window(NONE, 0);
    unsafe {
        ShowWindow(k, SW_SHOW);
        SetActiveWindow(k);
    }
    ts::pump();
    k
}

/// A shown child window of `parent` that winit did not create: a `STATIC` child at `x`, `y`.
fn raw_child(parent: HWND, x: i32, y: i32) -> HWND {
    let class = crate::util::encode_wide("STATIC");
    let style = WS_CHILD | WS_CLIPSIBLINGS | WS_VISIBLE;
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            ptr::null(),
            style,
            x,
            y,
            200,
            150,
            parent,
            ptr::null_mut(),
            crate::util::get_instance_handle(),
            ptr::null(),
        )
    };
    assert!(!hwnd.is_null(), "CreateWindowExW: {}", std::io::Error::last_os_error());
    hwnd
}

/// The child windows of `parent`, top first. The tests read the order; the code under test never
/// does.
fn child_order(parent: HWND) -> Vec<HWND> {
    let mut order = Vec::new();
    let mut hwnd = unsafe { GetWindow(parent, GW_CHILD) };
    while !hwnd.is_null() {
        order.push(hwnd);
        hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
    }
    order
}

/// `parent`, as `WindowAttributes::with_parent_window` takes it.
fn parent_handle(parent: HWND) -> Option<rwh_06::RawWindowHandle> {
    let handle = rwh_06::Win32WindowHandle::new(std::num::NonZeroIsize::new(id(parent)).unwrap());
    Some(rwh_06::RawWindowHandle::Win32(handle))
}

/// A `CHILD` case's attributes, from its parent and the window its owner attribute names, which
/// the parent leaves unused.
type ChildAttributes = fn(HWND, HWND) -> WindowAttributes;

/// A child of `p` at (10, 20), `visible`, at `level`, with the owner attribute `o` if not null.
fn child(p: HWND, o: HWND, visible: bool, level: WindowLevel) -> WindowAttributes {
    let attributes = ts::attributes(o)
        .with_visible(visible)
        .with_window_level(level)
        .with_position(PhysicalPosition::new(10, 20));
    unsafe { attributes.with_parent_window(parent_handle(p)) }
}

/// The `CHILD` windows the creation-order tests make: each one's name, whether it is created
/// visible, and its attributes. Visible and hidden at each level, without a position, without
/// decorations, and with the owner attribute; the application shows a child created hidden later.
/// None requests fullscreen.
fn child_cases() -> [(&'static str, bool, ChildAttributes); 10] {
    use WindowLevel::{AlwaysOnBottom as Bottom, AlwaysOnTop as Top, Normal};
    [
        ("visible", true, |p, _| child(p, NONE, true, Normal)),
        ("hidden", false, |p, _| child(p, NONE, false, Normal)),
        ("visible, always on bottom", true, |p, _| child(p, NONE, true, Bottom)),
        ("hidden, always on bottom", false, |p, _| child(p, NONE, false, Bottom)),
        ("visible, always on top", true, |p, _| child(p, NONE, true, Top)),
        ("hidden, always on top", false, |p, _| child(p, NONE, false, Top)),
        ("visible, no position", true, |p, _| {
            let attributes = ts::attributes(NONE).with_visible(true);
            unsafe { attributes.with_parent_window(parent_handle(p)) }
        }),
        ("visible, undecorated", true, |p, _| child(p, NONE, true, Normal).with_decorations(false)),
        ("visible, undecorated, always on bottom", true, |p, _| {
            child(p, NONE, true, Bottom).with_decorations(false)
        }),
        ("visible, with the owner attribute", true, |p, o| child(p, o, true, Normal)),
    ]
}

/// The windows of one `CHILD` case: a shown top-level parent P, a shown window O that the owner
/// attribute names, and two older shown child windows of P, S1 made first, then S2.
struct ChildFixture {
    p: Window,
    o: HWND,
    s1: HWND,
    s2: HWND,
}

impl ChildFixture {
    fn new(fx: &ts::Fixture<'_>) -> ChildFixture {
        let attributes = ts::attributes(NONE)
            .with_visible(true)
            .with_active(false)
            .with_position(PhysicalPosition::new(200, 150))
            .with_surface_size(PhysicalSize::new(640, 480));
        let p = fx.window(attributes);
        let o = ts::raw_window(NONE, 0);
        ts::show(o);
        let s1 = raw_child(p.hwnd(), 0, 0);
        let s2 = raw_child(p.hwnd(), 120, 90);
        ts::pump();
        assert_eq!(child_order(p.hwnd()), [s1, s2], "gate: S1 above S2, P's only child windows");
        ChildFixture { p, o, s1, s2 }
    }

    fn end(self) {
        ts::destroy(self.s1);
        ts::destroy(self.s2);
        ts::destroy(self.o);
        drop(self.p);
        ts::pump();
    }
}

thread_local! {
    /// What [`watch`] read at the watched window's first positive `WM_SHOWWINDOW`: its parent's
    /// child windows, top first.
    static AT_SHOW: RefCell<Option<Vec<HWND>>> = const { RefCell::new(None) };
}

/// A subclass on the window under test, installed at the start of its `WM_CREATE`: at the
/// window's first positive `WM_SHOWWINDOW` it reads the child windows of its parent (`parent`, the
/// reference data), and it marks every positive `WM_SHOWWINDOW` in the trace.
unsafe extern "system" fn watch(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    parent: usize,
) -> LRESULT {
    if msg == WM_SHOWWINDOW && wparam != 0 {
        AT_SHOW.with_borrow_mut(|seen| {
            if seen.is_none() {
                *seen = Some(child_order(parent as HWND));
            }
        });
        trace::mark("watch: shown");
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Watches the window whose `WM_CREATE` comes next on this thread, a child of `parent`, with
/// [`watch`].
fn watch_next(parent: HWND) {
    AT_SHOW.with_borrow_mut(|seen| *seen = None);
    let parent = id(parent) as usize;
    trace::at_mark("WM_CREATE", move |w| {
        let installed = unsafe { SetWindowSubclass(w, Some(watch), 1, parent) };
        assert_ne!(installed, 0, "gate: the watch installed");
    });
}

/// Whether `call` shows `hwnd`: a `ShowWindow` other than `SW_HIDE`.
fn shows(call: &Call, hwnd: HWND) -> bool {
    matches!(*call, Call::ShowWindow { hwnd: h, command } if h == id(hwnd) && command != SW_HIDE)
}

/// **A `CHILD` window keeps today's order** ([`child_cases`]): its tail, the first show and the
/// rest of its configuration, runs once, inside its own `WM_CREATE`, between that message and its
/// return (not `CreateWindowExW`'s return: Windows sends the child `WM_SIZE` and `WM_MOVE`, and its
/// parent `WM_PARENTNOTIFY`, in between), and no tail call follows, up to and including the
/// application's own show; a child created visible gets its first positive show there, one created
/// hidden none before the application's `set_visible(true)`; and no `SetWindowPos` with an
/// insert-after constant runs at any point of its creation (none inside `WM_NCCREATE`, and none
/// for its creation-time level). A `Popup` and a `Dialog` with the parent take the top-level
/// order: their tail and their first show come after `CreateWindowExW` returns. Plants: the
/// top-level order applied to a `CHILD` window (red: its tail after `WM_CREATE`); the two orders
/// told apart by the parent handle (red: the `Popup` and the `Dialog` shown inside `WM_CREATE`); a
/// call for a `CHILD` window's creation-time level (red: an insert-after call); a `CHILD` window's
/// tail run both inside `WM_CREATE` and in `init` (red: two tails); the level replay restored (red:
/// an insert-after call inside `WM_NCCREATE`).
#[test]
fn a_child_window_keeps_today_s_order() {
    ts::run(|fx| {
        let k = anchor();
        for (case, visible, attributes) in child_cases() {
            let f = ChildFixture::new(fx);
            watch_next(f.p.hwnd());
            trace::start();
            let w = fx.window(attributes(f.p.hwnd(), f.o));
            let records = trace::take();
            let child = w.state().window_flags.contains(WindowFlags::CHILD);
            assert!(child, "{case}: gate: a child window");
            let begin = mark(&records, "WM_CREATE");
            let end = mark(&records, "WM_CREATE end");
            let tails = calls(&records, |call| *call == Call::Mark("tail"));
            let tail_ends = calls(&records, |call| *call == Call::Mark("tail end"));
            assert_eq!((tails.len(), tail_ends.len()), (1, 1), "{case}: one tail: {records:?}");
            let inside = begin < tails[0] && tail_ends[0] < end;
            assert!(inside, "{case}: the tail inside WM_CREATE: {records:?}");
            let first_shows = calls(&records, |call| shows(call, w.hwnd()));
            let at_show = calls(&records, |call| *call == Call::Mark("watch: shown"));
            if visible {
                let (tail, tail_end) = (tails[0], tail_ends[0]);
                let in_tail = first_shows.first().is_some_and(|&s| tail < s && s < tail_end);
                assert!(in_tail, "{case}: first shown in its tail: {records:?}");
                let in_create = at_show.first().is_some_and(|&s| begin < s && s < end);
                assert!(in_create, "{case}: its first WM_SHOWWINDOW inside WM_CREATE: {records:?}");
            } else {
                let none = first_shows.is_empty() && at_show.is_empty();
                assert!(none, "{case}: not shown at its creation: {records:?}");
            }
            let order = calls(&records, order_call);
            assert!(order.is_empty(), "{case}: no insert-after call: {records:?}");
            if !visible {
                w.set_visible(true);
                let records = trace::take();
                let at_show = calls(&records, |call| *call == Call::Mark("watch: shown"));
                assert!(!at_show.is_empty(), "{case}: gate: shown by the application");
                let tail = calls(&records, |call| matches!(*call, Call::Mark("tail" | "tail end")));
                assert!(tail.is_empty(), "{case}: no tail at the application's show: {records:?}");
            }
            drop(w);
            f.end();
        }

        let f = ChildFixture::new(fx);
        for (case, kind) in [("a Popup", WindowType::Popup), ("a Dialog", WindowType::Dialog)] {
            let attributes =
                ts::attributes(NONE).with_window_type(kind).with_visible(true).with_active(false);
            let attributes = unsafe { attributes.with_parent_window(parent_handle(f.p.hwnd())) };
            trace::start();
            let w = fx.window(attributes);
            let records = trace::take();
            let child = w.state().window_flags.contains(WindowFlags::CHILD);
            assert!(!child, "{case}: gate: a top-level window");
            let returned = mark(&records, "CreateWindowExW returned");
            assert!(mark(&records, "tail") > returned, "{case}: its tail after: {records:?}");
            let first_shows = calls(&records, |call| shows(call, w.hwnd()));
            let after = first_shows.first().is_some_and(|&s| s > returned);
            assert!(after, "{case}: first shown after CreateWindowExW returned: {records:?}");
            drop(w);
        }
        f.end();
        ts::destroy(k);
    });
}

/// **A `CHILD` window stands at the bottom of its siblings** ([`child_cases`]): below the older
/// S1 and S2 at its first positive `WM_SHOWWINDOW` and at the end of that show (inside
/// `WM_CREATE` for a child created visible, at the application's later show for one created
/// hidden), and after its creation. The control: the same child given `HWND_TOP` stands at
/// the top, so the read sees a move. Plant: the child lifted above S2 for its first show and put
/// back before `CreateWindowExW` returns (red: the read at `WM_SHOWWINDOW`).
#[test]
fn a_child_window_stands_at_the_bottom_of_its_siblings() {
    ts::run(|fx| {
        let k = anchor();
        for (case, visible, attributes) in child_cases() {
            let f = ChildFixture::new(fx);
            let p = f.p.hwnd();
            watch_next(p);
            let at_show_end = Rc::new(RefCell::new(None));
            if visible {
                let (cell, parent) = (at_show_end.clone(), id(p));
                trace::at_mark("tail shown", move |_| {
                    *cell.borrow_mut() = Some(child_order(parent as HWND));
                });
            }
            let w = fx.window(attributes(p, f.o));
            let at_bottom = vec![f.s1, f.s2, w.hwnd()];
            let at_show = AT_SHOW.with_borrow_mut(|seen| seen.take());
            if visible {
                assert_eq!(at_show.as_ref(), Some(&at_bottom), "{case}: at its WM_SHOWWINDOW");
                let at_end = at_show_end.borrow().clone();
                assert_eq!(at_end.as_ref(), Some(&at_bottom), "{case}: at the end of that show");
            } else {
                assert!(at_show.is_none(), "{case}: gate: not shown at its creation");
            }
            assert_eq!(child_order(p), at_bottom, "{case}: after its creation");
            if !visible {
                w.set_visible(true);
                let at_show = AT_SHOW.with_borrow_mut(|seen| seen.take());
                assert_eq!(at_show.as_ref(), Some(&at_bottom), "{case}: at its WM_SHOWWINDOW");
                assert_eq!(child_order(p), at_bottom, "{case}: at the end of that show");
            }
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            unsafe { SetWindowPos(w.hwnd(), HWND_TOP, 0, 0, 0, 0, flags) };
            assert_eq!(child_order(p).first(), Some(&w.hwnd()), "{case}: the control: on top");
            drop(w);
            f.end();
        }
        ts::destroy(k);
    });
}

/// What [`a_child_window_delivers_today_s_events`] keeps from its first run for its second: each
/// case's name and child, and the windows kept until then.
#[derive(Default)]
struct ChildEvents {
    children: Vec<(&'static str, isize)>,
    windows: Vec<Window>,
    raw: Vec<HWND>,
}

/// **A `CHILD` window delivers today's events** ([`child_cases`]): the events the application
/// gets from each child's creation are those of today's order: a `SurfaceResized` of its size and
/// a `Moved` to its position, `[SurfaceResized(300x200), Moved(10,20)]` for the decorated child
/// with a position, none carrying the default size it is created with. Without a position, no
/// `Moved`. An undecorated child first reports the size it has at its first show, as today's order
/// does. Plant: the top-level order applied to a `CHILD` window (red: a `SurfaceResized` of its
/// default size before its first show).
#[test]
fn a_child_window_delivers_today_s_events() {
    let kept: Rc<RefCell<ChildEvents>> = Rc::default();
    let (first, second) = (kept.clone(), kept);
    ts::runs(vec![
        Box::new(move |fx| {
            let mut kept = first.borrow_mut();
            kept.raw.push(anchor());
            for (case, _, attributes) in child_cases() {
                let f = ChildFixture::new(fx);
                let w = fx.window(attributes(f.p.hwnd(), f.o));
                kept.children.push((case, id(w.hwnd())));
                kept.windows.extend([w, f.p]);
                kept.raw.extend([f.s1, f.s2, f.o]);
            }
        }),
        Box::new(move |_| {
            let delivered = ts::delivered();
            let size = "SurfaceResized(PhysicalSize { width: 300, height: 200 })";
            let moved = "Moved(PhysicalPosition { x: 10, y: 20 })";
            let kept = second.take();
            for &(case, w) in &kept.children {
                let w = WindowId::from_raw(w as usize);
                let events: Vec<&str> =
                    delivered.iter().filter(|(id, _)| *id == w).map(|(_, e)| e.as_str()).collect();
                if case.contains("undecorated") {
                    let first = events.first().is_some_and(|e| e.starts_with("SurfaceResized("));
                    assert!(events.len() == 3 && first, "{case}: {events:?}");
                    assert_eq!(events[1..], [size, moved], "{case}");
                } else if case.contains("no position") {
                    assert_eq!(events, [size], "{case}");
                } else {
                    assert_eq!(events, [size, moved], "{case}");
                }
            }
            drop(kept.windows);
            kept.raw.into_iter().for_each(ts::destroy);
            ts::pump();
        }),
    ]);
}
