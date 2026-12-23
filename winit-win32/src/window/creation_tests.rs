//! The creation path's level, order and owner: no level call inside `WM_NCCREATE`, the
//! creation-time bottom level once `CreateWindowExW` has returned, and the first show after it, for
//! a top-level window; a `CHILD` window's creation in today's order, inside `WM_CREATE`, with no
//! level call; and a window created owned, which keeps its style, gets its owner's band and is
//! placed above a hidden owner of the thread, its creation rolled back when that cannot be
//! confirmed.

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::ptr;
use std::rc::Rc;
use std::time::Duration;

use dpi::{PhysicalPosition, PhysicalSize};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetActiveWindow;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GA_PARENT, GW_CHILD, GW_HWNDNEXT, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
    GetDesktopWindow, GetLayeredWindowAttributes, GetWindow, GetWindowLongW, HWND_BOTTOM,
    HWND_MESSAGE, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsIconic, IsWindow, IsWindowVisible,
    IsZoomed, LWA_ALPHA, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SendMessageW, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos, ShowWindow,
    WM_SHOWWINDOW, WM_WINDOWPOSCHANGED, WS_CAPTION, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_APPWINDOW,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use winit_core::error::CreateWindowError;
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
/// size has both, as before. It is created at its position (`placement`), so its configuration
/// requests no position, and it requests the size after its first show, in today's order: "Set
/// visible before setting the size". Plants: a reordering that applies the size before the show
/// (red: the size requested before the first show); the position requested after creation (red: a
/// position request).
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
        assert!(!shown.is_empty() && !size.is_empty(), "gate: shown and sized: {records:?}");
        assert!(shown[0] < size[0], "the first show before the size: {records:?}");
        assert!(position.is_empty(), "no position request after creation: {records:?}");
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


// ---------------------------------------------------------------------------------------------
// The owner at creation
// ---------------------------------------------------------------------------------------------

/// A shown window of the test's thread that winit did not create, owned by `owner`.
fn raw_shown(owner: HWND, ex_style: u32) -> HWND {
    let hwnd = ts::raw_window(owner, ex_style);
    ts::show(hwnd);
    hwnd
}

fn styles(hwnd: HWND) -> (u32, u32) {
    unsafe {
        (GetWindowLongW(hwnd, GWL_STYLE) as u32, GetWindowLongW(hwnd, GWL_EXSTYLE) as u32)
    }
}

/// Whether `records` hold an `AddTab` of `hwnd`.
fn adds_tab(records: &[Record], hwnd: HWND) -> bool {
    let add =
        |call: &Call| matches!(*call, Call::TaskbarTab { hwnd: h, add: true } if h == id(hwnd));
    records.iter().any(|record| add(&record.call))
}

/// **An owned window keeps its style**: created through winit's constructor owned
/// by an ordinary O, by a topmost O, and with its own level on top: owned by O, decorated
/// (`WS_CAPTION`, no `WS_POPUP`), no `WS_EX_APPWINDOW`, no `AddTab`, and its band inherited, O's
/// unchanged. An unowned window, the positive control, gets `WS_EX_APPWINDOW` and an `AddTab`.
/// Plants: `POPUP` forced again (red: `WS_POPUP`, no caption); `AddTab` unconditional in
/// `set_skip_taskbar` (red: an `AddTab`).
#[test]
fn an_owned_window_keeps_its_style() {
    ts::run(|fx| {
        let cases = [
            ("an ordinary owner", false, WindowLevel::Normal, false),
            ("a topmost owner", true, WindowLevel::Normal, true),
            ("its own level on top", false, WindowLevel::AlwaysOnTop, true),
        ];
        for (case, owner_top, level, topmost) in cases {
            let o = raw_shown(NONE, if owner_top { WS_EX_TOPMOST } else { 0 });
            trace::start();
            let w = fx.window(ts::attributes(o).with_window_level(level));
            let records = trace::take();
            let (style, ex_style) = styles(w.hwnd());
            assert_eq!(ts::owner(w.hwnd()), o, "{case}: owned");
            assert_eq!(style & WS_CAPTION, WS_CAPTION, "{case}: decorated");
            assert_eq!(style & WS_POPUP, 0, "{case}: not a popup");
            assert_eq!(ex_style & WS_EX_APPWINDOW, 0, "{case}: no taskbar bit");
            assert!(!adds_tab(&records, w.hwnd()), "{case}: no AddTab");
            assert_eq!(ts::topmost(w.hwnd()), topmost, "{case}: its band");
            assert_eq!(ts::topmost(o), owner_top, "{case}: O's band unchanged");
        }
        trace::start();
        let u = fx.window(ts::attributes(NONE));
        let records = trace::take();
        assert_ne!(styles(u.hwnd()).1 & WS_EX_APPWINDOW, 0, "the control has the taskbar bit");
        assert!(adds_tab(&records, u.hwnd()), "the control gets an AddTab");
    });
}

/// **An extended style that the application set on the window stays through winit's own writes**: a
/// tool window (`WS_EX_TOOLWINDOW`) and a window with an alpha (`WS_EX_LAYERED`) are still that
/// after the show, a change of `set_resizable` and of the level, a maximize and a hide. The styles
/// that are winit's follow its flags: `WS_EX_TRANSPARENT` and `WS_EX_LAYERED` come and go with
/// `set_cursor_hittest`, at once on a minimized window too, and an alpha outlasts them. RED with
/// the style of the flags written as it is: the show takes both styles away.
#[test]
fn the_application_s_extended_styles_stay() {
    ts::run(|fx| {
        let own = WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        let w = fx.window(ts::attributes(NONE));
        let hwnd = w.hwnd();
        let kept = || styles(hwnd).1 & own;
        unsafe {
            SetWindowLongW(hwnd, GWL_EXSTYLE, (styles(hwnd).1 | own) as i32);
            assert_ne!(SetLayeredWindowAttributes(hwnd, 0, 128, LWA_ALPHA), 0, "gate: an alpha");
        }
        w.set_visible(true);
        assert_eq!(kept(), own, "shown");
        w.set_resizable(false);
        assert_eq!(kept(), own, "not resizable");
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(kept(), own, "on top");
        w.set_window_level(WindowLevel::Normal);
        w.set_maximized(true);
        assert_eq!(kept(), own, "maximized");
        let mut alpha = 0;
        let read = unsafe { GetLayeredWindowAttributes(hwnd, ptr::null_mut(), &mut alpha, &mut 0) };
        assert!(read != 0 && alpha == 128, "the alpha: {alpha}");
        w.set_cursor_hittest(false).unwrap();
        w.set_cursor_hittest(true).unwrap();
        assert_eq!(kept(), own, "takes the cursor again");
        let mut alpha = 0;
        let read = unsafe { GetLayeredWindowAttributes(hwnd, ptr::null_mut(), &mut alpha, &mut 0) };
        assert!(read != 0 && alpha == 128, "the alpha, after the cursor: {alpha}");
        w.set_visible(false);
        assert_eq!(kept(), own, "hidden");

        // winit's own: a click-through window.
        let c = fx.window(ts::attributes(NONE).with_visible(true));
        let hwnd = c.hwnd();
        let through = WS_EX_TRANSPARENT | WS_EX_LAYERED;
        let set = || styles(hwnd).1 & through;
        assert_eq!(set(), 0, "gate");
        c.set_cursor_hittest(false).unwrap();
        assert_eq!(set(), through, "ignores the cursor");
        c.set_resizable(false);
        assert_eq!(set(), through, "ignores the cursor, not resizable");
        c.set_cursor_hittest(true).unwrap();
        assert_eq!(set(), 0, "takes the cursor");
        c.set_minimized(true);
        c.set_cursor_hittest(false).unwrap();
        c.set_minimized(false);
        assert_eq!(set(), through, "ignores the cursor, told while minimized");
        c.set_minimized(true);
        c.set_cursor_hittest(true).unwrap();
        c.set_minimized(false);
        assert_eq!(set(), 0, "takes the cursor, told while minimized");
        assert_eq!(unsafe { IsIconic(hwnd) }, 0, "restored");
    });
}

/// **No `AddTab` for an owned window at any of the three sites**: its creation, a
/// `TaskbarCreated` message sent to it, and `set_skip_taskbar(false)`; `set_skip_taskbar(true)`
/// still sends `DeleteTab`. Plant: `AddTab` unconditional in `set_skip_taskbar` (red: an `AddTab`).
#[test]
fn an_owned_window_gets_no_add_tab_at_any_site() {
    ts::run(|fx| {
        let o = raw_shown(NONE, 0);
        trace::start();
        let w = fx.window(ts::attributes(o));
        assert!(!adds_tab(&trace::take(), w.hwnd()), "creation");
        unsafe { SendMessageW(w.hwnd(), crate::event_loop::TASKBAR_CREATED.get(), 0, 0) };
        assert!(!adds_tab(&trace::take(), w.hwnd()), "TaskbarCreated");
        w.set_skip_taskbar(false);
        assert!(!adds_tab(&trace::take(), w.hwnd()), "set_skip_taskbar(false)");
        w.set_skip_taskbar(true);
        let delete = |call: &Call| {
            matches!(*call, Call::TaskbarTab { hwnd, add: false } if hwnd == id(w.hwnd()))
        };
        assert!(trace::take().iter().any(|r| delete(&r.call)), "set_skip_taskbar(true): DeleteTab");
    });
}

/// **A family created on top keeps O above Q until shown**, with no level call inside
/// `WM_NCCREATE`: Q owns O and a topmost R; W, always on top by its own level, is created owned by
/// O, hidden. O stays above Q, and W is topmost and owned by O. Plant: the level replay restored
/// (the flags starting empty, so the first flag change sends `HWND_TOPMOST` inside `WM_NCCREATE`;
/// red: O below Q).
#[test]
fn a_family_created_on_top_keeps_its_owner_above_q() {
    ts::run(|fx| {
        let q = raw_shown(NONE, 0);
        let o = raw_shown(q, 0);
        let r = raw_shown(q, WS_EX_TOPMOST);
        if ts::above(q, o) {
            let placed = crate::bands::place(o, q, || true);
            assert_eq!(placed, crate::bands::Placed::Done, "gate: O knit above Q");
        }
        assert!(ts::above(o, q), "gate: O above Q");
        let w = fx.window(ts::attributes(o).with_window_level(WindowLevel::AlwaysOnTop));
        let names = [("Q", q), ("O", o), ("R", r), ("W", w.hwnd())];
        assert!(ts::above(o, q), "O above Q: {}", ts::labelled_order(&names));
        assert!(ts::topmost(w.hwnd()) && ts::owner(w.hwnd()) == o, "W owned by O, topmost");
        assert!(ts::topmost(r) && !ts::topmost(q) && !ts::topmost(o), "the bands kept");
    });
}

/// **Under a hidden owner, the window is above it after creation**: once a window of the thread
/// has been active, a window created under a hidden owner lands below it. W, created hidden under
/// a hidden O, is directly above O. Under a shown owner Windows' placement holds and nothing is
/// placed: W, created under a shown O that owns an older shown window S, is above S, at the top.
/// Plant: the placement above a hidden owner removed (red: W below the hidden O).
#[test]
fn a_window_under_a_hidden_owner_is_above_it_after_creation() {
    ts::run(|fx| {
        let _k = anchor();
        let o = ts::raw_window(NONE, 0);
        let w = fx.window(ts::attributes(o));
        let names = [("O", o), ("W", w.hwnd())];
        assert!(ts::knit_above(w.hwnd(), o), "W above O: {}", ts::labelled_order(&names));

        let o2 = raw_shown(NONE, 0);
        let s = raw_shown(o2, 0);
        let w2 = fx.window(ts::attributes(o2));
        let names = [("O", o2), ("S", s), ("W", w2.hwnd())];
        assert!(ts::above(w2.hwnd(), s), "W above S: {}", ts::labelled_order(&names));
    });
}

/// **No level call inside `WM_NCCREATE` for an owned window either**, under an ordinary and a
/// topmost owner, at each level, hidden and visible. Plant: the level replay restored.
#[test]
fn an_owned_window_s_creation_sends_no_level_call_inside_wm_nccreate() {
    ts::run(|fx| {
        let _k = anchor();
        for owner_top in [false, true] {
            let o = raw_shown(NONE, if owner_top { WS_EX_TOPMOST } else { 0 });
            let (normal, top) = (WindowLevel::Normal, WindowLevel::AlwaysOnTop);
            for level in [normal, top, WindowLevel::AlwaysOnBottom] {
                for visible in [false, true] {
                    trace::start();
                    let attributes = ts::attributes(o)
                        .with_window_level(level)
                        .with_visible(visible)
                        .with_active(false);
                    let w = fx.window(attributes);
                    let records = trace::take();
                    let begin = mark(&records, "WM_NCCREATE");
                    let end = mark(&records, "WM_NCCREATE end");
                    let case = format!("owner topmost {owner_top}, {level:?}, visible {visible}");
                    let inside = calls(&records[begin..end], order_call);
                    assert!(inside.is_empty(), "{case}: {records:?}");
                    assert_eq!(ts::owner(w.hwnd()), o, "{case}");
                }
            }
        }
    });
}

/// **An owned window created visible is first shown after its owner checks**, its placement and
/// its creation-time level. Plant: the show left in `WM_CREATE` (red: a show before
/// the owner checks).
#[test]
fn an_owned_window_created_visible_is_first_shown_after_its_owner_checks() {
    ts::run(|fx| {
        let _k = anchor();
        let o = ts::raw_window(NONE, 0);
        trace::start();
        let w = fx.window(ts::attributes(o).with_visible(true).with_active(false));
        let records = trace::take();
        let seat = mark(&records, "creation seat");
        let shows = calls(
            &records,
            |call| matches!(*call, Call::ShowWindow { command, .. } if command != SW_HIDE),
        );
        assert!(!shows.is_empty(), "gate: shown");
        assert!(shows[0] > seat, "the first show after the owner checks");
        assert!(ts::knit_above(w.hwnd(), o), "W above O");
    });
}

/// **The references for an owned window**: an owned window and the same attributes created
/// without the owner, visible, at a size, normal and maximized, have the same surface size, outer
/// size (the frame) and state; their positions (Windows' default placement for both) are recorded.
#[test]
fn an_owned_window_s_geometry_and_state_match_the_unowned_reference() {
    ts::run(|fx| {
        let _k = anchor();
        let o = raw_shown(NONE, 0);
        for maximized in [false, true] {
            let attributes = |owner: HWND| {
                ts::attributes(owner)
                    .with_visible(true)
                    .with_active(false)
                    .with_surface_size(PhysicalSize::new(320, 240))
                    .with_maximized(maximized)
            };
            let owned = fx.window(attributes(o));
            let unowned = fx.window(attributes(NONE));
            let case = format!("maximized {maximized}");
            assert_eq!(owned.surface_size(), unowned.surface_size(), "{case}: surface size");
            assert_eq!(owned.outer_size(), unowned.outer_size(), "{case}: frame");
            assert_eq!(owned.is_maximized(), unowned.is_maximized(), "{case}: state");
            assert_eq!(owned.is_visible(), unowned.is_visible(), "{case}: visible");
            let receipt = format!(
                "{case}: owned at {:?}, unowned at {:?}",
                owned.outer_position(),
                unowned.outer_position()
            );
            let _ = writeln!(std::io::stderr(), "{receipt}");
        }
    });
}

/// **With `parent_window` set, the owner attribute is unused**: a child window created with a
/// parent and an owner is the parent's child, with no owner; a dialog with a parent and an owner is
/// owned by the parent's top-level window, not the owner given.
#[test]
fn with_a_parent_window_the_owner_is_unused() {
    ts::run(|fx| {
        let parent = fx.window(ts::attributes(NONE));
        let o = raw_shown(NONE, 0);
        let handle = rwh_06::Win32WindowHandle::new(
            std::num::NonZeroIsize::new(parent.hwnd() as isize).unwrap(),
        );
        let raw = Some(rwh_06::RawWindowHandle::Win32(handle));
        let child = fx.window(unsafe { ts::attributes(o).with_parent_window(raw) });
        let ancestor = unsafe { GetAncestor(child.hwnd(), GA_PARENT) };
        assert_eq!(ancestor, parent.hwnd(), "the child's parent");
        assert!(ts::owner(child.hwnd()).is_null(), "a child has no owner");
        let dialog = fx.window(unsafe {
            ts::attributes(o).with_window_type(WindowType::Dialog).with_parent_window(raw)
        });
        assert_eq!(ts::owner(dialog.hwnd()), parent.hwnd(), "the dialog's owner is its parent");
    });
}

/// **An owner that cannot own a window is refused**, with no window made: a destroyed window, a
/// message-only window, a child of one, and the desktop window (`InvalidAttribute`, naming the
/// reason). An owner of another thread is allowed. Plants, each check removed: `IsWindow` (red: a
/// destroyed owner refused for the other reason); the message-only check (red: a message-only
/// owner).
#[test]
fn an_owner_that_cannot_own_a_window_is_refused_at_creation() {
    ts::run(|fx| {
        let ft = ts::ForeignThread::new(fx.desktop);
        let dead = ts::raw_window(NONE, 0);
        ts::destroy(dead);
        let class = crate::util::encode_wide("STATIC");
        let make = |style: u32, parent: HWND| unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                style,
                0,
                0,
                10,
                10,
                parent,
                ptr::null_mut(),
                crate::util::get_instance_handle(),
                ptr::null(),
            )
        };
        let message = make(WS_POPUP, HWND_MESSAGE);
        let message_child = make(WS_CHILD, message);
        assert!(!message.is_null() && !message_child.is_null(), "gate: made");
        let desktop = unsafe { GetDesktopWindow() };
        let message_only = "message-only";
        let cases = [
            ("a destroyed window", dead, "not a window"),
            ("a message-only window", message, message_only),
            ("a child of a message-only window", message_child, message_only),
            ("the desktop window", desktop, message_only),
        ];
        for (case, owner, reason) in cases {
            let before = ts::z_order().len();
            let result = Window::new(fx.event_loop, ts::attributes(owner));
            match result {
                Err(CreateWindowError::InvalidAttribute(error)) => {
                    assert!(error.to_string().contains(reason), "{case}: {error}")
                },
                other => panic!("{case}: {:?}", other.map(|w| w.hwnd())),
            }
            assert_eq!(ts::z_order().len(), before, "{case}: no window made");
        }
        let foreign = ft.window(NONE, 0);
        let w = fx.window(ts::attributes(foreign));
        assert_eq!(ts::owner(w.hwnd()), foreign, "an owner of another thread is allowed");
        drop(w);
        ts::pump();
    });
}

/// What [`a_failed_owner_check_rolls_the_creation_back`] keeps from its first run for its second.
#[derive(Default)]
struct RolledBack {
    /// Each aborted window, and the window created right after it.
    windows: Vec<(isize, isize)>,
    /// A window whose creation succeeded with the same resize at its owner checks: the control.
    control: isize,
}

/// A hook at the start of the next creation's owner checks: it resizes the window, an event the
/// window sends before it is returned, and makes it topmost if `band`. Returns the cell the
/// window's handle is put in.
fn at_owner_checks(band: bool) -> Rc<Cell<isize>> {
    let made = Rc::new(Cell::new(0));
    let cell = made.clone();
    trace::at_mark("creation seat", move |w| {
        cell.set(w as isize);
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        unsafe { SetWindowPos(w, ptr::null_mut(), 0, 0, 240, 180, flags) };
        if band {
            unsafe { SetWindowPos(w, HWND_TOPMOST, 0, 0, 0, 0, crate::bands::NOZ) };
        }
    });
    made
}

/// Makes the owner checks of the next creation fail, after [`at_owner_checks`]: the band check
/// (`band`: the window made topmost at the checks' start, and the call that puts it back made to
/// fail), or the second call of the placement above a hidden owner (R placed below the window).
/// Returns the cell the aborted window's handle is put in.
fn fail_owner_checks(band: bool, r: HWND) -> Rc<Cell<isize>> {
    let made = at_owner_checks(band);
    let (rh, not_topmost) = (id(r), HWND_NOTOPMOST as isize);
    trace::fail_when(move |call| match *call {
        Call::SetWindowPos { after, .. } if band => after == not_topmost,
        Call::SetWindowPos { hwnd, .. } => !band && hwnd == rh,
        _ => false,
    });
    made
}

/// **The owner checks put a band right**: the window made topmost at the start of its owner
/// checks, under an ordinary owner, is put back in the ordinary band, and the creation succeeds.
/// Plant: the owner and band checks removed (red: the window left topmost).
#[test]
fn a_band_off_at_creation_is_put_right() {
    ts::run(|fx| {
        let o = raw_shown(NONE, 0);
        trace::at_mark("creation seat", |w| unsafe {
            SetWindowPos(w, HWND_TOPMOST, 0, 0, 0, 0, crate::bands::NOZ);
        });
        let w = fx.window(ts::attributes(o));
        assert!(!ts::topmost(w.hwnd()), "put back in its band");
        assert_eq!(ts::owner(w.hwnd()), o);
    });
}

/// **A failed owner check rolls the creation back**: the window's band made wrong at the start of
/// its owner checks and its correction made to fail; and, under a hidden owner, the second call of
/// its placement above that owner made to fail. Each creation returns `Os`; the window was
/// destroyed once (`DestroyWindow`), no `DESTROY_MSG_ID` was posted for it, the runner no longer
/// lists it, and none of its events, `WindowEvent::Destroyed` included, is delivered, to the
/// application or to a window created right after it. Plants: the owner and band checks removed
/// (red: the creation succeeds); the placement above a hidden owner removed (red: the same); the
/// roll-back's events kept (red: the resize made at the owner checks delivered for the aborted
/// window). A control whose creation succeeds with the same resize gets it delivered.
#[test]
fn a_failed_owner_check_rolls_the_creation_back() {
    let kept: Rc<RefCell<RolledBack>> = Rc::default();
    let (first, second) = (kept.clone(), kept);
    ts::runs(vec![
        Box::new(move |fx| {
            // The control: the resize at the owner checks is an event the window sends.
            let o = raw_shown(NONE, 0);
            let made = at_owner_checks(false);
            let control = fx.window(ts::attributes(o));
            assert_eq!(made.get(), id(control.hwnd()), "gate: the hook ran");
            first.borrow_mut().control = made.get();
            std::mem::forget(control);
            for band in [true, false] {
                let o = if band { raw_shown(NONE, 0) } else { ts::raw_window(NONE, 0) };
                let case = if band { "the band check" } else { "the placement" };
                trace::start();
                let made = fail_owner_checks(band, o);
                let result = Window::new(fx.event_loop, ts::attributes(o));
                trace::heal();
                let records = trace::take();
                let w = made.get();
                assert_ne!(w, 0, "{case}: gate: the checks ran");
                assert!(
                    matches!(result, Err(CreateWindowError::Os(_))),
                    "{case}: {:?}",
                    result.map(|w| w.hwnd())
                );
                let destroyed = records.iter().filter(|r| r.call == Call::DestroyWindow(w));
                assert_eq!(destroyed.count(), 1, "{case}: destroyed once");
                let posted = records.iter().any(|r| r.call == Call::PostDestroy(w));
                assert!(!posted, "{case}: no DESTROY_MSG_ID posted");
                assert!(unsafe { IsWindow(w as HWND) } == 0, "{case}: gone");
                let id = WindowId::from_raw(w as usize);
                assert!(!fx.event_loop.0.is_registered(id), "{case}: not listed");
                let next = fx.window(ts::attributes(NONE).with_visible(true).with_active(false));
                first.borrow_mut().windows.push((w, next.hwnd() as isize));
                std::mem::forget(next);
            }
        }),
        Box::new(move |_| {
            let delivered = ts::delivered();
            let resized = |hwnd: isize| {
                let id = WindowId::from_raw(hwnd as usize);
                let ours = |(w, e): &&(WindowId, String)| *w == id && e.starts_with("Surface");
                delivered.iter().filter(ours).map(|(_, e)| e.clone()).collect::<Vec<_>>()
            };
            for &(aborted, next) in &second.borrow().windows {
                let aborted_id = WindowId::from_raw(aborted as usize);
                let next_id = WindowId::from_raw(next as usize);
                let theirs: Vec<&String> =
                    delivered.iter().filter(|(id, _)| *id == aborted_id).map(|(_, e)| e).collect();
                let next_events = delivered.iter().filter(|(id, _)| *id == next_id).count();
                assert!(next_events > 0, "gate: the next window's events delivered");
                let control = second.borrow().control;
                // The control's first resize is the hook's; a plain window's is its first show's.
                let (control, plain) = (resized(control), resized(next));
                let gate = "gate: the hook's resize delivered";
                assert_ne!(control.first(), plain.first(), "{gate}: {control:?} {plain:?}");
                if aborted != next {
                    assert!(theirs.is_empty(), "the aborted window's events: {theirs:?}");
                } else {
                    let destroyed = theirs.iter().filter(|e| e.starts_with("Destroyed")).count();
                    assert_eq!(destroyed, 0, "no Destroyed for the aborted window: {theirs:?}");
                }
            }
        }),
    ]);
}

/// A window procedure of the application's, as a subclass, that destroys the window `victim`
/// names inside its window's first `WM_WINDOWPOSCHANGED`, then removes itself.
unsafe extern "system" fn destroy_at_changed(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    victim: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe { RemoveWindowSubclass(hwnd, Some(destroy_at_changed), id) };
        ts::destroy(victim as HWND);
    }
    result
}

/// **A window destroyed with its owner during its placement above it fails its creation, and no
/// call names either again**: W created under R, a hidden window the application made, above which
/// the owner checks place W; a seam at the checks' start puts W at the bottom, so that the
/// placement moves it. Inside the placement's first call (W directly below R) a window procedure
/// of the application's on W destroys R, and W with it, which R owns. The placement's second call,
/// which would name both, is not made; the creation returns `Os`; its roll-back destroys nothing
/// (no window has W's registration any more, and its handle could name another window); the
/// runner no longer lists W; and none of W's events, its `WindowEvent::Destroyed` included, is
/// delivered, to the application or to a window created right after it. Plants: the placement
/// made without the check between its calls (red: the second call names R); the roll-back by the
/// handle, not by the registration (red: a `DestroyWindow` of W's handle).
#[test]
fn a_window_destroyed_with_its_owner_during_its_placement_fails_its_creation() {
    let kept: Rc<RefCell<Vec<(isize, isize)>>> = Rc::default();
    let (first, second) = (kept.clone(), kept);
    ts::runs(vec![
        Box::new(move |fx| {
            let r = ts::raw_window(NONE, 0);
            let made = Rc::new(Cell::new(0));
            let cell = made.clone();
            trace::at_mark("creation seat", move |w| {
                cell.set(w as isize);
                // W at the bottom first, wherever Windows put it: the placement's first call then
                // moves it, and W gets its position message.
                unsafe { SetWindowPos(w, HWND_BOTTOM, 0, 0, 0, 0, crate::bands::NOZ) };
                unsafe { SetWindowSubclass(w, Some(destroy_at_changed), 1, r as usize) };
            });
            trace::start();
            let result = Window::new(fx.event_loop, ts::attributes(r));
            let records = trace::take();
            let w = made.get();
            assert_ne!(w, 0, "gate: the checks ran");
            let failed = matches!(result, Err(CreateWindowError::Os(_)));
            assert!(failed, "{:?}", result.map(|w| w.hwnd()));
            let gone = |hwnd: HWND| unsafe { IsWindow(hwnd) } == 0;
            assert!(gone(r) && gone(w as HWND), "gate: R and W destroyed: {records:?}");
            let first_half = records.iter().any(|record| {
                matches!(record.call, Call::SetWindowPos { hwnd, after, .. }
                    if hwnd == w && after == id(r))
            });
            assert!(first_half, "gate: the placement's first call made: {records:?}");
            let names_r = |record: &Record| {
                matches!(record.call, Call::SetWindowPos { hwnd, .. } if hwnd == id(r))
            };
            assert!(!records.iter().any(names_r), "no call positions R: {records:?}");
            let destroys = records.iter().any(|record| record.call == Call::DestroyWindow(w));
            assert!(!destroys, "the roll-back destroys nothing: {records:?}");
            let listed = fx.event_loop.0.is_registered(WindowId::from_raw(w as usize));
            assert!(!listed, "W not listed");
            let next = fx.window(ts::attributes(NONE).with_visible(true).with_active(false));
            first.borrow_mut().push((w, next.hwnd() as isize));
            std::mem::forget(next);
        }),
        Box::new(move |_| {
            let delivered = ts::delivered();
            for &(aborted, next) in second.borrow().iter() {
                let (aborted_id, next_id) =
                    (WindowId::from_raw(aborted as usize), WindowId::from_raw(next as usize));
                let theirs: Vec<&String> =
                    delivered.iter().filter(|(id, _)| *id == aborted_id).map(|(_, e)| e).collect();
                let next_events = delivered.iter().filter(|(id, _)| *id == next_id).count();
                assert!(next_events > 0, "gate: the next window's events delivered");
                if aborted != next {
                    assert!(theirs.is_empty(), "the aborted window's events: {theirs:?}");
                } else {
                    let destroyed = theirs.iter().filter(|e| e.starts_with("Destroyed")).count();
                    assert_eq!(destroyed, 0, "no Destroyed for the aborted window: {theirs:?}");
                }
            }
        }),
    ]);
}

/// A window procedure of the application's, as a subclass, that inside its window's first
/// `WM_WINDOWPOSCHANGED` makes the window's handle name another window, as a window that reuses it
/// after the window's destruction would be: marks "reused", records the window's destruction with
/// its lifetime, as its `WM_NCDESTROY` does, and registers the handle again with a new lifetime.
/// Then removes itself.
unsafe extern "system" fn reuse_at_changed(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe { RemoveWindowSubclass(hwnd, Some(reuse_at_changed), id) };
        trace::mark("reused");
        let runner = crate::event_loop::thread_runner().unwrap();
        let window = WindowId::from_raw(hwnd as usize);
        runner.bands.forget(hwnd, runner.lifetime(window).unwrap());
        runner.register_again(window);
    }
    result
}

/// **A window whose handle is reused during its creation's band call gets no placement**: W
/// created under R, a hidden topmost window the application made, above which the owner checks
/// place W; a seam at the checks' start puts W in the ordinary band, so that the checks make a band
/// call on it, inside which a window procedure of the application's makes W's handle name another
/// window (the runner registers it again, as for a window that reuses it). The placement, whose
/// first call would move the window that has the handle, is not made: no call names the handle
/// from that point; the creation returns `Os`; and its roll-back destroys nothing, the handle's
/// registration not being W's. Plant: no check between the band call and the placement (red: the
/// placement's first call names the handle).
#[test]
fn a_window_whose_handle_is_reused_in_its_creation_band_call_gets_no_placement() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        let made = Rc::new(Cell::new(0));
        let cell = made.clone();
        trace::at_mark("creation seat", move |w| {
            cell.set(w as isize);
            unsafe { SetWindowPos(w, HWND_NOTOPMOST, 0, 0, 0, 0, crate::bands::NOZ) };
            unsafe { SetWindowSubclass(w, Some(reuse_at_changed), 1, 0) };
        });
        trace::start();
        let result = Window::new(fx.event_loop, ts::attributes(r));
        let records = trace::take();
        let w = made.get();
        assert_ne!(w, 0, "gate: the checks ran");
        let names_w = |call: &&Call| {
            matches!(**call, Call::SetWindowPos { hwnd, after, .. } if hwnd == w || after == w)
        };
        let banded = records.iter().map(|r| &r.call).filter(names_w).count();
        assert!(banded > 0, "gate: the band call made: {records:?}");
        let at = mark(&records, "reused");
        let after: Vec<&Call> = records[at..].iter().map(|r| &r.call).filter(names_w).collect();
        assert!(after.is_empty(), "no call names the handle after it: {after:?}");
        let failed = matches!(result, Err(CreateWindowError::Os(_)));
        assert!(failed, "{:?}", result.map(|w| w.hwnd()));
        let destroys = records.iter().any(|record| record.call == Call::DestroyWindow(w));
        assert!(!destroys, "the roll-back destroys nothing: {records:?}");
        ts::destroy(w as HWND);
        ts::destroy(r);
    });
}

/// **A window destroyed at its creation's bottom call gets no configuration**: W, unowned and
/// always on bottom, created visible. A seam just before its creation's bottom call lifts W off the
/// bottom, so that the call moves it, and gives W a window procedure of the application's that
/// destroys W inside that call. The creation returns `Os` before W's first show and the rest of its
/// configuration: no call is made with W's handle after the bottom call, the roll-back destroys
/// nothing, and the runner no longer lists W. Plant: no check of the window before the
/// configuration (red: the configuration's show and calls made with W's handle).
#[test]
fn a_window_destroyed_at_its_creation_bottom_call_gets_no_configuration() {
    ts::run(|fx| {
        let made = Rc::new(Cell::new(0));
        let cell = made.clone();
        trace::at_mark("bottom call", move |w| {
            cell.set(w as isize);
            // W off the bottom first: the bottom call then moves it, and W gets its position
            // message.
            unsafe { SetWindowPos(w, HWND_TOP, 0, 0, 0, 0, crate::bands::NOZ) };
            unsafe { SetWindowSubclass(w, Some(destroy_at_changed), 1, w as usize) };
        });
        trace::start();
        let attributes =
            ts::attributes(NONE).with_window_level(WindowLevel::AlwaysOnBottom).with_visible(true);
        let result = Window::new(fx.event_loop, attributes);
        let records = trace::take();
        let w = made.get();
        assert_ne!(w, 0, "gate: the bottom call made");
        let failed = matches!(result, Err(CreateWindowError::Os(_)));
        assert!(failed, "{:?}", result.map(|w| w.hwnd()));
        assert!(unsafe { IsWindow(w as HWND) } == 0, "gate: W destroyed in its bottom call");
        let bottom = mark(&records, "bottom call");
        let configured = |call: &&Call| match **call {
            Call::ShowWindow { hwnd, .. } | Call::Native { hwnd, .. } => hwnd == w,
            Call::Mark(name) => name == "tail",
            _ => false,
        };
        let after: Vec<&Call> =
            records[bottom..].iter().map(|r| &r.call).filter(configured).collect();
        assert!(after.is_empty(), "no configuration: {after:?}");
        let destroys = records.iter().any(|record| record.call == Call::DestroyWindow(w));
        assert!(!destroys, "the roll-back destroys nothing: {records:?}");
        assert!(!fx.event_loop.0.is_registered(WindowId::from_raw(w as usize)), "W not listed");
    });
}

/// **An owner of another thread at creation does not wait** (timed): W created hidden under a
/// paused thread's window, then a level change, each within 100 ms; an owner of another thread
/// gets no placement.
#[test]
fn xthread_creation_under_a_paused_owner_does_not_wait() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread creation", Duration::from_secs(20));
        let ft = ts::ForeignThread::new(fx.desktop);
        let o = ft.window(NONE, 0);
        let paused = ft.pause();
        trace::start();
        let mut w = None;
        let took = ts::timed(|| w = Some(fx.window(ts::attributes(o))));
        assert!(took < ts::NO_WAIT, "the creation took {took:?}");
        let w = w.unwrap();
        assert_eq!(ts::owner(w.hwnd()), o, "owned by the other thread's window");
        let records = trace::take();
        let names_o = |r: &Record| match r.call {
            Call::SetWindowPos { hwnd, after, .. } => hwnd == id(o) || after == id(o),
            _ => false,
        };
        assert!(!records.iter().any(names_o), "no placement under another thread's owner");
        let took = ts::timed(|| w.set_window_level(WindowLevel::AlwaysOnTop));
        assert!(took < ts::NO_WAIT, "the level change took {took:?}");
        drop(paused);
    });
}

/// Puts `x` directly below `above`, alone, as the application can.
fn put_below(x: HWND, above: HWND) {
    unsafe { SetWindowPos(x, above, 0, 0, 0, 0, crate::bands::NOZ) };
}

/// **An owner of another thread** (timed): the test thread's anchor K active, and a second thread
/// of the test with an unrelated shown U and its own window O in W's band, in two arrangements: O
/// shown above K, with U above O; and O hidden, with U above K. W is created with
/// `with_owner_window(O)`, hidden, and visible without activation, with O's thread pumping and
/// paused. Each creation succeeds and returns within 100 ms; W's owner is O and its band O's; the
/// recording seam shows no `SetWindowPos` naming O, as `hWnd` or as `hWndInsertAfter`, none with
/// `HWND_TOP` and `SWP_NOZORDER` clear, and no band call on W (the band check finds the band right
/// here, so it makes none). W's place against O, K and U is recorded, not asserted (the
/// characterisation pins hold Windows' placement). Its order reads use `IsWindowVisible`, which
/// reads every window hidden on the desktops of a service session's window station, so it runs in
/// an interactive session. Plants: the placement above a hidden owner without its thread test (red
/// in the hidden-O arrangement: the seam's calls naming O); an `HWND_TOP` step after creation
/// under an owner of another thread (red by the seam, even when fast and effective); a promotion
/// and demotion of W at creation (red: the seam's band calls on W); an owner of another thread
/// refused (red: the creation fails).
#[test]
fn xthread_creation_under_an_owner_of_another_thread() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread owner creation", Duration::from_secs(60));
        let k = anchor();
        let ft = ts::ForeignThread::new(fx.desktop);
        let u = ft.window(NONE, 0);
        ft.show(u);
        let o = ft.window(NONE, 0);
        for shown in [false, true] {
            let arrangement = if shown {
                ft.show(o);
                put_below(o, u);
                put_below(k, o);
                ts::pump();
                let order = [("K", k), ("U", u), ("O", o)];
                let gate = ts::above(u, o) && ts::above(o, k);
                assert!(gate, "gate: U above O above K: {}", ts::labelled_order(&order));
                "O shown above K, U above O"
            } else {
                put_below(k, u);
                ts::pump();
                let hidden = unsafe { IsWindowVisible(o) } == 0;
                assert!(hidden && ts::above(u, k), "gate: O hidden, U above K");
                "O hidden, U above K"
            };
            for visible in [false, true] {
                for paused in [false, true] {
                    let case = format!("{arrangement}, visible {visible}, paused {paused}");
                    let active = unsafe { GetActiveWindow() } == k;
                    let pause = paused.then(|| ft.pause());
                    let attributes = ts::attributes(o).with_visible(visible).with_active(false);
                    trace::start();
                    let mut made = None;
                    let took = ts::timed(|| made = Some(Window::new(fx.event_loop, attributes)));
                    let records = trace::take();
                    let w = match made.unwrap() {
                        Ok(w) => w,
                        Err(error) => panic!("{case}: the creation failed: {error}"),
                    };
                    assert!(took < ts::NO_WAIT, "{case}: the creation took {took:?}");
                    assert_eq!(ts::owner(w.hwnd()), o, "{case}: W owned by O");
                    assert_eq!(ts::topmost(w.hwnd()), ts::topmost(o), "{case}: W in O's band");
                    for record in &records {
                        let Call::SetWindowPos { hwnd, after, flags } = record.call else {
                            continue;
                        };
                        let names_o = hwnd == id(o) || after == id(o);
                        assert!(!names_o, "{case}: a call naming O: {record:?}");
                        let top = after == HWND_TOP as isize && flags & SWP_NOZORDER == 0;
                        assert!(!top, "{case}: an HWND_TOP call: {record:?}");
                        let band =
                            after == HWND_TOPMOST as isize || after == HWND_NOTOPMOST as isize;
                        assert!(!(hwnd == id(w.hwnd()) && band), "{case}: a band call: {record:?}");
                    }
                    let names = [("K", k), ("U", u), ("O", o), ("W", w.hwnd())];
                    let place = ts::labelled_order(&names);
                    let receipt =
                        format!("{case}: K active {active}, took {took:?}, recorded: {place}");
                    let _ = writeln!(std::io::stderr(), "{receipt}");
                    drop(pause);
                    drop(w);
                    ts::pump();
                }
            }
        }
        ts::destroy(k);
    });
}
