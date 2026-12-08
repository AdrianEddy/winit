//! The owner setter's pins: `set_owner_window` on winit windows, on desktops of their own.
//!
//! The pins make windows on a desktop of their own ([`ts::run`]), each in a process of its own,
//! and read the order of their windows there, which the code under test never does. Each pin
//! names the planted faults it must catch: the edit, applied alone, that turns it red.

use std::cell::RefCell;
use std::io::Write as _;
use std::rc::Rc;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, SetLastError, WPARAM};
use windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, SetActiveWindow};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GW_HWNDNEXT, GW_HWNDPREV, GWL_EXSTYLE, GWL_USERDATA, GWLP_HWNDPARENT,
    GetDesktopWindow, HWND_MESSAGE, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsWindow,
    IsWindowVisible, STYLESTRUCT, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWMINNOACTIVE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetParent,
    SetWindowPos, ShowWindow, WINDOWPOS, WM_STYLECHANGED, WM_STYLECHANGING, WM_WINDOWPOSCHANGED,
    WS_CHILD, WS_EX_APPWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use winit_core::error::RequestError;
use winit_core::window::{Window as _, WindowLevel};

use crate::bands::tests::{
    NONE, active_window, assert_bands, assert_no_wait, destroyed_with_its_owner, id, order_calls,
    outcome, outcomes, owe, owed_of, places, positions, table, window,
};
use crate::bands::trace::{self, Call, Record};
use crate::bands::{Declined, Failure, NOZ, Outcome, Placed};
use crate::test_support::{self as ts, Fixture, ForeignThread};
use crate::util;
use crate::window::Window;
use crate::window_state::WindowFlags;

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// A hidden winit window of the test's thread that is not activated when shown (`active` false),
/// owned by `owner` if it is not null, with `level`. A first activation on a desktop of its own
/// takes about two seconds when no window of the thread is active.
fn quiet(fx: &Fixture<'_>, owner: HWND, level: WindowLevel) -> Window {
    fx.window(ts::attributes(owner).with_window_level(level).with_active(false))
}

/// [`quiet`], shown.
fn shown(fx: &Fixture<'_>, level: WindowLevel) -> Window {
    let w = quiet(fx, NONE, level);
    w.set_visible(true);
    w
}

/// `w.set_owner_window(owner)` while the trace records: its outcome, which its result follows.
#[track_caller]
fn seat(w: &Window, owner: Option<HWND>) -> Outcome {
    seat_records(w, owner).0
}

/// [`seat`], with the call's record.
#[track_caller]
fn seat_records(w: &Window, owner: Option<HWND>) -> (Outcome, Vec<Record>) {
    trace::take();
    let result = w.set_owner_window(owner);
    let records = trace::take();
    let outcome = outcomes(&records).pop().expect("the owner change's outcome");
    let follows = matches!(
        (&outcome, &result),
        (Outcome::Unchanged | Outcome::Applied, Ok(()))
            | (Outcome::Blocked(_) | Outcome::DeclinedWhole(_), Err(RequestError::NotSupported(_)))
            | (Outcome::Failed(_), Err(RequestError::Os(_)))
    );
    assert!(follows, "{outcome:?} returned {result:?}");
    (outcome, records)
}

/// The writes in `records`: `SetWindowPos`, owner and style writes that were made.
fn writes(records: &[Record]) -> Vec<Call> {
    let write = |call: &Call| {
        matches!(call, Call::SetWindowPos { .. } | Call::SetOwner { .. } | Call::SetExStyle { .. })
    };
    records.iter().filter(|r| !r.failed && write(&r.call)).map(|r| r.call.clone()).collect()
}

/// The style writes in `records`.
fn style_writes(records: &[Record]) -> usize {
    writes(records).iter().filter(|call| matches!(call, Call::SetExStyle { .. })).count()
}

/// Makes `owner` the owner of `x`, as the application can: "Sets a new owner for a top-level
/// window". The write moves nothing in the order.
fn reown(x: HWND, owner: HWND) {
    unsafe { util::set_window_long(x, GWLP_HWNDPARENT, owner as isize) };
}

/// Puts `x` in a band, alone, as the application can.
fn put_band(x: HWND, topmost: bool) {
    let after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe { SetWindowPos(x, after, 0, 0, 0, 0, NOZ) };
}

/// Puts `x` directly below `above`, alone, as the application can.
fn put_below(x: HWND, above: HWND) {
    unsafe { SetWindowPos(x, above, 0, 0, 0, 0, NOZ) };
}

/// Puts `x` at the top of its band, alone, without activating it.
fn lift(x: HWND) {
    unsafe { SetWindowPos(x, HWND_TOP, 0, 0, 0, 0, NOZ) };
}

/// Whether `w`'s taskbar bit, `WS_EX_APPWINDOW`, is set.
fn app_window(w: HWND) -> bool {
    unsafe { util::get_window_long(w, GWL_EXSTYLE) as u32 & WS_EX_APPWINDOW != 0 }
}

/// A message-only window of the test's thread, a child of `parent` if it is not null.
fn message_only(parent: HWND) -> HWND {
    let class = util::encode_wide("STATIC");
    let (style, parent) =
        if parent.is_null() { (WS_POPUP, HWND_MESSAGE) } else { (WS_CHILD, parent) };
    let hwnd = unsafe {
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
            util::get_instance_handle(),
            ptr::null(),
        )
    };
    assert!(!hwnd.is_null(), "CreateWindowExW: {}", std::io::Error::last_os_error());
    hwnd
}

/// The order's labels for a failure's message.
fn order(names: &[(&str, HWND)]) -> String {
    ts::labelled_order(names)
}

/// The order of `names` and the thread's activation state ([`ts::activation_state`]), for a gate
/// that rests on where Windows puts a new window; written to the test's output too, as a receipt.
fn placement(names: &[(&str, HWND)]) -> String {
    let receipt = format!("{}; {}", order(names), ts::activation_state(names));
    let _ = writeln!(std::io::stderr(), "placement: {receipt}");
    receipt
}

/// The thread's anchor K, shown and made its active window. Where Windows puts a new window of a
/// thread that has never had an active window depends on whether its process can set the
/// foreground window, which the session's activity changes; once a window of the thread is
/// active, a new window lands directly above the thread's highest visible window. A fixture that
/// arranges windows by creating them starts from K, and creates and shows each window in turn.
fn anchor() -> HWND {
    let k = ts::raw_window(NONE, 0);
    unsafe { ShowWindow(k, SW_SHOW) };
    activate(k);
    k
}

/// The state a fixture arranged from the anchor `k` rests on: `k` is still the thread's active
/// window. `receipt` is the fixture's [`placement`].
#[track_caller]
fn assert_anchored(k: HWND, receipt: &str) {
    let active = unsafe { GetActiveWindow() };
    assert_eq!(active, k, "gate: the anchor K the thread's active window: {receipt}");
}

/// What a [`Hook`] runs.
type Act = Box<dyn FnOnce(HWND)>;

/// A one-shot window procedure of the application's, as a subclass: at the first message `msg` of
/// its window for which `when` holds, after passing it on, it removes itself and runs `act`. It is
/// removed when dropped, if it has not run.
struct Hook {
    hwnd: HWND,
    id: usize,
    msg: u32,
    when: Box<dyn Fn(LPARAM) -> bool>,
    act: RefCell<Option<Act>>,
}

impl Hook {
    /// Whether it has run.
    fn ran(&self) -> bool {
        self.act.borrow().is_none()
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        if !self.ran() {
            unsafe { RemoveWindowSubclass(self.hwnd, Some(hook_proc), self.id) };
        }
    }
}

#[must_use]
fn hook(
    hwnd: HWND,
    msg: u32,
    when: impl Fn(LPARAM) -> bool + 'static,
    act: impl FnOnce(HWND) + 'static,
) -> Box<Hook> {
    static IDS: AtomicUsize = AtomicUsize::new(100);
    let id = IDS.fetch_add(1, Ordering::Relaxed);
    let (when, act) = (Box::new(when), RefCell::new(Some(Box::new(act) as Act)));
    let hook = Box::new(Hook { hwnd, id, msg, when, act });
    let data = &*hook as *const Hook as usize;
    unsafe { SetWindowSubclass(hwnd, Some(hook_proc), id, data) };
    hook
}

unsafe extern "system" fn hook_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    let hook = unsafe { &*(data as *const Hook) };
    if msg == hook.msg && !hook.ran() && (hook.when)(lparam) {
        let act = hook.act.borrow_mut().take().unwrap();
        unsafe { RemoveWindowSubclass(hwnd, Some(hook_proc), id) };
        act(hwnd);
    }
    result
}

/// A `WM_WINDOWPOSCHANGED` that moved its window below `after` (`WINDOWPOS.hwndInsertAfter`).
fn moved_after(after: HWND) -> impl Fn(LPARAM) -> bool {
    move |lparam| unsafe { (*(lparam as *const WINDOWPOS)).hwndInsertAfter } == after
}

/// A `WM_WINDOWPOSCHANGED` that moved its window in the z-order: `SWP_NOZORDER` not set.
fn z_move(lparam: LPARAM) -> bool {
    let flags = unsafe { (*(lparam as *const WINDOWPOS)).flags };
    flags & SWP_NOZORDER == 0
}

/// Any message.
fn always(_: LPARAM) -> bool {
    true
}

/// The calls of the owner change in `records`, from its start to its outcome.
fn call_of(records: &[Record]) -> &[Record] {
    let begin = records.iter().position(|r| r.call == Call::Mark("reseat")).expect("a call");
    let end = records.iter().rposition(|r| matches!(r.call, Call::Outcome(_))).unwrap();
    &records[begin..=end]
}

// ---------------------------------------------------------------------------------------------
// Every refusal before any change
// ---------------------------------------------------------------------------------------------

/// Whether `result` is the refusal `os` (an `Os` error) or a `NotSupported` one whose reason
/// contains `reason`.
#[track_caller]
fn assert_refused(case: &str, result: Result<(), RequestError>, os: bool, reason: &str) {
    match result {
        Err(RequestError::Os(_)) if os => {},
        Err(RequestError::NotSupported(error)) if !os && error.to_string().contains(reason) => {},
        other => panic!("{case}: {other:?}"),
    }
}

/// **Every refusal before any change, with nothing changed**: no write, the window's owner as it
/// was, and the owed table as it was. A message-only owner, a child window of one, and the desktop
/// window (`NotSupported`: the parent of their top-level window is not the desktop window); a
/// destroyed window (`Os`); a window of another thread; the window itself, a window it owns, and
/// one it owns through another (`NotSupported`: a cycle); a call from another thread, `Some` and
/// `None` (`NotSupported`); and a child window's and an anchored window's call. Plants, each check
/// removed: the thread check (red: `None` from another thread); the message-only check (red: a
/// message-only owner); `IsWindow` (red: a destroyed owner refused as `NotSupported`); the owner's
/// thread (red: an owner of another thread); the cycle (red: W, P and X); `owner_settable` (red:
/// the child and the anchored window).
#[test]
fn refuse_every_refusal_changes_nothing() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("refusals", Duration::from_secs(30));
        let ft = ForeignThread::new(fx.desktop);
        let a = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "gate: W owned by A");
        let p = ts::raw_window(w.hwnd(), 0);
        let x = ts::raw_window(p, 0);
        let message = message_only(NONE);
        let message_child = message_only(message);
        let dead = ts::raw_window(NONE, 0);
        ts::destroy(dead);
        let foreign = ft.window(NONE, 0);
        owe(fx, p, w.hwnd());
        let edges = table(fx).edges();
        let desktop = unsafe { GetDesktopWindow() };

        let message_reason = "message-only";
        let cycle = "owned by itself";
        let cases = [
            ("a message-only owner", message, false, message_reason),
            ("a child of a message-only window", message_child, false, message_reason),
            ("the desktop window", desktop, false, message_reason),
            ("a destroyed window", dead, true, ""),
            ("a window of another thread", foreign, false, "another thread"),
            ("W itself", w.hwnd(), false, cycle),
            ("a window W owns", p, false, cycle),
            ("a window W owns through another", x, false, cycle),
        ];
        let unchanged = |case: &str, records: &[Record]| {
            assert!(writes(records).is_empty(), "{case}: {:?}", writes(records));
            assert_eq!(ts::owner(w.hwnd()), a.hwnd(), "{case}: W's owner kept");
            assert_eq!(table(fx).edges(), edges, "{case}: the owed table kept");
        };
        for (case, owner, os, reason) in cases {
            let result = w.set_owner_window(Some(owner));
            let records = trace::take();
            assert_refused(case, result, os, reason);
            assert!(outcomes(&records).is_empty(), "{case}: refused before the call's steps");
            unchanged(case, &records);
        }

        // From another thread, which pumps nothing of the loop's: the loop's thread pumps
        // meanwhile, so a call that went on would not wait on it.
        let b = shown(fx, WindowLevel::Normal);
        trace::take();
        for owner in [Some(b.hwnd()), None] {
            let w = &w;
            let sent = owner.map(|hwnd| hwnd as isize);
            let result = std::thread::scope(|s| {
                let call = s.spawn(move || w.set_owner_window(sent.map(|h| h as HWND)));
                ts::pump_until(|| call.is_finished(), Duration::from_secs(10));
                call.join().unwrap()
            });
            let case = format!("another thread, {owner:?}");
            assert_refused(&case, result, false, "event loop's thread");
            unchanged(&case, &trace::take());
        }

        // A child window and an anchored window.
        let handle =
            rwh_06::Win32WindowHandle::new(std::num::NonZeroIsize::new(a.hwnd() as isize).unwrap());
        let parent = Some(rwh_06::RawWindowHandle::Win32(handle));
        let child = fx.window(unsafe { ts::attributes(NONE).with_parent_window(parent) });
        assert!(child.state().window_flags.contains(WindowFlags::CHILD), "gate: a child");
        let popup = fx.window(unsafe {
            ts::attributes(NONE)
                .with_window_type(winit_core::window::WindowType::Popup)
                .with_parent_window(parent)
        });
        assert!(popup.state().window_flags.contains(WindowFlags::ANCHORED), "gate: anchored");
        trace::take();
        for (case, window) in [("a child window", &child), ("an anchored window", &popup)] {
            let before = ts::owner(window.hwnd());
            for owner in [Some(b.hwnd()), None] {
                let result = window.set_owner_window(owner);
                assert_refused(case, result, false, "");
                assert_eq!(ts::owner(window.hwnd()), before, "{case}: its owner kept");
            }
            assert!(writes(&trace::take()).is_empty(), "{case}");
        }
    });
}

// ---------------------------------------------------------------------------------------------
// What the setter establishes before it writes: its family, and the window its handle names
// ---------------------------------------------------------------------------------------------

/// **A failed membership read makes no write** (the setter): W, ordinary, owns H, an ordinary
/// window of another thread, and P, an ordinary window the application made, with (P, W) owed; R is
/// topmost. With the top-level windows' enumeration made to fail, `W.set_owner_window(Some(R))`
/// returns `Os` naming W's unknown family, before any write: W keeps no owner and its band, the
/// repair state is set, (P, W) is still owed and nothing new is, and every window keeps its band
/// and place. Once the enumeration works, the same call is refused over H, which W's promotion
/// would leave ordinary under it; once H is gone, it makes W owned by R and topmost above it, with
/// P knit above W. Plant: a failed pass read as the windows it listed (red: W promoted and owned by
/// R, H left ordinary under it).
#[test]
fn enum_a_failed_membership_read_makes_the_setter_write_nothing() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(r);
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        owe(fx, p, w.hwnd());
        let (wh, ph) = (id(w.hwnd()), id(p));
        let order = ts::z_order();

        trace::start();
        trace::fail_when(|call| *call == Call::EnumWindows);
        let (failed, records) = seat_records(&w, Some(r));
        trace::heal();
        assert_eq!(failed, Outcome::Failed(Failure::Membership(wh)));
        assert!(writes(&records).is_empty(), "no write: {:?}", writes(&records));
        assert!(ts::owner(w.hwnd()).is_null(), "W keeps no owner");
        assert_bands(&[("W", w.hwnd(), false), ("P", p, false), ("H", h, false)]);
        // The system can add windows of its own to the desktop meanwhile: every window that was
        // there keeps its place.
        let kept: Vec<HWND> = ts::z_order().into_iter().filter(|h| order.contains(h)).collect();
        assert_eq!(kept, order, "every window in its place");
        assert!(w.state().owner_repair, "the repair state set");
        assert_eq!(table(fx).edges(), [(ph, wh)], "(P, W) still owed, nothing new");

        let (refused, records) = seat_records(&w, Some(r));
        assert!(matches!(refused, Outcome::DeclinedWhole(_)), "{refused:?}");
        assert!(writes(&records).is_empty() && ts::owner(w.hwnd()).is_null(), "refused over H");

        ft.destroy(h);
        assert_eq!(seat(&w, Some(r)), Outcome::Applied);
        assert_eq!(ts::owner(w.hwnd()), r, "W owned by R");
        assert_bands(&[("W", w.hwnd(), true), ("P", p, true), ("R", r, true)]);
        assert!(ts::above(w.hwnd(), r) && ts::knit_above(p, w.hwnd()), "W above R, P above W");
        assert!(!w.state().owner_repair && table(fx).edges().is_empty());
    });
}

/// **A handle that names another winit window makes the setter write nothing**: W1 is destroyed
/// with its owner while its `Window` lives on, and its handle is made to name W2, another winit
/// window, as a reused handle would name it. `set_owner_window` on W1, to R and to none, returns
/// `Os` before the call reads anything through the handle or writes: W2 keeps no owner and its
/// band. Plant: the lifetime not compared, the registry's listing of the handle taken for the
/// window (red: W2 made owned by R).
#[test]
fn enum_a_handle_naming_another_winit_window_makes_the_setter_write_nothing() {
    ts::run(|fx| {
        let mut w1 = destroyed_with_its_owner(fx);
        let w2 = shown(fx, WindowLevel::Normal);
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(r);
        let w1h = w1.set_handle(w2.hwnd());
        trace::start();
        for owner in [Some(r), None] {
            let result = w1.set_owner_window(owner);
            let records = trace::take();
            assert!(matches!(result, Err(RequestError::Os(_))), "{owner:?}: {result:?}");
            assert!(outcomes(&records).is_empty(), "{owner:?}: no call's steps");
            assert!(writes(&records).is_empty(), "{owner:?}: {:?}", writes(&records));
        }
        assert!(ts::owner(w2.hwnd()).is_null() && !ts::topmost(w2.hwnd()), "W2 as it was");
        w1.set_handle(w1h);
    });
}

/// **A handle that names a window whose user data is not winit's makes the setter read nothing
/// through it**: W1 is destroyed with its owner while its `Window` lives on, and its handle is made
/// to name X, a window the application made, whose `GWL_USERDATA` holds an address that cannot be
/// read. `set_owner_window` on W1, to R and to none, returns `Os` before the call reads anything
/// through X's user data or writes. Plant: the lifetime read through the handle's user data (red:
/// the read faults).
#[test]
fn enum_a_handle_naming_a_window_whose_data_is_not_winit_s_makes_the_setter_read_nothing() {
    ts::run(|fx| {
        let mut w1 = destroyed_with_its_owner(fx);
        let x = ts::raw_window(NONE, 0);
        // The first page of the address space is never mapped: a read through it faults.
        unsafe { util::set_window_long(x, GWL_USERDATA, 8) };
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        let w1h = w1.set_handle(x);
        trace::start();
        for owner in [Some(r), None] {
            let result = w1.set_owner_window(owner);
            let records = trace::take();
            assert!(matches!(result, Err(RequestError::Os(_))), "{owner:?}: {result:?}");
            assert!(outcomes(&records).is_empty(), "{owner:?}: no call's steps");
            assert!(writes(&records).is_empty(), "{owner:?}: {:?}", writes(&records));
        }
        assert!(ts::owner(x).is_null(), "X keeps no owner");
        w1.set_handle(w1h);
        ts::destroy(x);
    });
}

/// **A handle reused at the same address makes the setter write nothing**: W, a winit window,
/// shown, is registered again, as a window that reused its handle and its `WindowData`'s address
/// would be, while W's own `Window` keeps its lifetime: the handle, the user data and the state it
/// reaches are all W's, and only the lifetime tells the two apart. `set_owner_window` on W, to R
/// and to none, returns `Os` before the call writes: W keeps no owner and its band. Plants: the
/// lifetime read through the handle's user data (red: W made owned by R); the lifetime not compared
/// (red: the same).
#[test]
fn enum_a_handle_reused_at_the_same_data_address_makes_the_setter_write_nothing() {
    ts::run(|fx| {
        let w = shown(fx, WindowLevel::Normal);
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(r);
        fx.event_loop.0.register_again(w.id());
        trace::start();
        for owner in [Some(r), None] {
            let result = w.set_owner_window(owner);
            let records = trace::take();
            assert!(matches!(result, Err(RequestError::Os(_))), "{owner:?}: {result:?}");
            assert!(outcomes(&records).is_empty(), "{owner:?}: no call's steps");
            assert!(writes(&records).is_empty(), "{owner:?}: {:?}", writes(&records));
        }
        assert!(ts::owner(w.hwnd()).is_null() && !ts::topmost(w.hwnd()), "W as it was");
    });
}

/// What [`reseat_inside`] acts on: the window that reuses a handle, and the owner it is given.
struct Reseat<'a> {
    fx: &'a Fixture<'a>,
    reused: &'a Window,
    owner: HWND,
}

/// A window procedure of the application's, as a subclass, that inside its window's first
/// `WM_WINDOWPOSCHANGED` records the destruction of the window at the handle of
/// [`Reseat::reused`] with its lifetime, as that window's `WM_NCDESTROY` does, registers the handle
/// again, as the window that reuses it would be, gives the `Window` that new lifetime, makes
/// [`Reseat::owner`] its owner, and removes itself.
unsafe extern "system" fn reseat_inside(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe { RemoveWindowSubclass(hwnd, Some(reseat_inside), id) };
        let reseat = unsafe { &*(data as *const Reseat<'_>) };
        let runner = &reseat.fx.event_loop.0;
        let n = reseat.reused;
        let old = n.state().lifetime;
        runner.bands.forget(n.hwnd(), old);
        let new = runner.register_again(n.id());
        n.state().lifetime = new;
        let _ = n.set_owner_window(Some(reseat.owner));
    }
    result
}

/// **A nested owner change on a window that reuses a handle an outer call recorded destroyed
/// places it**: W, ordinary, is promoted by `AlwaysOnTop`. Inside W's band call a window procedure
/// of the application's records the destruction of the window at N's handle, as its
/// `WM_NCDESTROY` would, and the window that reuses the handle is N, a winit window registered with
/// a new lifetime, unowned and below R, an ordinary window the application made. The procedure
/// makes `N.set_owner_window(Some(R))`, nested in W's call: it starts with N alive, places N
/// directly above R and attaches it. Plant: the destruction records kept by handle (red: the nested
/// call takes N for the destroyed window, skips its placement and attach, and fails naming N).
#[test]
fn enum_a_nested_owner_change_on_a_window_that_reuses_a_destroyed_handle_places_it() {
    ts::run(|fx| {
        let w = shown(fx, WindowLevel::Normal);
        let n = shown(fx, WindowLevel::Normal);
        let r = ts::raw_window(NONE, 0);
        ts::show(r);
        put_below(n.hwnd(), r);
        let reseat = Reseat { fx, reused: &n, owner: r };
        let data = &reseat as *const Reseat<'_> as usize;
        unsafe { SetWindowSubclass(w.hwnd(), Some(reseat_inside), 1, data) };

        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        let outcomes = outcomes(&trace::take());
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Applied], "the nested call, then W's");
        assert_eq!(ts::owner(n.hwnd()), r, "N owned by R");
        let names = [("N", n.hwnd()), ("R", r), ("W", w.hwnd())];
        assert!(ts::knit_above(n.hwnd(), r), "N placed above R: {}", order(&names));
        assert!(ts::topmost(w.hwnd()), "W promoted");
    });
}

// ---------------------------------------------------------------------------------------------
// Owner changes in the shapes that broke earlier forms of the setter
// ---------------------------------------------------------------------------------------------

/// **The owner write alone moves nothing**: `SetWindowLongPtrW(GWLP_HWNDPARENT)` on a window below
/// its new owner, and on one above it, under an ordinary and a topmost owner: the desktop's order
/// and every band are as they were. That is why the setter places the window explicitly.
#[test]
fn reown_the_owner_write_alone_moves_nothing() {
    ts::Desktop::new().enter();
    for owner_topmost in [false, true] {
        let a = ts::raw_window(NONE, if owner_topmost { WS_EX_TOPMOST } else { 0 });
        let below = ts::raw_window(NONE, 0);
        let x = ts::raw_window(NONE, 0);
        let above = ts::raw_window(NONE, 0);
        for hwnd in [a, below, x, above] {
            ts::show(hwnd);
        }
        put_below(below, a);
        let order_before = ts::z_order();
        let bands: Vec<bool> = [a, below, x, above].iter().map(|&h| ts::topmost(h)).collect();
        reown(below, a);
        reown(above, a);
        assert_eq!(ts::owner(below), a, "gate: written");
        assert_eq!(ts::z_order(), order_before, "the order kept (owner topmost {owner_topmost})");
        let after: Vec<bool> = [a, below, x, above].iter().map(|&h| ts::topmost(h)).collect();
        assert_eq!(after, bands, "every band kept (owner topmost {owner_topmost})");
        for hwnd in [above, below, x, a] {
            ts::destroy(hwnd);
        }
    }
}

/// **An unrelated window active**: XA active, a topmost O made before W, and T, an unrelated
/// topmost window, directly above O; W owning P: W gets O. W and P promoted, W directly above O, P
/// above W, XA still active. The band calls put W and then P at the top of the topmost band, and
/// W's placement moves W to where O stood, below T: only the knit puts P back above W. Plants: no
/// `NOZ` (red: a group move); no subtree step (red: T between P and W). (No stale last error
/// reaches the attach here: a write judged by its error code is red on
/// `reown_a_write_is_judged_by_reading_the_owner_back`.)
#[test]
fn reown_with_an_unrelated_window_active() {
    ts::run(|fx| {
        let xa = active_window();
        let o = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(o);
        let t = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(t);
        unsafe { SetWindowPos(t, HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        unsafe { SetWindowPos(o, t, 0, 0, 0, 0, NOZ) };
        assert!(ts::directly_above(t, o), "gate: T directly above O");
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        // W at the bottom, P directly above it: W's placement moves it up past P.
        put_below(w.hwnd(), xa);
        put_below(p, xa);
        put_below(w.hwnd(), p);
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied);
        let names = [("O", o), ("T", t), ("W", w.hwnd()), ("P", p), ("XA", xa)];
        assert_eq!(ts::owner(w.hwnd()), o);
        assert_bands(&[("O", o, true), ("W", w.hwnd(), true), ("P", p, true), ("XA", xa, false)]);
        assert!(ts::topmost(t), "T keeps its band");
        assert!(ts::knit_above(w.hwnd(), o), "W directly above O: {}", order(&names));
        assert!(ts::knit_above(p, w.hwnd()), "P above W: {}", order(&names));
        assert_eq!(unsafe { GetActiveWindow() }, xa, "nothing activated");
    });
}

/// **A hidden owner**: W hidden, then shown, under a hidden O, with an unrelated window X active: W
/// gets O, and is directly above it. It pins the outcome: nothing the call positions has an owner
/// or an owned window when it moves (W gets O only at the attach), so no `NOZ` is red on
/// `reown_with_an_unrelated_window_active` and `reown_from_a_former_topmost_owner`, not here.
#[test]
fn reown_under_a_hidden_owner() {
    ts::run(|fx| {
        let x = active_window();
        for w_shown in [false, true] {
            let o = ts::raw_window(NONE, 0);
            let w = quiet(fx, NONE, WindowLevel::Normal);
            if w_shown {
                w.set_visible(true);
            }
            put_below(o, x);
            trace::start();
            assert_eq!(seat(&w, Some(o)), Outcome::Applied, "W shown {w_shown}");
            assert_eq!(ts::owner(w.hwnd()), o);
            let names = [("O", o), ("W", w.hwnd()), ("X", x)];
            assert!(ts::knit_above(w.hwnd(), o), "W shown {w_shown}: {}", order(&names));
            assert_eq!(unsafe { GetActiveWindow() }, x, "nothing activated");
            drop(w);
            ts::destroy(o);
            ts::pump();
        }
    });
}

/// **A former topmost owner**: W owned by a topmost A, so topmost too; O owns a topmost D, and Q a
/// topmost R. W gets the ordinary O: W demoted and directly above O; A, D and R keep their bands.
/// Plant: no `NOZ` (red: a group move). (Without the detach, W's demotion with `NOZ` still leaves
/// A topmost, and the end state is the same: no detach is red on
/// `detach_w_is_never_ordinary_under_or_below_its_owner_during_the_call`, which reads W during the
/// call, and on `reown_unowning_with_an_own_level`.)
#[test]
fn reown_from_a_former_topmost_owner() {
    ts::run(|fx| {
        let a = ts::raw_window(NONE, WS_EX_TOPMOST);
        let o = ts::raw_window(NONE, 0);
        let d = ts::raw_window(o, WS_EX_TOPMOST);
        let q = ts::raw_window(NONE, 0);
        let r = ts::raw_window(q, WS_EX_TOPMOST);
        for hwnd in [a, o, d, q, r] {
            ts::show(hwnd);
        }
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(a)), Outcome::Applied, "gate: W owned by A");
        assert!(ts::topmost(w.hwnd()), "gate: W topmost under A");
        assert_eq!(seat(&w, Some(o)), Outcome::Applied);
        assert_eq!(ts::owner(w.hwnd()), o);
        let bands = [("A", a, true), ("O", o, false), ("D", d, true), ("Q", q, false)];
        assert_bands(&bands);
        assert_bands(&[("R", r, true), ("W", w.hwnd(), false)]);
        let names = [("A", a), ("O", o), ("D", d), ("Q", q), ("R", r), ("W", w.hwnd())];
        assert!(ts::knit_above(w.hwnd(), o), "W directly above O: {}", order(&names));
        assert!(ts::above(d, o) && ts::above(r, q), "D and R above their owners");
    });
}

/// **An own level over an owned owner**: Q owns O and a topmost R; W, always on top by its own
/// level, gets O: W topmost, O, Q ordinary, R topmost, O still above Q. The call positions no
/// window (W keeps its band, and W and O are in different bands), so none of the owner changes'
/// plants above reaches this fixture: it pins the outcome. The fixture starts from the anchor and
/// creates and shows each window in turn, O above Q. Plant: the anchor not activated (red: the
/// state gate).
#[test]
fn reown_an_own_level_over_an_owned_owner() {
    ts::run(|fx| {
        let k = anchor();
        let q = raw_shown(NONE, 0);
        let o = raw_shown(q, 0);
        let r = raw_shown(q, WS_EX_TOPMOST);
        let w = shown(fx, WindowLevel::AlwaysOnTop);
        let names = [("Q", q), ("O", o), ("R", r), ("W", w.hwnd()), ("K", k)];
        let receipt = placement(&names);
        assert_anchored(k, &receipt);
        assert!(ts::above(o, q), "gate: O above Q: {receipt}");
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied);
        assert_eq!(ts::owner(w.hwnd()), o);
        assert_bands(&[("Q", q, false), ("O", o, false), ("R", r, true), ("W", w.hwnd(), true)]);
        assert!(ts::above(o, q) && ts::above(w.hwnd(), o), "{}", order(&names));
    });
}

/// **Unowning with an own level, and the same with XA**: W, always on top by its own level, owned
/// by an ordinary O, owns P, above it. `None`: W has no owner, keeps its band, and P stays above it
/// and topmost. With an unrelated window XA active, XA stays active. Plant: no detach (red: W still
/// owned).
#[test]
fn reown_unowning_with_an_own_level() {
    ts::run(|fx| {
        for with_xa in [false, true] {
            let xa = with_xa.then(active_window);
            let o = ts::raw_window(NONE, 0);
            ts::show(o);
            let w = shown(fx, WindowLevel::AlwaysOnTop);
            trace::start();
            assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate: W owned by O");
            let p = ts::raw_window(w.hwnd(), 0);
            ts::show(p);
            assert!(ts::topmost(p) && ts::above(p, w.hwnd()), "gate: P topmost above W");
            assert_eq!(seat(&w, None), Outcome::Applied, "XA {with_xa}");
            assert!(ts::owner(w.hwnd()).is_null(), "XA {with_xa}: W has no owner");
            assert_bands(&[("W", w.hwnd(), true), ("P", p, true), ("O", o, false)]);
            assert!(ts::above(p, w.hwnd()), "XA {with_xa}: P above W");
            if let Some(xa) = xa {
                assert_eq!(unsafe { GetActiveWindow() }, xa, "XA still active");
                ts::destroy(xa);
            }
            drop(w);
            ts::destroy(o);
            ts::pump();
        }
    });
}

/// **An owner write is judged by reading `GW_OWNER` back**: the attach of an unowned W, whose
/// previous owner value is 0, made with `ERROR_INVALID_WINDOW_HANDLE` (1400) left in the thread's
/// last error. `SetWindowLongPtrW` "does not clear the last error information" when the previous
/// value is zero, so the error reads 1400 though the write took effect: the call succeeds. Plant:
/// the write judged by its return and last error (red: `Os`).
#[test]
fn reown_a_write_is_judged_by_reading_the_owner_back() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, 0);
        ts::show(o);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        trace::at_mark("owner write", |_| unsafe { SetLastError(1400) });
        assert_eq!(seat(&w, Some(o)), Outcome::Applied);
        assert_eq!(ts::owner(w.hwnd()), o);
    });
}

// ---------------------------------------------------------------------------------------------
// A call that finds nothing off writes nothing
// ---------------------------------------------------------------------------------------------

/// **A healthy repeat writes nothing**: after an owner change into a topmost owner, and after one
/// into an ordinary owner, the same call again sends no `SetWindowPos`, no owner write and no style
/// write, and is `Unchanged`; so is `None` on an unowned window. Plant: a restack regardless of
/// state (red: W placed again). (The repair state is clear here: the state making W's placement
/// run is red on `noop_a_same_owner_band_repair_leaves_w_above_an_unrelated_window`.)
#[test]
fn noop_a_healthy_repeat_writes_nothing() {
    ts::run(|fx| {
        for topmost in [true, false] {
            let o = ts::raw_window(NONE, if topmost { WS_EX_TOPMOST } else { 0 });
            ts::show(o);
            let w = shown(fx, WindowLevel::Normal);
            let p = ts::raw_window(w.hwnd(), 0);
            ts::show(p);
            trace::start();
            assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
            let (outcome, records) = seat_records(&w, Some(o));
            assert_eq!(outcome, Outcome::Unchanged, "topmost {topmost}");
            assert!(writes(&records).is_empty(), "topmost {topmost}: {:?}", writes(&records));
            drop(w);
            ts::destroy(o);
            ts::pump();
        }
        let w = shown(fx, WindowLevel::Normal);
        let (outcome, records) = seat_records(&w, None);
        assert_eq!(outcome, Outcome::Unchanged);
        assert!(writes(&records).is_empty(), "{:?}", writes(&records));
    });
}

/// **A same-owner band repair never places W**: W owned by an ordinary R with an unrelated X
/// between them, W made topmost by the application. The equal `Some(R)` demotes W, which lands
/// above all ordinary windows, so still above X. Plants: a restack regardless of state (red: W
/// directly above R, below X); the state making W's placement run (red: the same).
#[test]
fn noop_a_same_owner_band_repair_leaves_w_above_an_unrelated_window() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, 0);
        ts::show(r);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(r)), Outcome::Applied, "gate");
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        put_below(x, w.hwnd());
        put_band(w.hwnd(), true);
        let names = [("R", r), ("W", w.hwnd()), ("X", x)];
        assert!(ts::above(x, r), "gate: X above R: {}", order(&names));
        assert_eq!(seat(&w, Some(r)), Outcome::Applied);
        assert!(!ts::topmost(w.hwnd()), "W demoted");
        assert!(ts::above(w.hwnd(), x), "W still above X: {}", order(&names));
    });
}

/// **A band repair of one member knits only its own pair**: W owns x, a winit window at `Normal`,
/// and a sibling S, with an unrelated U between S and W; x made topmost by the application. The
/// equal `Some(R)` demotes x and knits it above W; S is not placed, and stays above U. Plant: the
/// state making a call knit every pair (red: S placed below U).
#[test]
fn noop_a_band_repair_of_one_member_leaves_its_sibling() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, 0);
        ts::show(r);
        let w = shown(fx, WindowLevel::Normal);
        let x_window = shown(fx, WindowLevel::Normal);
        let x = x_window.hwnd();
        trace::start();
        assert_eq!(seat(&w, Some(r)), Outcome::Applied, "gate");
        assert_eq!(seat(&x_window, Some(w.hwnd())), Outcome::Applied, "gate");
        let s = ts::raw_window(w.hwnd(), 0);
        let u = ts::raw_window(NONE, 0);
        for hwnd in [s, u] {
            ts::show(hwnd);
        }
        put_below(u, s);
        put_band(x, true);
        let names = [("R", r), ("W", w.hwnd()), ("x", x), ("S", s), ("U", u)];
        assert!(ts::above(s, u) && ts::above(u, w.hwnd()), "gate: {}", order(&names));
        let (outcome, records) = seat_records(&w, Some(r));
        assert_eq!(outcome, Outcome::Applied);
        assert!(!ts::topmost(x) && ts::knit_above(x, w.hwnd()), "x knit: {}", order(&names));
        let s_named = |&(h, ..): &(isize, isize, u32)| h == id(s);
        assert!(!positions(&records).iter().any(s_named), "S not placed");
        assert!(ts::above(s, u), "S still above U: {}", order(&names));
    });
}

/// **`None` on an owned W whose bands need no change sends no `SetWindowPos`**, the repair state
/// clear on entry: only the detach, and the taskbar step.
#[test]
fn noop_none_with_nothing_to_band_positions_nothing() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, 0);
        ts::show(o);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
        assert!(!w.state().owner_repair, "gate: the state clear");
        let (outcome, records) = seat_records(&w, None);
        assert_eq!(outcome, Outcome::Applied);
        assert!(positions(&records).is_empty(), "{:?}", positions(&records));
        assert!(ts::owner(w.hwnd()).is_null());
    });
}

// ---------------------------------------------------------------------------------------------
// The taskbar step and the read-back
// ---------------------------------------------------------------------------------------------

/// **The taskbar bit follows the owner**: an owned window has no `WS_EX_APPWINDOW`, and its flags
/// say so (`ON_TASKBAR` clear), so that a later flag change keeps it off; unowned, both come back.
/// Only that bit is written. Plant: the cached flag not set (red: a later flag change writes the
/// bit back).
#[test]
fn taskbar_the_bit_follows_the_owner() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, 0);
        ts::show(o);
        let w = shown(fx, WindowLevel::Normal);
        assert!(app_window(w.hwnd()), "gate: an unowned window has the bit");
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied);
        assert!(!app_window(w.hwnd()), "owned: no taskbar bit");
        assert!(!w.state().window_flags.contains(WindowFlags::ON_TASKBAR), "the cached flag");
        w.set_resizable(false);
        assert!(!app_window(w.hwnd()), "a later flag change keeps it off");
        assert_eq!(seat(&w, None), Outcome::Applied);
        assert!(app_window(w.hwnd()), "unowned: the bit back");
        assert!(w.state().window_flags.contains(WindowFlags::ON_TASKBAR));
    });
}

/// **A window procedure that re-owns W during the taskbar step's write is caught by the
/// read-back**: a one-shot procedure on W re-owns W to Z in `WM_STYLECHANGED` during the taskbar
/// step. The read-back runs after it, so the call returns `Os` naming W's owner, and the repair
/// state stays set. Plant: the taskbar step after the read-back (red: `Ok`).
#[test]
fn readback_a_re_owner_during_the_style_write_is_caught() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, 0);
        let z = ts::raw_window(NONE, 0);
        let w = shown(fx, WindowLevel::Normal);
        let _hook = hook(w.hwnd(), WM_STYLECHANGED, always, move |w| reown(w, z));
        trace::start();
        assert_eq!(seat(&w, Some(r)), Outcome::Failed(Failure::Owner(id(w.hwnd()))));
        assert_eq!(ts::owner(w.hwnd()), z, "gate: re-owned during the style write");
        assert!(w.state().owner_repair, "the repair state stays set");
    });
}

/// **A failed style write does not stop the call**: the taskbar step's write made to fail, the
/// read-back still runs, the call returns `Os` naming the write, and the repair state is not kept
/// (read straight after the call); the next call writes the bit. Plant: a failed style write
/// keeping the state (red: the repair state set).
#[test]
fn readback_a_failed_style_write_is_reported_and_redone() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, 0);
        let w = shown(fx, WindowLevel::Normal);
        let wh = id(w.hwnd());
        trace::start();
        trace::fail_when(move |call| matches!(*call, Call::SetExStyle { hwnd, .. } if hwnd == wh));
        let (outcome, records) = seat_records(&w, Some(r));
        trace::heal();
        assert_eq!(outcome, Outcome::Failed(Failure::Style(wh)));
        let failed_write = records.iter().position(|r| r.failed).expect("gate: the write");
        let read_back = records[failed_write..]
            .iter()
            .any(|r| matches!(r.call, Call::GetWindow { hwnd, .. } if hwnd == wh));
        assert!(read_back, "the read-back ran after the failed write");
        assert!(!w.state().owner_repair, "a failed style write does not keep the state");
        assert!(app_window(w.hwnd()), "gate: the bit still on");
        let (outcome, records) = seat_records(&w, Some(r));
        assert_eq!(outcome, Outcome::Applied);
        assert_eq!(style_writes(&records), 1, "the next call writes the bit");
        assert!(!app_window(w.hwnd()));
    });
}

/// **R's bit is read back**: a one-shot procedure on W promotes R inside the taskbar step's style
/// write, after the attach. (Inside the first call of W's placement it would not last: its second
/// call, R placed below the ordinary W, takes R out of the topmost band.) The call returns `Os`
/// naming R's band, with the repair state set. Plant: the read-back removed (red: `Ok`).
#[test]
fn readback_the_owner_s_band_is_read_back() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, 0);
        ts::show(r);
        let w = shown(fx, WindowLevel::Normal);
        let _hook = hook(w.hwnd(), WM_STYLECHANGED, always, move |_| put_band(r, true));
        trace::start();
        assert_eq!(seat(&w, Some(r)), Outcome::Failed(Failure::ReadBack(id(r))));
        assert!(w.state().owner_repair);
    });
}

/// A `WM_STYLECHANGING` handler of the application's, as a subclass, that keeps the old taskbar
/// bit.
unsafe extern "system" fn keep_taskbar_bit(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_STYLECHANGING && wparam as i32 == GWL_EXSTYLE {
        let style = unsafe { &mut *(lparam as *mut STYLESTRUCT) };
        style.styleNew = (style.styleNew & !WS_EX_APPWINDOW) | (style.styleOld & WS_EX_APPWINDOW);
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// **A handler that keeps the old taskbar bit**: `WM_STYLECHANGING` keeps `WS_EX_APPWINDOW` on an
/// owned W. The call returns `Os` naming the taskbar style, the cached flag follows the owner read
/// (no `ON_TASKBAR`), the read-back makes no style write of its own, and the repair state is not
/// set; the next setter call writes the bit again. Plant: a corrective style write at the read-back
/// (red: the handler sees a second write).
#[test]
fn readback_a_handler_that_keeps_the_taskbar_bit() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, 0);
        let w = shown(fx, WindowLevel::Normal);
        unsafe { SetWindowSubclass(w.hwnd(), Some(keep_taskbar_bit), 7, 0) };
        trace::start();
        let (outcome, records) = seat_records(&w, Some(r));
        assert_eq!(outcome, Outcome::Failed(Failure::Taskbar(id(w.hwnd()))));
        assert_eq!(style_writes(&records), 1, "one style write: the read-back writes nothing");
        assert!(app_window(w.hwnd()), "gate: the handler kept the bit");
        assert!(!w.state().window_flags.contains(WindowFlags::ON_TASKBAR), "the cached flag");
        assert!(!w.state().owner_repair, "a taskbar mismatch alone sets no repair state");
        let (outcome, records) = seat_records(&w, Some(r));
        assert_eq!(outcome, Outcome::Failed(Failure::Taskbar(id(w.hwnd()))));
        assert_eq!(style_writes(&records), 1, "the next call writes the bit again");
        unsafe { RemoveWindowSubclass(w.hwnd(), Some(keep_taskbar_bit), 7) };
    });
}

// ---------------------------------------------------------------------------------------------
// Targets, a subclassed winit window, the sink, the detach, and the trace
// ---------------------------------------------------------------------------------------------

/// **Targets follow the owners**: a topmost O owning W owning P, W and P inheriting: unowning W
/// demotes P with it. An ordinary W owning P, under a new topmost O: P promoted, above W. Plant:
/// the live-bit formula (`own_top` from a window's own bit alone; red: P kept topmost).
#[test]
fn target_owned_windows_follow_their_owner_s_band() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(o);
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), true), ("P", p, true)]);
        assert!(ts::knit_above(p, w.hwnd()), "P promoted above W");
        assert_eq!(seat(&w, None), Outcome::Applied);
        assert_bands(&[("O", o, true), ("W", w.hwnd(), false), ("P", p, false)]);
        assert!(ts::above(p, w.hwnd()), "P above W");
    });
}

unsafe extern "system" fn pass_through(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// **A subclassed winit window is still winit's**: a winit window Y, always on top by its own level
/// and subclassed with `SetWindowSubclass`, owned by W, which a topmost O owns. Unowning W demotes
/// W; Y keeps its band, its level read from winit's registry. Plant: membership by window procedure
/// (red: Y read as inheriting, and demoted).
#[test]
fn subclass_a_subclassed_winit_window_keeps_its_own_level() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(o);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
        let y = quiet(fx, NONE, WindowLevel::AlwaysOnTop);
        y.set_visible(true);
        assert_eq!(seat(&y, Some(w.hwnd())), Outcome::Applied, "gate");
        unsafe { SetWindowSubclass(y.hwnd(), Some(pass_through), 9, 0) };
        assert_eq!(seat(&w, None), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("Y", y.hwnd(), true)]);
        unsafe { RemoveWindowSubclass(y.hwnd(), Some(pass_through), 9) };
    });
}

/// **The sink** (a stated behaviour): a re-seat moves a higher W, and its visible P, down to
/// directly above R, under the unrelated windows that were between, and nothing else moves.
#[test]
fn sink_a_higher_window_moves_down_to_its_new_owner() {
    ts::run(|fx| {
        let k = anchor();
        let r = raw_shown(NONE, 0);
        let u1 = raw_shown(NONE, 0);
        let u2 = raw_shown(NONE, 0);
        let w = shown(fx, WindowLevel::Normal);
        let p = raw_shown(w.hwnd(), 0);
        let names = [("R", r), ("U1", u1), ("U2", u2), ("W", w.hwnd()), ("P", p), ("K", k)];
        let (gate, receipt) = (ts::above(w.hwnd(), u2) && ts::above(u2, u1), placement(&names));
        assert_anchored(k, &receipt);
        assert!(gate, "gate: {receipt}");
        trace::start();
        assert_eq!(seat(&w, Some(r)), Outcome::Applied);
        assert!(ts::knit_above(w.hwnd(), r) && ts::knit_above(p, w.hwnd()), "{}", order(&names));
        assert!(ts::above(u2, u1) && ts::above(u1, p), "U1 and U2 kept: {}", order(&names));
    });
}

/// The record of [`record_detach`]: whether W, at a `WM_WINDOWPOSCHANGED` during the call, was
/// ordinary under a topmost owner or below its owner.
#[derive(Default)]
struct DetachRecord {
    broken: RefCell<Vec<String>>,
}

unsafe extern "system" fn record_detach(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        let record = unsafe { &*(data as *const DetachRecord) };
        let owner = ts::owner(hwnd);
        if !owner.is_null() {
            if ts::topmost(owner) && !ts::topmost(hwnd) {
                record.broken.borrow_mut().push("ordinary under a topmost owner".into());
            }
            if ts::above(owner, hwnd) {
                record.broken.borrow_mut().push("below its owner".into());
            }
        }
    }
    result
}

/// **The detach comes first**: a procedure on W records, at each `WM_WINDOWPOSCHANGED` during the
/// call, whether W is ordinary under a topmost owner or below its owner. On already-owned fixtures:
/// a former topmost owner (W owned by a topmost A gets an ordinary O), unowning with an own level
/// (W, on top by its own level, owned by O, unowned), and an own-level window under W (W owned by
/// a topmost O, owning P on top by its own level, unowned). Never. Plant: the detach removed (red: W demoted under its
/// topmost owner).
#[test]
fn detach_w_is_never_ordinary_under_or_below_its_owner_during_the_call() {
    ts::run(|fx| {
        let under = "an own-level window under W";
        for case in ["a former topmost owner", "unowning with an own level", under] {
            let own_level = case == "unowning with an own level";
            let a = ts::raw_window(NONE, if own_level { 0 } else { WS_EX_TOPMOST });
            let o = ts::raw_window(NONE, 0);
            ts::show(a);
            ts::show(o);
            let level = if own_level { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
            let w = shown(fx, level);
            trace::start();
            assert_eq!(seat(&w, Some(a)), Outcome::Applied, "{case}: gate");
            let p = (case == under).then(|| {
                let p = quiet(fx, NONE, WindowLevel::AlwaysOnTop);
                p.set_visible(true);
                assert_eq!(seat(&p, Some(w.hwnd())), Outcome::Applied, "{case}: gate");
                p
            });
            let record = DetachRecord::default();
            let data = &record as *const DetachRecord as usize;
            unsafe { SetWindowSubclass(w.hwnd(), Some(record_detach), 11, data) };
            let target = if case == "a former topmost owner" { Some(o) } else { None };
            assert_eq!(seat(&w, target), Outcome::Applied, "{case}");
            unsafe { RemoveWindowSubclass(w.hwnd(), Some(record_detach), 11) };
            assert!(record.broken.borrow().is_empty(), "{case}: {:?}", record.broken.borrow());
            if let Some(p) = &p {
                assert!(ts::topmost(p.hwnd()), "{case}: P keeps its own level");
            }
            drop(p);
            drop(w);
            ts::destroy(a);
            ts::destroy(o);
            ts::pump();
        }
    });
}

/// Every check of the trace of one owner change on `w` to `r` (none if null): no z-order read
/// (only `GW_OWNER`), no window outside the family and `r` named, `SWP_NOACTIVATE` and [`NOZ`] on
/// every call, no `ShowWindow`, and no owner write but `w`'s.
fn assert_reseat_trace(records: &[Record], w: HWND, r: HWND, family: &[isize]) {
    for record in call_of(records) {
        match record.call {
            Call::GetWindow { command, .. } => {
                assert!(command != GW_HWNDNEXT && command != GW_HWNDPREV, "{record:?}");
            },
            Call::ShowWindow { .. } => panic!("the setter shows nothing: {record:?}"),
            Call::SetWindowPos { hwnd, after, flags } => {
                let named = |h: isize| family.contains(&h) || h == id(r);
                assert!(named(hwnd), "{hwnd:x} outside the family {family:x?} and R");
                assert_eq!(flags, NOZ, "{record:?}");
                let constant = after == HWND_TOPMOST as isize || after == HWND_NOTOPMOST as isize;
                assert!(constant || named(after), "{after:x} outside the family and R");
                assert_ne!(after, HWND_TOP as isize, "no HWND_TOP");
            },
            Call::SetOwner { hwnd, .. } => assert_eq!(hwnd, id(w), "only W's owner is written"),
            Call::SetExStyle { hwnd, .. } => assert_eq!(hwnd, id(w), "only W's style"),
            _ => {},
        }
    }
}

/// **The trace names only the family and the owner**: owner changes into a topmost and an ordinary
/// owner, a same-owner band repair and `None`, each of a W owning P and Q: no z-order read, only
/// the family and R named, `NOZ` on every call, no `ShowWindow`, only W's owner written. Plants: a
/// z-order walk added back; the band call without `SWP_NOACTIVATE`; `HWND_TOP` in place of W's
/// placement.
#[test]
fn trace_names_only_the_family_and_the_owner() {
    ts::run(|fx| {
        let r1 = ts::raw_window(NONE, WS_EX_TOPMOST);
        let r2 = ts::raw_window(NONE, 0);
        let x = ts::raw_window(NONE, 0);
        for hwnd in [r1, r2, x] {
            ts::show(hwnd);
        }
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&q, Some(p)), Outcome::Applied, "gate");
        ts::show(p);
        let family = [id(w.hwnd()), id(p), id(q.hwnd())];
        for (case, owner) in [("into a topmost R", Some(r1)), ("into an ordinary R", Some(r2))] {
            let (outcome, records) = seat_records(&w, owner);
            assert_eq!(outcome, Outcome::Applied, "{case}");
            assert!(!order_calls(&records).is_empty(), "gate: {case} wrote");
            assert_reseat_trace(&records, w.hwnd(), owner.unwrap(), &family);
        }
        put_band(p, true);
        let (outcome, records) = seat_records(&w, Some(r2));
        assert_eq!(outcome, Outcome::Applied, "a band repair");
        assert_reseat_trace(&records, w.hwnd(), r2, &family);
        let (outcome, records) = seat_records(&w, None);
        assert_eq!(outcome, Outcome::Applied, "None");
        assert_reseat_trace(&records, w.hwnd(), NONE, &family);
        assert_bands(&[("R1", r1, true), ("R2", r2, false), ("X", x, false)]);
    });
}

// ---------------------------------------------------------------------------------------------
// Retries: the repair state and the owed edges after a failed call
// ---------------------------------------------------------------------------------------------

/// Makes the second call of W's placement, `R` placed below `w`, fail until [`trace::heal`].
fn fail_second_half(w: HWND, r: HWND) {
    let (wh, rh) = (id(w), id(r));
    trace::fail_when(move |call| places(call, rh, wh));
}

/// The re-owner between the halves: W, owned by A, given R, all ordinary and shown; a one-shot
/// procedure on W re-owns W to R inside the first call of W's placement (W's `WM_WINDOWPOSCHANGED`
/// that put it below R), and the placement's second call is made to fail. The call fails, with W
/// below R, owned by R, and its edge above R owed and marked: the owner change is unfinished.
fn reowned_between_the_halves(fx: &Fixture<'_>, w: &Window, r: HWND) {
    let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, moved_after(r), move |w| reown(w, r));
    fail_second_half(w.hwnd(), r);
    let outcome = seat(w, Some(r));
    trace::heal();
    assert_eq!(outcome, Outcome::Failed(Failure::Place(id(w.hwnd()), id(r))), "gate");
    assert_eq!(ts::owner(w.hwnd()), r, "gate: re-owned to R");
    assert!(ts::above(r, w.hwnd()), "gate: W below R");
    assert_eq!(table(fx).marked(w.hwnd(), r), Some(true), "gate: (W, R) owed and marked");
}

/// A W owned by A, and an R, all ordinary and shown, R created last; W is then lifted to the top,
/// so that the first call of W's placement moves it.
fn owned_w_and_r(fx: &Fixture<'_>) -> (Window, Window, Window) {
    trace::start();
    let a = shown(fx, WindowLevel::Normal);
    let w = shown(fx, WindowLevel::Normal);
    assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "gate: W owned by A");
    let r = shown(fx, WindowLevel::Normal);
    lift(w.hwnd());
    (a, w, r)
}

/// **The root edge after a failed owner change** ([`reowned_between_the_halves`]): the call is
/// `Os`, W below R with (W, R) marked; the next equal `Some(R)` places W directly above R. Plant:
/// the root edge not owed after a failed owner change (red: the retry returns `Ok` with W below R).
#[test]
fn retry_an_unfinished_owner_change_is_finished_by_the_equal_call() {
    ts::run(|fx| {
        let (_a, w, r) = owned_w_and_r(fx);
        trace::start();
        reowned_between_the_halves(fx, &w, r.hwnd());
        let (outcome, records) = seat_records(&w, Some(r.hwnd()));
        assert_eq!(outcome, Outcome::Applied);
        let placed = (id(w.hwnd()), id(r.hwnd()), NOZ);
        assert!(order_calls(&records).contains(&placed), "W's placement");
        assert!(ts::knit_above(w.hwnd(), r.hwnd()), "W directly above R");
        assert!(table(fx).edges().is_empty() && !w.state().owner_repair);
    });
}

/// **The re-owner during a failed band call**: W, recorded always on top but ordinary, given an
/// ordinary R. W's promotion is its band call, during which a one-shot procedure on W re-owns W to
/// R; the call's read of W's bit after it is made to fail. The owner change is unfinished (its
/// attach never ran, and W's placement was not needed): (W, R) marked. `Normal` is then recorded on
/// W, and the next `Some(R)` places W directly above R. Plant: the mark minted only when W's
/// placement was needed and did not complete (red: W not placed).
#[test]
fn retry_a_re_owner_during_a_failed_band_call_leaves_the_edge_marked() {
    ts::run(|fx| {
        let a = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::AlwaysOnTop);
        trace::start();
        assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "gate: W owned by A");
        put_band(w.hwnd(), false);
        let r = shown(fx, WindowLevel::Normal);
        let rh = r.hwnd();
        let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, z_move, move |w| {
            reown(w, rh)
        });
        let wh = id(w.hwnd());
        let mut promoted = false;
        trace::fail_when(move |call| match *call {
            Call::SetWindowPos { hwnd, after, .. } if hwnd == wh => {
                promoted = after == HWND_TOPMOST as isize;
                false
            },
            Call::ReadExStyle(hwnd) if hwnd == wh && promoted => {
                promoted = false;
                true
            },
            _ => false,
        });
        let outcome = seat(&w, Some(rh));
        trace::heal();
        assert_eq!(outcome, Outcome::Failed(Failure::Band(wh)), "gate");
        assert_eq!(ts::owner(w.hwnd()), rh, "gate: re-owned to R");
        assert_eq!(table(fx).marked(w.hwnd(), rh), Some(true), "the edge marked");

        w.set_window_level(WindowLevel::Normal);
        trace::take();
        let (outcome, records) = seat_records(&w, Some(rh));
        assert_eq!(outcome, Outcome::Applied);
        assert!(order_calls(&records).contains(&(wh, id(rh), NOZ)), "W placed above R");
        assert!(ts::knit_above(w.hwnd(), rh));
    });
}

/// **A re-own to a third window Z between the halves of W's placement**: the second call made to
/// fail. W's edge above Z is marked: the next `Some(Z)` places W directly above Z, and so does, in
/// a second run, a call on Z (its knit of the owed edge).
#[test]
fn retry_a_re_own_to_a_third_window_is_finished_above_it() {
    ts::run(|fx| {
        for by_z in [false, true] {
            let (a, w, r) = owned_w_and_r(fx);
            let z = shown(fx, WindowLevel::Normal);
            let zh = z.hwnd();
            trace::start();
            let _hook =
                hook(w.hwnd(), WM_WINDOWPOSCHANGED, moved_after(r.hwnd()), move |w| reown(w, zh));
            fail_second_half(w.hwnd(), r.hwnd());
            let failed = seat(&w, Some(r.hwnd()));
            trace::heal();
            assert!(matches!(failed, Outcome::Failed(Failure::Place(..))), "gate: {failed:?}");
            assert_eq!(table(fx).marked(w.hwnd(), zh), Some(true), "(W, Z) marked");
            lift(zh);
            if by_z {
                z.set_window_level(WindowLevel::Normal);
                assert_eq!(outcome(), Outcome::Applied, "Z's call");
            } else {
                assert_eq!(seat(&w, Some(zh)), Outcome::Applied, "Some(Z)");
            }
            assert!(ts::knit_above(w.hwnd(), zh), "by Z {by_z}: W directly above Z");
            assert!(owed_of(fx, w.hwnd()).is_empty(), "by Z {by_z}: made");
            drop((a, w, r, z));
            ts::pump();
        }
    });
}

/// **W's own edge when its placement was not needed**: W, recorded always on top, its promotion
/// declined earlier over a window of another thread that has since closed, given an ordinary R. A
/// one-shot procedure in W's promotion promotes R and puts W below it. The call's attach completed,
/// so its own owner change is finished: `Os` (R's band), with (W, R) owed unmarked; R's next call,
/// `AlwaysOnTop` on R, knits W directly above R. Plant: W's own edge not owed when its placement
/// was not needed (red: W left below R after R's call).
#[test]
fn retry_w_s_edge_is_owed_unmarked_after_its_attach() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = shown(fx, WindowLevel::Normal);
        let h = ft.window(w.hwnd(), 0);
        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: declined");
        ft.destroy(h);
        assert!(!ts::topmost(w.hwnd()), "gate: W ordinary, its own level on top");
        let r = shown(fx, WindowLevel::Normal);
        let rh = r.hwnd();
        let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, z_move, move |w| {
            put_band(rh, true);
            put_below(w, rh);
        });
        assert_eq!(seat(&w, Some(rh)), Outcome::Failed(Failure::ReadBack(id(rh))));
        assert_eq!(ts::owner(w.hwnd()), rh, "gate: attached");
        assert!(ts::above(rh, w.hwnd()), "gate: W below R");
        assert_eq!(table(fx).marked(w.hwnd(), rh), Some(false), "(W, R) owed unmarked");
        r.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(w.hwnd(), rh), "W directly above R");
    });
}

/// **A failed retry carries the mark**: after [`reowned_between_the_halves`], the equal `Some(R)`
/// made to fail between the two calls of its placement of W leaves W below R again; the next
/// `Some(R)` places W above R. Plant: the mark dropped on a failed retry (red: the third call
/// returns `Ok` with W below R).
#[test]
fn retry_a_failed_retry_carries_the_mark() {
    ts::run(|fx| {
        let (_a, w, r) = owned_w_and_r(fx);
        trace::start();
        reowned_between_the_halves(fx, &w, r.hwnd());
        fail_second_half(w.hwnd(), r.hwnd());
        let outcome = seat(&w, Some(r.hwnd()));
        trace::heal();
        assert!(matches!(outcome, Outcome::Failed(Failure::Place(..))), "gate: {outcome:?}");
        assert!(ts::above(r.hwnd(), w.hwnd()), "gate: W below R again");
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(true), "the mark carried");
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied);
        assert!(ts::knit_above(w.hwnd(), r.hwnd()), "W directly above R");
    });
}

/// **The mark kept through an ancestor's failure**: after [`reowned_between_the_halves`], a level
/// call on R made to fail at its first placement (its knit of (W, R)), then `Some(R)`: W placed
/// directly above R. Plant: a mark cleared by an ancestor's failure (red: W left below R).
#[test]
fn retry_the_mark_survives_an_ancestor_s_failure() {
    ts::run(|fx| {
        let (_a, w, r) = owned_w_and_r(fx);
        trace::start();
        reowned_between_the_halves(fx, &w, r.hwnd());
        let (wh, rh) = (id(w.hwnd()), id(r.hwnd()));
        trace::fail_when(move |call| places(call, wh, rh));
        r.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(wh, rh)), "gate");
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(true), "the mark kept");
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied);
        assert!(ts::knit_above(w.hwnd(), r.hwnd()), "W directly above R");
    });
}

/// **A failed detach owes nothing**: A owns a visible W, with an unrelated X between them and
/// nothing owed; `W.set_owner_window(Some(B))` made to fail at the detach, nothing moved. Then
/// `W.set_owner_window(Some(A))` and an equal level request on A, as a consumer makes after a
/// setter call: neither places W, which stays above X. Plants: a mark from a failure that changed
/// nothing, or any entry from a failed detach (red: W sinks below X, at W's call or at A's).
#[test]
fn retry_a_failed_detach_owes_nothing() {
    ts::run(|fx| {
        let a = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let b = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "gate");
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        put_below(x, w.hwnd());
        let names = [("A", a.hwnd()), ("W", w.hwnd()), ("X", x)];
        assert!(ts::above(x, a.hwnd()), "gate: X between W and A: {}", order(&names));
        let wh = id(w.hwnd());
        trace::fail_when(
            move |call| matches!(*call, Call::SetOwner { hwnd, owner: 0 } if hwnd == wh),
        );
        let (failed, records) = seat_records(&w, Some(b.hwnd()));
        trace::heal();
        assert_eq!(failed, Outcome::Failed(Failure::Detach(wh)));
        assert!(order_calls(&records).is_empty(), "gate: nothing moved");
        assert!(table(fx).edges().is_empty(), "nothing owed");
        assert_eq!(ts::owner(w.hwnd()), a.hwnd(), "gate: W still A's");
        assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied);
        assert!(ts::above(w.hwnd(), x), "W's call: W still above X: {}", order(&names));
        a.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Unchanged);
        assert!(ts::above(w.hwnd(), x), "A's call: W still above X: {}", order(&names));
    });
}

/// **A failed detach keeps its repair state, also after a call made inside it ended clean**: A owns
/// W, whose taskbar bit a failed taskbar write left on. `W.set_owner_window(Some(B))` fails at the
/// detach with nothing moved, and its taskbar step repairs the bit; inside that style write a
/// window procedure on W makes the call `W.set_owner_window(Some(A))`, which finds nothing to write
/// and ends clean, clearing the repair state. The failed detach ends with its repair state set.
/// Plant: the repair state not set again after a failed detach (red: clear after the call).
#[test]
fn retry_a_failed_detach_keeps_the_repair_state_after_a_nested_clean_call() {
    ts::run(|fx| {
        let a = shown(fx, WindowLevel::Normal);
        let b = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let (ah, wh) = (a.hwnd(), id(w.hwnd()));
        trace::start();
        trace::fail_when(move |call| matches!(*call, Call::SetExStyle { hwnd, .. } if hwnd == wh));
        assert_eq!(seat(&w, Some(ah)), Outcome::Failed(Failure::Style(wh)), "gate");
        trace::heal();
        assert!(app_window(w.hwnd()), "gate: the bit left on");

        let inside = Rc::new(RefCell::new(None));
        let (result, called) = (inside.clone(), &w as *const Window);
        let _hook = hook(w.hwnd(), WM_STYLECHANGED, always, move |_| {
            let w = unsafe { &*called };
            *result.borrow_mut() = Some(w.set_owner_window(Some(ah)));
        });
        trace::fail_when(
            move |call| matches!(*call, Call::SetOwner { hwnd, owner: 0 } if hwnd == wh),
        );
        let (failed, records) = seat_records(&w, Some(b.hwnd()));
        trace::heal();
        assert_eq!(failed, Outcome::Failed(Failure::Detach(wh)), "gate");
        assert_eq!(style_writes(&records), 1, "gate: the taskbar step wrote");
        let clean = matches!(*inside.borrow(), Some(Ok(())));
        assert!(clean, "gate: the call inside ended clean: {:?}", inside.borrow());
        assert!(w.state().owner_repair, "the failed detach's repair state set");
    });
}

/// **A spent mark**: after [`reowned_between_the_halves`], W owns P. The equal `Some(R)` completes
/// its placement of W, W still R's, which spends the mark; then, during the knit of P above W, a
/// one-shot procedure on P re-owns W to Z, a winit window below W with an unrelated X between them,
/// and the knit's second call is made to fail. `Some(Z)` then does not place W: its edge above Z is
/// unmarked. Z's next equal request makes it, W directly above Z. Plant: a mark carried past its
/// own edge's making (red: W sinks below X at `Some(Z)`).
#[test]
fn retry_a_spent_mark_does_not_carry() {
    ts::run(|fx| {
        let z = shown(fx, WindowLevel::Normal);
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        let (_a, w, r) = owned_w_and_r(fx);
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        trace::start();
        reowned_between_the_halves(fx, &w, r.hwnd());
        let zh = z.hwnd();
        let _hook = hook(p, WM_WINDOWPOSCHANGED, moved_after(w.hwnd()), move |_| {});
        let wh = w.hwnd();
        let _hook = hook(p, WM_WINDOWPOSCHANGED, moved_after(wh), move |_| reown(wh, zh));
        let (ph, whid) = (id(p), id(wh));
        trace::fail_when(move |call| places(call, whid, ph));
        let outcome = seat(&w, Some(r.hwnd()));
        trace::heal();
        assert_eq!(outcome, Outcome::Failed(Failure::Place(ph, whid)), "gate");
        assert_eq!(ts::owner(wh), zh, "gate: W re-owned to Z");
        assert_eq!(table(fx).marked(wh, zh), Some(false), "(W, Z) unmarked: the mark was spent");
        put_below(x, wh);
        put_below(zh, x);
        let names = [("Z", zh), ("X", x), ("W", wh), ("P", p), ("R", r.hwnd())];
        assert!(ts::above(wh, x) && ts::above(x, zh), "gate: {}", order(&names));
        let (_, records) = seat_records(&w, Some(zh));
        assert!(!order_calls(&records).contains(&(whid, id(zh), NOZ)), "W not placed");
        assert!(ts::above(wh, x), "W still above X: {}", order(&names));
        z.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::knit_above(wh, zh), "Z's call knits W above Z: {}", order(&names));
    });
}

/// **A mark carried to the owner a procedure gave**: after [`reowned_between_the_halves`], W owns
/// P. During the first call of the equal `Some(R)`'s placement of W, a one-shot procedure on W
/// re-owns W to Z; the placement's second call succeeds and the knit of P above W is made to fail.
/// The mark carries to (W, Z), and `Some(Z)` places W directly above Z.
#[test]
fn retry_a_mark_carries_to_the_owner_a_procedure_gave() {
    ts::run(|fx| {
        let z = shown(fx, WindowLevel::Normal);
        let (_a, w, r) = owned_w_and_r(fx);
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        trace::start();
        reowned_between_the_halves(fx, &w, r.hwnd());
        // W above R again, so that the first call of the retry's placement moves it.
        lift(w.hwnd());
        let zh = z.hwnd();
        let _hook =
            hook(w.hwnd(), WM_WINDOWPOSCHANGED, moved_after(r.hwnd()), move |w| reown(w, zh));
        let (ph, wh) = (id(p), id(w.hwnd()));
        trace::fail_when(move |call| places(call, ph, wh));
        let outcome = seat(&w, Some(r.hwnd()));
        trace::heal();
        assert_eq!(outcome, Outcome::Failed(Failure::Place(ph, wh)), "gate");
        assert_eq!(table(fx).marked(w.hwnd(), zh), Some(true), "the mark carried to (W, Z)");
        lift(zh);
        let (outcome, records) = seat_records(&w, Some(zh));
        assert_eq!(outcome, Outcome::Applied);
        assert!(order_calls(&records).contains(&(wh, id(zh), NOZ)), "W placed above Z");
        assert!(ts::knit_above(w.hwnd(), zh));
    });
}

/// **A finished owner change's edge is unmarked**: W owns P, which owns X. `Some(R)` completes its
/// placement of W and its attach, then fails only at a descendant: a one-shot procedure on W
/// re-owns X from P to B during the taskbar step's style write. An unrelated U is then moved
/// between W and R: the equal `Some(R)` does not place W. Plant: a mark minted after the call's own
/// placement of W and attach completed (red: W sinks past U).
#[test]
fn retry_a_finished_owner_change_leaves_its_edge_unmarked() {
    ts::run(|fx| {
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let x = ts::raw_window(p, 0);
        let b = ts::raw_window(NONE, 0);
        for hwnd in [p, x, b] {
            ts::show(hwnd);
        }
        let _hook = hook(w.hwnd(), WM_STYLECHANGED, always, move |_| reown(x, b));
        trace::start();
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Failed(Failure::Owner(id(x))), "gate");
        assert_eq!(ts::owner(w.hwnd()), r.hwnd(), "gate: attached");
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(false), "(W, R) unmarked");
        let u = ts::raw_window(NONE, 0);
        ts::show(u);
        put_below(u, w.hwnd());
        let names = [("R", r.hwnd()), ("U", u), ("W", w.hwnd())];
        assert!(ts::above(u, r.hwnd()), "gate: U between W and R: {}", order(&names));
        let (_, records) = seat_records(&w, Some(r.hwnd()));
        assert!(!order_calls(&records).contains(&(id(w.hwnd()), id(r.hwnd()), NOZ)), "not placed");
        assert!(ts::above(w.hwnd(), u), "W still above U: {}", order(&names));
    });
}

/// **A `None` carries no mark**: W owned by A with (W, A) owed and marked; a failed
/// `W.set_owner_window(None)`, during whose style write a one-shot procedure gives W to Z: (W, Z)
/// is owed unmarked, and (W, A) gone. With an unrelated X between W and Z, `Some(Z)` does not place
/// W. Plant: a mark carried by a `None` (red: W sinks below X at `Some(Z)`).
#[test]
fn retry_a_none_carries_no_mark() {
    ts::run(|fx| {
        let a = shown(fx, WindowLevel::Normal);
        let z = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "gate");
        table(fx).owe((w.hwnd(), false), (a.hwnd(), false), true);
        let zh = z.hwnd();
        let _hook = hook(w.hwnd(), WM_STYLECHANGED, always, move |w| reown(w, zh));
        assert_eq!(seat(&w, None), Outcome::Failed(Failure::Owner(id(w.hwnd()))), "gate");
        assert_eq!(table(fx).marked(w.hwnd(), zh), Some(false), "(W, Z) unmarked");
        assert_eq!(table(fx).marked(w.hwnd(), a.hwnd()), None, "(W, A) gone");
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        put_below(x, w.hwnd());
        put_below(zh, x);
        let names = [("Z", zh), ("X", x), ("W", w.hwnd())];
        let (_, records) = seat_records(&w, Some(zh));
        assert!(!order_calls(&records).contains(&(id(w.hwnd()), id(zh), NOZ)), "not placed");
        assert!(ts::above(w.hwnd(), x), "W still above X: {}", order(&names));
    });
}

/// **A failed call owes the current edges, not the planned pairs**: W owns P owns X, all ordinary.
/// During `Some(R)`'s placement of W, a one-shot procedure on W re-owns X from P to W and puts X
/// directly below W; the knit of P above W is made to fail. (X, W) is owed, its current edge; the
/// next call on W, a `None`, leaves X above W. Plant: planned pairs owed instead of current edges
/// (red: X left below W).
#[test]
fn retry_a_failed_call_owes_the_current_edges() {
    ts::run(|fx| {
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let x = ts::raw_window(p, 0);
        ts::show(p);
        ts::show(x);
        let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, moved_after(r.hwnd()), move |w| {
            reown(x, w);
            put_below(x, w);
        });
        let (ph, wh) = (id(p), id(w.hwnd()));
        trace::start();
        trace::fail_when(move |call| places(call, ph, wh));
        let outcome = seat(&w, Some(r.hwnd()));
        trace::heal();
        assert_eq!(outcome, Outcome::Failed(Failure::Place(ph, wh)), "gate");
        assert_eq!(owed_of(fx, x), [(id(x), wh)], "X's current edge owed");
        assert!(ts::above(w.hwnd(), x), "gate: X below W");
        assert_eq!(seat(&w, None), Outcome::Applied);
        assert!(ts::knit_above(x, w.hwnd()) || ts::above(x, w.hwnd()), "X above W");
    });
}

/// **The members' owners are read back**: W owns A and B, A owns X. During `Some(R)`'s knit of A
/// above W, a one-shot procedure on A re-owns X from A to B and puts X directly below B. The call
/// is `Os` naming X's owner, and the next call knits X above B. Plant: members' owners not read
/// back (red: the knit call returns `Ok` with X below B).
#[test]
fn retry_a_member_re_owned_during_the_knit_is_caught_and_knit_next() {
    ts::run(|fx| {
        let k = anchor();
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        // Top to bottom B, X, A, W, R: B, a sibling of A, comes first in the family.
        let a = raw_shown(w.hwnd(), 0);
        let x = raw_shown(a, 0);
        let b = raw_shown(w.hwnd(), 0);
        let names = [("R", r.hwnd()), ("W", w.hwnd()), ("A", a), ("B", b), ("X", x), ("K", k)];
        let gate = ts::above(b, x) && ts::above(x, a) && ts::above(a, w.hwnd());
        let receipt = placement(&names);
        assert_anchored(k, &receipt);
        assert!(gate, "gate: B above X above A above W: {receipt}");
        let _hook = hook(a, WM_WINDOWPOSCHANGED, moved_after(w.hwnd()), move |_| {
            reown(x, b);
            put_below(x, b);
        });
        trace::start();
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Failed(Failure::Owner(id(x))));
        assert!(ts::above(b, x), "gate: X below B: {}", placement(&names));
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied);
        assert!(ts::knit_above(x, b), "X knit above B");
    });
}

/// **An edge whose owner cannot be watched is not kept**: during `Some(R)`'s placement of W, a
/// one-shot procedure on W creates a window Z and re-owns W to it; the placement's second call and
/// the subclass of Z are made to fail. No entry names Z (the failure is logged).
#[test]
fn retry_an_edge_whose_owner_cannot_be_watched_is_not_kept() {
    ts::run(|fx| {
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let made = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(0));
        let z_cell = made.clone();
        let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, moved_after(r.hwnd()), move |w| {
            let z = ts::raw_window(NONE, 0);
            z_cell.store(id(z), Ordering::SeqCst);
            reown(w, z);
        });
        let (wh, rh) = (id(w.hwnd()), id(r.hwnd()));
        let z_fault = made.clone();
        trace::start();
        trace::fail_when(move |call| match *call {
            Call::SetWindowSubclass(hwnd) => hwnd == z_fault.load(Ordering::SeqCst),
            _ => places(call, rh, wh),
        });
        let outcome = seat(&w, Some(r.hwnd()));
        trace::heal();
        assert_eq!(outcome, Outcome::Failed(Failure::Place(wh, rh)), "gate");
        let z = made.load(Ordering::SeqCst);
        assert_eq!(ts::owner(w.hwnd()), z as HWND, "gate: W re-owned to Z");
        let named = |&(x, owner): &(isize, isize)| x == z || owner == z;
        assert!(!table(fx).edges().iter().any(named), "no entry names Z");
        assert!(owed_of(fx, w.hwnd()).is_empty(), "W's edge not kept");
    });
}

/// **An ancestor's failed call owes the root edge unmarked**: R owns W, with an unrelated X between
/// them; a level call on R made to fail at its first band write owes (W, R) unmarked.
/// `W.set_owner_window(Some(R))` then does not place W, and R's next call knits it. Plant: an
/// unmarked owed (W, R) made by W's own placement (red: W sinks below X).
#[test]
fn retry_an_unmarked_root_edge_is_made_by_the_owner_s_call() {
    ts::run(|fx| {
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied, "gate");
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        put_below(x, w.hwnd());
        let rh = id(r.hwnd());
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == rh && after == HWND_TOPMOST as isize)
        });
        r.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(rh)), "gate");
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(false), "gate: unmarked");
        let names = [("R", r.hwnd()), ("X", x), ("W", w.hwnd())];
        let (_, records) = seat_records(&w, Some(r.hwnd()));
        assert!(!order_calls(&records).contains(&(id(w.hwnd()), rh, NOZ)), "W not placed");
        assert!(ts::above(w.hwnd(), x), "W still above X: {}", order(&names));
        r.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(w.hwnd(), r.hwnd()), "R's call knits W: {}", order(&names));
    });
}

// ---------------------------------------------------------------------------------------------
// Retries: the classifications of windows winit did not create
// ---------------------------------------------------------------------------------------------

/// Makes the band call that puts `x` in `topmost`'s band fail until [`trace::heal`].
fn fail_band(x: HWND, topmost: bool) {
    let (xh, after) = (id(x), if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST } as isize);
    trace::fail_when(move |call| {
        matches!(*call, Call::SetWindowPos { hwnd, after: a, .. } if hwnd == xh && a == after)
    });
}

/// **A retry takes the failed call's classification**: a topmost O owns W, which owns P, a window
/// the application made, both inheriting. `W.set_owner_window(None)` fails between W's and P's
/// demotion, leaving P topmost over the ordinary W; P's classification, inheriting, is stored under
/// W's claim. The retry, and in a second run an equal `set_window_level` instead, leave P ordinary.
/// Plant: the classification derived again on retry (red: P read as topmost on its own, and kept).
#[test]
fn retry_a_retry_takes_the_failed_call_s_classification() {
    ts::run(|fx| {
        for by_level in [false, true] {
            let o = ts::raw_window(NONE, WS_EX_TOPMOST);
            ts::show(o);
            let w = shown(fx, WindowLevel::Normal);
            trace::start();
            assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
            let p = ts::raw_window(w.hwnd(), 0);
            ts::show(p);
            assert!(ts::topmost(p), "gate: P inherits");
            fail_band(p, false);
            let failed = seat(&w, None);
            trace::heal();
            assert_eq!(failed, Outcome::Failed(Failure::Band(id(p))), "gate");
            assert!(ts::topmost(p) && !ts::topmost(w.hwnd()), "gate: P topmost over W");
            assert_eq!(table(fx).own_top(p), Some(false), "gate: P stored as inheriting");
            if by_level {
                w.set_window_level(WindowLevel::Normal);
                assert_eq!(outcome(), Outcome::Applied);
            } else {
                assert_eq!(seat(&w, None), Outcome::Applied);
            }
            assert!(!ts::topmost(p), "by level {by_level}: P ordinary");
            drop(w);
            ts::destroy(o);
            ts::pump();
        }
    });
}

/// **A call on a descendant takes an ancestor's classification, and a claim goes when the window
/// leaves the claimant's family**: a topmost O owns W, which owns Y, a winit window, which owns X,
/// a window the application made; W, Y and X inherit. `W.set_owner_window(None)` fails between Y's
/// and X's demotion: X's classification is stored under W's claim. Then `Y.set_owner_window(None)`,
/// which takes Y out of W's family, demotes X from the stored value and ends clean, which releases
/// W's claim: X's family no longer holds W. X then becomes topmost on its own, and an equal
/// `Normal` on Y leaves it so. Plants: the classification derived again (red: X kept topmost by Y's
/// call); a claim kept after the window left the claimant's family (red: X demoted by Y's equal
/// call).
#[test]
fn retry_a_classification_serves_a_descendant_s_call_and_its_claim_goes_with_the_family() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(o);
        let w = shown(fx, WindowLevel::Normal);
        let y = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
        assert_eq!(seat(&y, Some(w.hwnd())), Outcome::Applied, "gate");
        let x = ts::raw_window(y.hwnd(), 0);
        ts::show(x);
        assert_bands(&[("W", w.hwnd(), true), ("Y", y.hwnd(), true), ("X", x, true)]);
        fail_band(x, false);
        let failed = seat(&w, None);
        trace::heal();
        assert_eq!(failed, Outcome::Failed(Failure::Band(id(x))), "gate");
        assert_eq!(table(fx).claims(x), Some(vec![id(w.hwnd())]), "gate: W's claim");
        assert_eq!(seat(&y, None), Outcome::Applied);
        assert!(!ts::topmost(x), "X demoted from the stored value");
        assert_eq!(table(fx).own_top(x), None, "W's claim released: the entry gone");
        put_band(x, true);
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
    });
}

/// **A descendant's success does not end an ancestor's classification**: an ordinary W owns Y, an
/// ordinary winit window, which owns X, a window the application made, topmost on its own.
/// `W.set_owner_window(Some(R))`, R topmost, promotes W and Y and fails at W's placement: X stored
/// as topmost on its own, under W's claim. An equal `Normal` on Y succeeds and keeps the entry; an
/// equal `Normal` on W then demotes W and Y and leaves X topmost, and the entry is gone after it.
/// Plant: a classification dropped by a descendant's clean call while an ancestor's repair is
/// outstanding (red: X demoted).
#[test]
fn retry_a_descendant_s_success_keeps_an_ancestor_s_classification() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(r);
        let w = shown(fx, WindowLevel::Normal);
        let y = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&y, Some(w.hwnd())), Outcome::Applied, "gate");
        let x = ts::raw_window(y.hwnd(), WS_EX_TOPMOST);
        ts::show(x);
        let (wh, rh) = (id(w.hwnd()), id(r));
        trace::fail_when(move |call| places(call, wh, rh));
        let failed = seat(&w, Some(r));
        trace::heal();
        assert_eq!(failed, Outcome::Failed(Failure::Place(wh, rh)), "gate");
        assert_eq!(table(fx).own_top(x), Some(true), "gate: X stored as on top on its own");
        y.set_window_level(WindowLevel::Normal);
        assert!(matches!(outcome(), Outcome::Unchanged | Outcome::Applied), "Y's call succeeds");
        assert_eq!(table(fx).own_top(x), Some(true), "the entry kept for W's repair");
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("Y", y.hwnd(), false), ("X", x, true)]);
        assert_eq!(table(fx).own_top(x), None, "the entry gone");
    });
}

/// **A claim only for a repair that used the entry**: Y, a winit window, always on top, owns X, a
/// window the application made, inheriting. Y's demotion fails at X's band call: X stored as
/// inheriting, under Y's claim. W, ordinary, has an unrelated outstanding repair (a failed knit of
/// its own). `Y.set_owner_window(Some(W))` succeeds, demoting X from the stored value; X then
/// becomes topmost on its own, and an equal call on Y leaves it so. Plant: a claim for an ancestor
/// that never used the entry (red: X demoted).
#[test]
fn retry_a_claim_stands_only_for_a_repair_that_used_the_entry() {
    ts::run(|fx| {
        let y = shown(fx, WindowLevel::AlwaysOnTop);
        let x = ts::raw_window(y.hwnd(), 0);
        ts::show(x);
        trace::start();
        fail_band(x, false);
        y.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(id(x))), "gate");
        assert_eq!(table(fx).claims(x), Some(vec![id(y.hwnd())]), "gate: Y's claim");

        let w = shown(fx, WindowLevel::Normal);
        let q = ts::raw_window(w.hwnd(), 0);
        ts::show(q);
        owe(fx, q, w.hwnd());
        let (qh, wh) = (id(q), id(w.hwnd()));
        trace::fail_when(move |call| places(call, qh, wh));
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(qh, wh)), "gate");
        assert!(w.state().owner_repair, "gate: W's repair outstanding");

        assert_eq!(seat(&y, Some(w.hwnd())), Outcome::Applied);
        assert!(!ts::topmost(x), "X demoted from the stored value");
        put_band(x, true);
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
    });
}

/// **An orphaned claim**: W's failed owner change classifies X, a window the application made and W
/// owns; the application re-owns X to W2, and W is destroyed. W2's call takes the stored value and
/// ends clean, and the entry is gone after it. Plant: an orphaned claim never removed (red: the
/// entry outlives W2's clean call).
#[test]
fn retry_an_orphaned_claim_goes_at_the_next_clean_call() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(r);
        let w = shown(fx, WindowLevel::Normal);
        let x = ts::raw_window(w.hwnd(), 0);
        ts::show(x);
        trace::start();
        let (wh, rh) = (id(w.hwnd()), id(r));
        trace::fail_when(move |call| places(call, wh, rh));
        let failed = seat(&w, Some(r));
        trace::heal();
        assert_eq!(failed, Outcome::Failed(Failure::Place(wh, rh)), "gate");
        assert_eq!(table(fx).claims(x), Some(vec![wh]), "gate: W's claim on X");
        let w2 = shown(fx, WindowLevel::Normal);
        reown(x, w2.hwnd());
        drop(w);
        assert!(ts::pump_until(|| unsafe { IsWindow(wh as HWND) } == 0, Duration::from_secs(5)));
        assert_eq!(table(fx).orphaned(x), Some(true), "gate: the claim orphaned");
        assert!(matches!(seat(&w2, None), Outcome::Unchanged | Outcome::Applied));
        assert_eq!(table(fx).own_top(x), None, "the entry gone");
    });
}

/// **A clean declining call orphans its own claim** (the setter's form): an ordinary A owns W, a
/// winit window always on top, which owns Y, a winit window at `Normal`, which owns X, a window the
/// application made; Y and X inherit. `Normal` on W demotes all three and fails at its first knit:
/// W claims X's classification. X then owns an ordinary window H of another thread, and Y's
/// `AlwaysOnTop` is declined. `W.set_owner_window(None)` declines the promotions of Y and X,
/// removes W's owner, and ends clean: W's claim turns orphaned. Once H closes, an equal
/// `AlwaysOnTop` on Y promotes Y and X and releases it; `Normal` on Y demotes both; X then becomes
/// topmost on its own, and the next equal `Normal` on Y leaves it so. Plant: a clean declining call
/// keeping its own live claim (red: W's claim still live).
#[test]
fn retry_a_clean_declining_none_orphans_its_own_claim() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let a = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::AlwaysOnTop);
        let y = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "gate");
        assert_eq!(seat(&y, Some(w.hwnd())), Outcome::Applied, "gate");
        let x = ts::raw_window(y.hwnd(), 0);
        ts::show(x);
        assert_bands(&[("W", w.hwnd(), true), ("Y", y.hwnd(), true), ("X", x, true)]);
        let special = [HWND_TOP, HWND_TOPMOST, HWND_NOTOPMOST].map(|h| h as isize);
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { after, .. } if !special.contains(&after))
        });
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert!(matches!(outcome(), Outcome::Failed(Failure::Place(..))), "gate: a knit failed");
        assert_eq!(table(fx).claims(x), Some(vec![id(w.hwnd())]), "gate: W's claim on X");

        let h = ft.window(x, 0);
        y.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: Y's promotion declined");
        let declined = match seat(&w, None) {
            Outcome::Blocked(declined) => declined,
            other => panic!("gate: W's None runs over declined work: {other:?}"),
        };
        let promotions = [id(y.hwnd()), id(x)];
        assert!(promotions.iter().all(|h| declined.promotions.contains(h)), "{declined:?}");
        assert!(ts::owner(w.hwnd()).is_null(), "the owner removed");
        assert!(!w.state().owner_repair, "gate: the call ends clean");
        assert_eq!(table(fx).claims(x), Some(vec![]), "W's claim no longer live");
        assert_eq!(table(fx).orphaned(x), Some(true), "it is orphaned");

        ft.destroy(h);
        y.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(y.hwnd()) && ts::topmost(x), "Y and X promoted");
        assert_eq!(table(fx).own_top(x), None, "the orphaned claim released with the entry");
        y.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        put_band(x, true);
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
    });
}

/// **A declining call adds no claim** (the setter's form): an ordinary A owns W, which owns Y, a
/// winit window, which owns X, a window the application made, which owns a window H of another
/// thread. Y's `AlwaysOnTop` is declined; W is made topmost alone, and `W.set_owner_window(None)`
/// demotes it, declines the promotions of Y and X, and ends clean, with no claim, so X's entry
/// goes. Once H closes, an equal `AlwaysOnTop` on Y promotes Y and X, then `Normal` on Y demotes
/// both; X then becomes topmost on its own, and the next equal `Normal` on Y leaves it so. Plant: a
/// declined promotion adding a live claim (red: X demoted by the last `Normal` on Y).
#[test]
fn retry_a_declining_none_adds_no_claim() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let a = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let y = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "gate");
        assert_eq!(seat(&y, Some(w.hwnd())), Outcome::Applied, "gate");
        let x = ts::raw_window(y.hwnd(), 0);
        ts::show(x);
        let h = ft.window(x, 0);
        y.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: Y's promotion declined");
        put_band(w.hwnd(), true);
        let declined = match seat(&w, None) {
            Outcome::Blocked(declined) => declined,
            other => panic!("gate: W's None runs over declined work: {other:?}"),
        };
        let promotions = [id(y.hwnd()), id(x)];
        assert!(promotions.iter().all(|h| declined.promotions.contains(h)), "{declined:?}");
        assert!(!w.state().owner_repair, "the call ends clean");
        assert_eq!(table(fx).own_top(x), None, "no claim: its own classification goes");

        ft.destroy(h);
        y.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(y.hwnd()) && ts::topmost(x), "Y and X promoted");
        y.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(!ts::topmost(y.hwnd()) && !ts::topmost(x), "Y and X demoted");
        put_band(x, true);
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
    });
}

/// **A failed detach adds no claim, with or without a taskbar repair in the same call**: W owns X,
/// a window the application made, ordinary. In a first run `W.set_owner_window(Some(B))` fails at
/// the detach with nothing moved; in a second, `W.set_owner_window(Some(A))` first has its taskbar
/// write made to fail, and the failed detach's taskbar step repairs the bit. X then becomes topmost
/// on its own, and the next call on W leaves it so. Plants: a claim from a failed detach (red: X
/// demoted); a failed detach counted as writing because of a taskbar write (red: the same).
#[test]
fn retry_a_failed_detach_adds_no_claim() {
    ts::run(|fx| {
        for taskbar in [false, true] {
            let a = shown(fx, WindowLevel::Normal);
            let b = shown(fx, WindowLevel::Normal);
            let w = shown(fx, WindowLevel::Normal);
            let wh = id(w.hwnd());
            trace::start();
            if taskbar {
                trace::fail_when(
                    move |call| matches!(*call, Call::SetExStyle { hwnd, .. } if hwnd == wh),
                );
            }
            let first = seat(&w, Some(a.hwnd()));
            trace::heal();
            if taskbar {
                assert_eq!(first, Outcome::Failed(Failure::Style(wh)), "gate");
                assert!(app_window(w.hwnd()), "gate: the bit left on");
            } else {
                assert_eq!(first, Outcome::Applied, "gate");
            }
            let x = ts::raw_window(w.hwnd(), 0);
            ts::show(x);
            trace::fail_when(
                move |call| matches!(*call, Call::SetOwner { hwnd, owner: 0 } if hwnd == wh),
            );
            let (failed, records) = seat_records(&w, Some(b.hwnd()));
            trace::heal();
            assert_eq!(failed, Outcome::Failed(Failure::Detach(wh)), "taskbar {taskbar}: gate");
            assert_eq!(style_writes(&records), usize::from(taskbar), "taskbar {taskbar}");
            assert_eq!(table(fx).own_top(x), None, "taskbar {taskbar}: no claim, no entry");
            put_band(x, true);
            assert_eq!(seat(&w, Some(a.hwnd())), Outcome::Applied, "taskbar {taskbar}");
            assert!(ts::topmost(x), "taskbar {taskbar}: X's own topmost level survives");
            drop((a, b, w));
            ts::pump();
        }
    });
}

/// **A finished claimant's claim is released when the window's new family is repaired**: W's failed
/// call claims X, a window the application made that W owns. The application re-owns X to W2; W's
/// next clean call no longer covers X and orphans its claim. Then W2 is attached under W
/// (`W2.set_owner_window(Some(W))`), a call that uses X's entry and releases the claim: X's later
/// topmost request of its own survives. Plant: a finished claimant's claim kept live (red: X
/// demoted after the attachment).
#[test]
fn retry_a_finished_claimant_s_claim_is_released_by_the_attach() {
    ts::run(|fx| {
        let w = shown(fx, WindowLevel::AlwaysOnTop);
        let x = ts::raw_window(w.hwnd(), 0);
        ts::show(x);
        trace::start();
        fail_band(x, false);
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(id(x))), "gate");
        assert_eq!(table(fx).claims(x), Some(vec![id(w.hwnd())]), "gate: W's claim");
        let w2 = shown(fx, WindowLevel::Normal);
        reown(x, w2.hwnd());
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied, "gate: W's clean call");
        assert_eq!(table(fx).orphaned(x), Some(true), "W's claim orphaned");
        assert_eq!(seat(&w2, Some(w.hwnd())), Outcome::Applied);
        assert!(!ts::topmost(x), "X demoted from the stored value");
        assert_eq!(table(fx).own_top(x), None, "the claim released, the entry gone");
        put_band(x, true);
        w2.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
    });
}

// ---------------------------------------------------------------------------------------------
// The read-back: the call in progress
// ---------------------------------------------------------------------------------------------

/// **Any other change of the IME window's owner is compared** (the setter's form): W owns D, the
/// active window, which owns the thread's default IME window. During `W.set_owner_window(Some(R))`,
/// which activates nothing, a one-shot procedure on W gives the IME window to an unrelated window Z
/// inside the first call of W's placement, D staying active. The read-back compares it as any
/// member's: `Os` naming the IME window, the repair state set, and the current edges owed. Plant:
/// the IME window left out whenever its owner changed (red: `Ok`).
#[test]
fn readback_a_re_own_of_the_ime_window_is_compared() {
    ts::run(|fx| {
        let r = shown(fx, WindowLevel::Normal);
        let w = window(fx, NONE, WindowLevel::Normal);
        let d = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        trace::start();
        assert_eq!(seat(&d, Some(w.hwnd())), Outcome::Applied, "gate");
        d.set_visible(true);
        unsafe { SetActiveWindow(d.hwnd()) };
        let ime = unsafe { ImmGetDefaultIMEWnd(d.hwnd()) };
        assert_eq!(ts::owner(ime), d.hwnd(), "gate: D owns the IME window");
        let z = ts::raw_window(NONE, 0);
        lift(w.hwnd());
        let at = moved_after(r.hwnd());
        let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, at, move |_| reown(ime, z));
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Failed(Failure::Owner(id(ime))));
        assert_eq!(ts::owner(ime), z, "gate: the IME window given to Z");
        assert_eq!(unsafe { GetActiveWindow() }, d.hwnd(), "gate: D still active");
        assert!(w.state().owner_repair, "the repair state set");
        assert_eq!(owed_of(fx, ime), [(id(ime), id(z))], "its current edge owed");
        reown(ime, d.hwnd());
    });
}

/// **A destroyed member's survivors go with it** (the setter's form): W owns P, which owns the
/// thread's default IME window. `W.set_owner_window(Some(R))`, R topmost: inside W's promotion a
/// one-shot procedure destroys P, before P's turn. The IME window, which survives P and is given to
/// W, gets no write from the call; the call returns `Os` naming P, with the current edges owed, the
/// IME window's above W among them, and its classification kept. The next call on W bands it and
/// knits it above W. Plants: a destroyed member's survivors kept in the call (red: the IME window
/// written); a call that lost a member returning `Ok`.
#[test]
fn readback_the_members_below_a_destroyed_member_go_with_it() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(r);
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        unsafe {
            ShowWindow(p, SW_SHOW);
            SetActiveWindow(p);
        }
        let ime = unsafe { ImmGetDefaultIMEWnd(p) };
        assert_eq!(ts::owner(ime), p, "gate: P owns the default IME window");
        let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, z_move, move |_| ts::destroy(p));
        trace::start();
        let (outcome, records) = seat_records(&w, Some(r));
        assert_eq!(outcome, Outcome::Failed(Failure::Destroyed(id(p))));
        assert!(unsafe { IsWindow(p) } == 0 && unsafe { IsWindow(ime) } != 0, "gate");
        let named = |&(h, after, _): &(isize, isize, u32)| h == id(ime) || after == id(ime);
        assert!(!positions(&records).iter().any(named), "no write names the IME window");
        assert_eq!(table(fx).own_top(ime), Some(false), "its classification stays");
        assert_eq!(ts::owner(ime), w.hwnd(), "gate: given to W");
        assert_eq!(owed_of(fx, ime), [(id(ime), id(w.hwnd()))], "its current edge owed");
        let (outcome, records) = seat_records(&w, Some(r));
        assert_eq!(outcome, Outcome::Applied);
        assert!(ts::topmost(ime), "banded by the next call");
        assert!(order_calls(&records).contains(&(id(ime), id(w.hwnd()), NOZ)), "and knit");
    });
}

/// A child window of `parent`, of the test's thread.
fn child_window(parent: HWND) -> HWND {
    let class = util::encode_wide("STATIC");
    let child = unsafe {
        CreateWindowExW(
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
    assert!(!child.is_null(), "CreateWindowExW: {}", std::io::Error::last_os_error());
    child
}

/// **R is tracked to the call's end**: O, the owner given, is a child window of R. A one-shot
/// procedure on W reparents O and destroys R between the two calls of W's placement; in a second
/// run, a procedure detaches W and destroys R during the taskbar step's style write. Each call
/// returns `Os` naming R, no later write names R, and no entry names it. Plant: R untracked (red: a
/// write names the destroyed R).
#[test]
fn readback_the_owner_destroyed_during_the_call_is_named_by_no_later_write() {
    ts::run(|fx| {
        for in_style_write in [false, true] {
            let r = ts::raw_window(NONE, 0);
            ts::show(r);
            let o = child_window(r);
            let elsewhere = ts::raw_window(NONE, 0);
            let w = shown(fx, WindowLevel::Normal);
            let _hook = if in_style_write {
                hook(w.hwnd(), WM_STYLECHANGED, always, move |w| {
                    reown(w, NONE);
                    ts::destroy(r);
                })
            } else {
                hook(w.hwnd(), WM_WINDOWPOSCHANGED, moved_after(r), move |_| {
                    unsafe { SetParent(o, elsewhere) };
                    ts::destroy(r);
                })
            };
            trace::start();
            let (outcome, records) = seat_records(&w, Some(o));
            let case = if in_style_write { "the style write" } else { "W's placement" };
            assert_eq!(outcome, Outcome::Failed(Failure::Destroyed(id(r))), "{case}");
            assert!(unsafe { IsWindow(r) } == 0, "{case}: gate: R destroyed");
            let (wh, rh) = (id(w.hwnd()), id(r));
            let acted_in = |call: &Call| match *call {
                Call::SetWindowPos { hwnd, after, .. } => {
                    !in_style_write && hwnd == wh && after == rh
                },
                Call::SetExStyle { .. } => in_style_write,
                _ => false,
            };
            let at = records.iter().position(|record| acted_in(&record.call)).expect("gate");
            let names_r = |call: &Call| match *call {
                Call::SetWindowPos { hwnd, after, .. } => hwnd == rh || after == rh,
                Call::SetOwner { owner, .. } => owner == rh,
                _ => false,
            };
            let later = &records[at + 1..];
            assert!(!later.iter().any(|record| names_r(&record.call)), "{case}: {later:?}");
            let named = |&(x, owner): &(isize, isize)| x == rh || owner == rh;
            assert!(!table(fx).edges().iter().any(named), "{case}: no entry names R");
            drop(w);
            ts::destroy(elsewhere);
            ts::pump();
        }
    });
}

/// **A survivor's current edge is owed**: all ordinary, top to bottom R, X, P, W, W owning P owning
/// X. Inside the first call of `W.set_owner_window(Some(R))`'s placement of W, a one-shot procedure
/// on W re-owns X to W and destroys P. The call returns `Os` naming P, with (X, W) owed; the next
/// call on W, a `None`, leaves X above W. Plant: a survivor whose current edge is not owed (red: X
/// left below W).
#[test]
fn readback_a_survivor_s_current_edge_is_owed() {
    ts::run(|fx| {
        let k = anchor();
        let w = shown(fx, WindowLevel::Normal);
        let p = raw_shown(w.hwnd(), 0);
        let x = raw_shown(p, 0);
        let r = raw_shown(NONE, 0);
        let names = [("R", r), ("X", x), ("P", p), ("W", w.hwnd()), ("K", k)];
        let gate = ts::above(r, x) && ts::above(x, p) && ts::above(p, w.hwnd());
        let receipt = placement(&names);
        assert_anchored(k, &receipt);
        assert!(gate, "gate: {receipt}");
        let _hook = hook(w.hwnd(), WM_WINDOWPOSCHANGED, moved_after(r), move |w| {
            reown(x, w);
            ts::destroy(p);
        });
        trace::start();
        assert_eq!(seat(&w, Some(r)), Outcome::Failed(Failure::Destroyed(id(p))));
        assert_eq!(owed_of(fx, x), [(id(x), id(w.hwnd()))], "(X, W) owed");
        assert!(ts::above(w.hwnd(), x), "gate: X below W");
        assert_eq!(seat(&w, None), Outcome::Applied);
        assert!(ts::knit_above(x, w.hwnd()), "X knit above W");
    });
}

/// **A failed subclass installation fails the call before any write**: W owns P and Q, windows the
/// application made, Q's entry (an owed edge) older than the call; R, the owner given, is a window
/// the application made. R's subclass, the call's last, made to fail: `Os` naming R, no write, P's
/// new subclass taken off, Q's kept. Plant: a call's new subclasses left on (red: P watched).
#[test]
fn readback_a_failed_subclass_installation_fails_before_any_write() {
    ts::run(|fx| {
        let r = ts::raw_window(NONE, 0);
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = ts::raw_window(w.hwnd(), 0);
        owe(fx, q, w.hwnd());
        assert!(crate::bands::is_watched(q), "gate: Q watched");
        let rh = id(r);
        trace::start();
        trace::fail_when(move |call| *call == Call::SetWindowSubclass(rh));
        let (outcome, records) = seat_records(&w, Some(r));
        trace::heal();
        assert_eq!(outcome, Outcome::Failed(Failure::Subclass(rh)));
        assert!(writes(&records).is_empty(), "{:?}", writes(&records));
        assert!(!crate::bands::is_watched(p) && !crate::bands::is_watched(r), "taken off");
        assert!(crate::bands::is_watched(q), "Q's kept");
        assert!(ts::owner(w.hwnd()).is_null(), "nothing changed");
    });
}

/// What [`readback_owed_work_survives_runs_and_the_setter_works_after_the_last`] keeps across
/// runs: W, P and R.
type Kept = Rc<RefCell<Option<(Window, HWND, HWND)>>>;

/// **Owed work survives from one run to the next, and the setter works between the last run and
/// the drop**: W's owner change fails at P's knit in one `run_app_on_demand` run; a call in the
/// next run knits P above W; after the last run, before the event loop is dropped, setter calls
/// work.
#[test]
fn readback_owed_work_survives_runs_and_the_setter_works_after_the_last() {
    let shared: Kept = Rc::default();
    let (first, second, last) = (shared.clone(), shared.clone(), shared);
    ts::runs_around_drop(
        vec![
            Box::new(move |fx| {
                let r = ts::raw_window(NONE, 0);
                let w = shown(fx, WindowLevel::Normal);
                let p = ts::raw_window(w.hwnd(), 0);
                ts::show(r);
                ts::show(p);
                lift(w.hwnd());
                let (wh, ph) = (id(w.hwnd()), id(p));
                trace::start();
                trace::fail_when(move |call| places(call, ph, wh));
                let failed = seat(&w, Some(r));
                trace::heal();
                assert_eq!(failed, Outcome::Failed(Failure::Place(ph, wh)), "gate");
                assert_eq!(owed_of(fx, p), [(ph, wh)], "gate: owed");
                *first.borrow_mut() = Some((w, p, r));
            }),
            Box::new(move |fx| {
                let (w, p, r) = second.borrow_mut().take().unwrap();
                assert_eq!(owed_of(fx, p), [(id(p), id(w.hwnd()))], "the entry outlives the run");
                assert_eq!(seat(&w, Some(r)), Outcome::Applied);
                assert!(owed_of(fx, p).is_empty() && ts::knit_above(p, w.hwnd()), "P knit");
                *second.borrow_mut() = Some((w, p, r));
            }),
        ],
        move || {
            let (w, p, r) = last.borrow_mut().take().unwrap();
            assert_eq!(seat(&w, None), Outcome::Applied, "after the last run");
            assert_eq!(seat(&w, Some(r)), Outcome::Applied, "after the last run");
            *last.borrow_mut() = Some((w, p, r));
        },
        || {},
    );
}

/// **After the event loop is dropped the setter returns `NotSupported`**, with nothing changed: no
/// write, the owner as it was. The table and its subclasses ended with the event loop.
#[test]
fn readback_the_setter_refuses_after_the_event_loop_is_dropped() {
    let shared: Kept = Rc::default();
    let made = shared.clone();
    ts::runs_then(
        vec![Box::new(move |fx| {
            let a = ts::raw_window(NONE, 0);
            let b = ts::raw_window(NONE, 0);
            let w = shown(fx, WindowLevel::Normal);
            trace::start();
            assert_eq!(seat(&w, Some(a)), Outcome::Applied, "gate");
            *made.borrow_mut() = Some((w, a, b));
        })],
        move || {
            let (w, a, b) = shared.borrow_mut().take().unwrap();
            trace::take();
            for owner in [Some(b), None] {
                let result = w.set_owner_window(owner);
                assert_refused("after the drop", result, false, "event loop is dropped");
            }
            assert!(writes(&trace::take()).is_empty(), "no write");
            assert_eq!(ts::owner(w.hwnd()), a, "the owner kept");
        },
    );
}

// ---------------------------------------------------------------------------------------------
// The setter with a paused thread's windows (the timed profile)
// ---------------------------------------------------------------------------------------------

/// [`seat_records`] under the bound within which nothing waits on another thread.
#[track_caller]
fn seat_no_wait(w: &Window, owner: Option<HWND>) -> (Outcome, Vec<Record>) {
    let mut result = None;
    assert_no_wait("the owner change", || result = Some(seat_records(w, owner)));
    result.unwrap()
}

/// Whether `records` position `hwnd`, or name it as an insert-after.
fn positioned(records: &[Record], hwnd: HWND) -> bool {
    positions(records).iter().any(|&(h, after, _)| h == id(hwnd) || after == id(hwnd))
}

/// **An owner given that owns a paused thread's window**: the owner change, which places W above O
/// and puts O one place down, returns within 100 ms. Plant: no `NOZ` (red: the second call, a group move of O,
/// waits).
#[test]
fn xthread_reseat_under_an_owner_owning_a_paused_window_does_not_wait() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread owner", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let h = ft.window(o.hwnd(), 0);
        ft.show(h);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, Some(o.hwnd()));
        assert_eq!(outcome, Outcome::Applied);
        assert!(!positioned(&records, h), "the foreign window never positioned");
        assert!(ts::knit_above(w.hwnd(), o.hwnd()));
        drop(paused);
    });
}

/// **W owning a paused thread's window, in W's band**: a `Some` that would place W, and one that
/// would promote it, are refused at once, with nothing written. Plant: the foreign rule removed
/// (red: W placed or promoted, and the call waits or strands the window). (The foreign window is
/// W's own here, which a check of W alone sees: that plant is red on
/// `xthread_a_same_owner_pair_over_a_foreign_window`, where it is P's.)
#[test]
fn xthread_a_some_over_a_window_w_owns_is_refused_at_once() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread some refused", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let r = shown(fx, WindowLevel::Normal);
        let r_top = shown(fx, WindowLevel::AlwaysOnTop);
        let w = shown(fx, WindowLevel::Normal);
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        trace::start();
        let paused = ft.pause();
        for (case, owner) in [("placed", r.hwnd()), ("promoted", r_top.hwnd())] {
            let (outcome, records) = seat_no_wait(&w, Some(owner));
            assert!(matches!(outcome, Outcome::DeclinedWhole(_)), "{case}: {outcome:?}");
            assert!(writes(&records).is_empty(), "{case}: nothing written");
            assert!(ts::owner(w.hwnd()).is_null() && !ts::topmost(w.hwnd()), "{case}");
        }
        drop(paused);
    });
}

/// **`None` with W owning a paused thread's window**: the owner is removed, within 100 ms.
#[test]
fn xthread_none_with_w_owning_a_paused_window_does_not_wait() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread none", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, None);
        assert_eq!(outcome, Outcome::Applied);
        assert!(ts::owner(w.hwnd()).is_null(), "the owner removed");
        assert!(!positioned(&records, h));
        drop(paused);
    });
}

/// **W's current owner of a paused thread**: `set_owner_window(None)`, and
/// `set_owner_window(Some(O2))` (detach, band, place, attach), return within 100 ms, W shown and W
/// hidden. It pins the bound: the detach takes W from the paused thread's window before any call
/// positions W, so no `NOZ` is red on
/// `xthread_reseat_under_an_owner_owning_a_paused_window_does_not_wait`, not here.
#[test]
fn xthread_reseat_from_an_owner_of_a_paused_thread_does_not_wait() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread from a paused owner", Duration::from_secs(30));
        let ft = ForeignThread::new(fx.desktop);
        let o2 = shown(fx, WindowLevel::AlwaysOnTop);
        for w_shown in [true, false] {
            let f = ft.window(NONE, 0);
            ft.show(f);
            let w = quiet(fx, NONE, WindowLevel::Normal);
            if w_shown {
                w.set_visible(true);
            }
            for owner in [None, Some(o2.hwnd())] {
                reown(w.hwnd(), f);
                trace::start();
                let paused = ft.pause();
                let (outcome, _) = seat_no_wait(&w, owner);
                drop(paused);
                assert_eq!(outcome, Outcome::Applied, "shown {w_shown}, {owner:?}");
                assert_eq!(ts::owner(w.hwnd()), owner.unwrap_or(NONE));
            }
            assert!(ts::topmost(w.hwnd()) && ts::knit_above(w.hwnd(), o2.hwnd()), "W above O2");
            drop(w);
            ft.destroy(f);
            ts::pump();
        }
    });
}

/// **`SWP_ASYNCWINDOWPOS` is no way out** (characterisation, marked expected): the placement of a W
/// that owns a paused thread's window, made with `SWP_ASYNCWINDOWPOS` in place of [`NOZ`], waits on
/// that thread. That is why the flag is no way out: ownership attaches the threads' input queues,
/// so the request is not posted.
#[test]
fn xthread_characterisation_an_async_placement_waits_on_the_paused_thread() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread async", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let r = ts::raw_window(NONE, 0);
        ts::show(r);
        let w = ts::raw_window(NONE, 0);
        ts::show(w);
        let h = ft.window(w, 0);
        ft.show(h);
        let paused = ft.pause();
        let resume = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(paused);
        });
        let flags = SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let took = ts::timed(|| unsafe {
            SetWindowPos(w, r, 0, 0, 0, 0, flags);
        });
        resume.join().unwrap();
        let receipt = format!("an async placement with a paused owned window took {took:?}");
        let _ = writeln!(std::io::stderr(), "{receipt}");
        assert!(took >= ts::NO_WAIT, "expected: the call waits ({took:?})");
    });
}

/// **Unowning with an own level, over a worker owned by P**: W, always on top by its own level,
/// owned by an ordinary O, owns P, which owns a paused thread's window. `None`: no ordinary P under
/// a topmost W, within 100 ms.
#[test]
fn xthread_unowning_with_an_own_level_over_a_worker_owned_by_p() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread own level unowned", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::AlwaysOnTop);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        let h = ft.window(p, 0);
        ft.show(h);
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, None);
        assert_eq!(outcome, Outcome::Applied);
        assert!(!positioned(&records, h));
        assert!(ts::topmost(w.hwnd()) && ts::topmost(p), "no ordinary P under a topmost W");
        drop(paused);
    });
}

/// **`None` with W owning a foreign window and an own on-top level**: W, recorded always on top
/// but ordinary (its promotion declined over the foreign window), owned by an ordinary O, owns P.
/// `None` removes the owner, declines W's promotion, and returns `NotSupported`; P is not
/// promoted, and W stays ordinary. Plant: a blanket refusal of `None` (red: the owner kept).
#[test]
fn xthread_none_declines_w_s_promotion_over_its_foreign_window() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread None W in F", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: declined");
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, None);
        let declined = Declined { promotions: vec![id(w.hwnd())], placements: vec![] };
        assert_eq!(outcome, Outcome::Blocked(declined));
        assert!(ts::owner(w.hwnd()).is_null(), "the owner removed");
        assert_bands(&[("W", w.hwnd(), false), ("P", p, false)]);
        assert!(!positioned(&records, h));
        drop(paused);
    });
}

/// **A promotion of W over an independently topmost P that owns a foreign window, by `None`**: W
/// ordinary with its own on-top level (the state where unowning promotes), owned by an ordinary O;
/// P, which W owns, topmost on its own, owns a topmost foreign window; in a second run P is a winit
/// window with its own top level. W's promotion is declined by the knit's closure, P stays above W,
/// and the call returns `NotSupported`, the owner removed. Plant: the knit's closure removed (red:
/// W promoted above P).
#[test]
fn xthread_none_declines_a_promotion_over_a_topmost_member_s_foreign_window() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread knit closure", Duration::from_secs(30));
        let ft = ForeignThread::new(fx.desktop);
        for winit_p in [false, true] {
            let o = shown(fx, WindowLevel::Normal);
            let w = shown(fx, WindowLevel::Normal);
            trace::start();
            assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
            let p_window = winit_p.then(|| {
                let p = shown(fx, WindowLevel::AlwaysOnTop);
                assert_eq!(seat(&p, Some(w.hwnd())), Outcome::Applied, "gate");
                p
            });
            let p = match &p_window {
                Some(p) => p.hwnd(),
                None => {
                    let p = ts::raw_window(w.hwnd(), WS_EX_TOPMOST);
                    ts::show(p);
                    p
                },
            };
            let h = ft.window(p, WS_EX_TOPMOST);
            ft.show(h);
            w.set_window_level(WindowLevel::AlwaysOnTop);
            assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: declined");
            assert!(!ts::topmost(w.hwnd()), "gate: W ordinary with its own on-top level");
            let paused = ft.pause();
            let (outcome, records) = seat_no_wait(&w, None);
            drop(paused);
            assert!(matches!(outcome, Outcome::Blocked(_)), "winit P {winit_p}: {outcome:?}");
            assert!(ts::owner(w.hwnd()).is_null(), "the owner removed");
            assert!(!ts::topmost(w.hwnd()) && ts::above(p, w.hwnd()), "P stays above W");
            assert!(!positioned(&records, h));
            ft.destroy(h);
            drop((p_window, w, o));
            ts::destroy(p);
            ts::pump();
        }
    });
}

/// **A decline whose cause a later round removes**: an ordinary O owns W, W owns P, P owns X; X,
/// a winit window always on top, owns a topmost foreign window; W is recorded always on top but
/// ordinary, P inherits; a failed call left (P, W) owed with P below W. `None` on W: the first
/// round declines (X, P), so P's promotion and (P, W), and W's promotion follows. The final round
/// has W and P ordinary and X topmost, so (X, P) is not needed, and (P, W) is placed: W detaches,
/// and P ends above W. Plant: the knit's closure carried across rounds (red: P left below W).
#[test]
fn xthread_none_drops_a_decline_whose_cause_a_later_round_removes() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread later round", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        let x = shown(fx, WindowLevel::AlwaysOnTop);
        assert_eq!(seat(&x, Some(p)), Outcome::Applied, "gate");
        let h = ft.window(x.hwnd(), WS_EX_TOPMOST);
        ft.show(h);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: W's promotion declined");
        owe(fx, p, w.hwnd());
        put_below(p, w.hwnd());
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, None);
        drop(paused);
        assert!(matches!(outcome, Outcome::Blocked(_)), "{outcome:?}");
        assert!(ts::owner(w.hwnd()).is_null(), "W detached");
        assert_bands(&[("W", w.hwnd(), false), ("P", p, false), ("X", x.hwnd(), true)]);
        assert!(ts::knit_above(p, w.hwnd()), "(P, W) placed");
        assert!(!positioned(&records, h));
    });
}

/// **A refused `Some` changes nothing**, with owed edges present: the owed table is the same after
/// the call as before it. Plant: owed work filtered or stored by a refused call.
#[test]
fn xthread_a_refused_some_leaves_the_owed_table() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread refused", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = ts::raw_window(NONE, 0);
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        owe(fx, p, w.hwnd());
        owe(fx, p, q);
        let before = table(fx).edges();
        trace::start();
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, Some(r.hwnd()));
        drop(paused);
        assert!(matches!(outcome, Outcome::DeclinedWhole(_)), "{outcome:?}");
        assert!(writes(&records).is_empty());
        assert_eq!(table(fx).edges(), before, "the owed table unchanged");
    });
}

/// **A failed call's knits survive a window leaving the family** (the setter's form): W owns P, a
/// winit window, which owns x, all ordinary. `W.set_owner_window(Some(R))` fails at x's placement;
/// x then opens a foreign window; P leaves W's family by its own `None`, which declines the owed
/// (x, P). Once the window closes, the next call on P knits x above P. Plant: a failed call's
/// undone knits kept on the called window only (red: x never knit).
#[test]
fn xthread_a_failed_call_s_knits_survive_a_window_leaving_the_family_by_its_own_call() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread leaving", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let p = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&p, Some(w.hwnd())), Outcome::Applied, "gate");
        let x = ts::raw_window(p.hwnd(), 0);
        ts::show(x);
        lift(w.hwnd());
        let (xh, ph) = (id(x), id(p.hwnd()));
        trace::fail_when(move |call| places(call, xh, ph));
        let failed = seat(&w, Some(r.hwnd()));
        trace::heal();
        assert_eq!(failed, Outcome::Failed(Failure::Place(xh, ph)), "gate");
        let h = ft.window(x, 0);
        ft.show(h);
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&p, None);
        drop(paused);
        assert!(matches!(outcome, Outcome::Blocked(_)), "gate: (x, P) declined: {outcome:?}");
        assert!(ts::owner(p.hwnd()).is_null(), "gate: P left W's family");
        assert!(!positioned(&records, x), "x not positioned over its foreign window");
        ft.destroy(h);
        let (outcome, records) = seat_records(&p, None);
        assert_eq!(outcome, Outcome::Applied);
        assert!(order_calls(&records).contains(&(xh, ph, NOZ)), "x knit above P");
        assert!(owed_of(fx, x).is_empty() && ts::knit_above(x, p.hwnd()));
    });
}

/// **A stale decline is not stored**: W ordinary with its own on-top level, owned by an ordinary O,
/// owns P, a winit window at `Normal` made topmost by the application, which owns a topmost foreign
/// window. `None` on W: the first round declines (P, W), the knit's closure declines W's promotion,
/// and the final round demotes P with W ordinary. The call stores no owed entry; after `Normal` is
/// set on W, the next call sends no `SetWindowPos` for P. Plant: the decline set taken from the
/// first round (red: (P, W) stored as owed).
#[test]
fn xthread_none_stores_no_stale_decline() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread stale", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        let p = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
        assert_eq!(seat(&p, Some(w.hwnd())), Outcome::Applied, "gate");
        let h = ft.window(p.hwnd(), WS_EX_TOPMOST);
        ft.show(h);
        put_band(p.hwnd(), true);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: W's promotion declined");
        put_band(p.hwnd(), true);
        let paused = ft.pause();
        let (outcome, _) = seat_no_wait(&w, None);
        drop(paused);
        let declined = Declined { promotions: vec![id(w.hwnd())], placements: vec![] };
        assert_eq!(outcome, Outcome::Blocked(declined));
        assert!(!ts::topmost(p.hwnd()), "P demoted with W ordinary");
        assert!(table(fx).edges().is_empty(), "no owed entry stored");
        w.set_window_level(WindowLevel::Normal);
        trace::take();
        let (_, records) = seat_records(&w, None);
        assert!(!positioned(&records, p.hwnd()), "no SetWindowPos for P");
    });
}

/// **The dependants of an owed placement**: W owns P, P owns Q, one band. After a partial failure Q
/// stands between W and P, P below W, with (P, W) owed; a paused worker window owned by P blocks
/// P's placement, and `None` completes with (P, W) owed. After the worker closes, the next call
/// places P above W and then Q above P; a further call is a no-op.
#[test]
fn xthread_the_dependants_of_an_owed_placement_follow_it() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread dependants", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
        let p = ts::raw_window(w.hwnd(), 0);
        let q = ts::raw_window(p, 0);
        ts::show(p);
        ts::show(q);
        lift(w.hwnd());
        put_below(q, w.hwnd());
        put_below(p, q);
        owe(fx, p, w.hwnd());
        let names = [("W", w.hwnd()), ("Q", q), ("P", p)];
        assert!(ts::above(w.hwnd(), q) && ts::above(q, p), "gate: {}", order(&names));
        let h = ft.window(p, 0);
        ft.show(h);
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, None);
        drop(paused);
        let declined = Declined { promotions: vec![], placements: vec![id(p)] };
        assert_eq!(outcome, Outcome::Blocked(declined));
        assert!(!positioned(&records, p), "P not positioned");
        assert_eq!(owed_of(fx, p), [(id(p), id(w.hwnd()))], "(P, W) still owed");
        ft.destroy(h);
        let (outcome, _) = seat_records(&w, None);
        assert_eq!(outcome, Outcome::Applied);
        assert!(ts::knit_above(p, w.hwnd()) && ts::knit_above(q, p), "{}", order(&names));
        let (outcome, records) = seat_records(&w, None);
        assert_eq!(outcome, Outcome::Unchanged);
        assert!(writes(&records).is_empty());
    });
}

/// **The demotions over a foreign window are never declined**: by `None`, W^→P^→H^ (W and P
/// inheriting from a topmost O), and W^(own top)→Q^(own top)→P^(inheriting)→H^ with W inheriting
/// from a topmost O. No `NotSupported`; W ends ordinary, the bands and edges right; H's band
/// afterwards is recorded (a foreign window topmost only through its owner stays so: `NOZ` keeps
/// the demotion from reaching it).
#[test]
fn xthread_none_demotions_over_a_foreign_window_are_not_declined() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread demotions", Duration::from_secs(30));
        let ft = ForeignThread::new(fx.desktop);
        for with_q in [false, true] {
            let o = ts::raw_window(NONE, WS_EX_TOPMOST);
            ts::show(o);
            let w = shown(fx, WindowLevel::Normal);
            trace::start();
            assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
            let q = with_q.then(|| {
                let q = shown(fx, WindowLevel::AlwaysOnTop);
                assert_eq!(seat(&q, Some(w.hwnd())), Outcome::Applied, "gate");
                q
            });
            let p_owner = q.as_ref().map_or(w.hwnd(), |q| q.hwnd());
            let p = ts::raw_window(p_owner, 0);
            ts::show(p);
            let h = ft.window(p, 0);
            ft.show(h);
            assert!(ts::topmost(p) && ts::topmost(h), "gate: P and H topmost");
            let paused = ft.pause();
            let (outcome, records) = seat_no_wait(&w, None);
            drop(paused);
            assert_eq!(outcome, Outcome::Applied, "with Q {with_q}");
            assert!(!ts::topmost(w.hwnd()), "with Q {with_q}: W ordinary");
            if let Some(q) = &q {
                assert!(ts::topmost(q.hwnd()) && ts::topmost(p), "Q keeps its level, P inherits");
                assert!(ts::above(h, p), "H stays above P");
            } else {
                assert!(!ts::topmost(p), "P demoted with W");
                assert!(ts::above(p, w.hwnd()), "P above W");
            }
            assert!(!positioned(&records, h));
            let h_topmost = ts::topmost(h);
            let receipt = format!("with Q {with_q}: H topmost after the demotion: {h_topmost}");
            let _ = writeln!(std::io::stderr(), "{receipt}");
            ft.destroy(h);
            drop((q, w));
            ts::destroy(p);
            ts::destroy(o);
            ts::pump();
        }
    });
}

/// **A same-owner pair with a foreign window in P's band**: R owns W, which owns P, which owns a
/// paused thread's window in P's band, the bands right. With no owed edge the equal `Some(R)` is a
/// healthy no-op; with a placement of P owed from a failed call, it is refused before any change.
#[test]
fn xthread_a_same_owner_pair_over_a_foreign_window() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread same owner", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied, "gate");
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        let h = ft.window(p, 0);
        ft.show(h);
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, Some(r.hwnd()));
        assert_eq!(outcome, Outcome::Unchanged, "a healthy no-op");
        assert!(writes(&records).is_empty());
        owe(fx, p, w.hwnd());
        let (outcome, records) = seat_no_wait(&w, Some(r.hwnd()));
        drop(paused);
        assert!(matches!(outcome, Outcome::DeclinedWhole(_)), "refused: {outcome:?}");
        assert!(writes(&records).is_empty(), "before any change");
    });
}

/// **While a decline is pending, repeated `None` calls move no visible owned window**, even one the
/// application raised above unrelated windows, and the placement-only sequence: a `None` declines
/// an owed placement of P (which owns a foreign window), removes the owner and reads back green; a
/// repeated `None` while the window is open writes nothing and returns `NotSupported`; once it
/// closes, the next call makes the placement, and a further call is a no-op. Plants: a pending
/// state that knits again at every call; a blocked no-op returning `Ok`.
#[test]
fn xthread_the_placement_only_sequence() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread placement only", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "gate");
        let p = ts::raw_window(w.hwnd(), 0);
        let u = ts::raw_window(NONE, 0);
        ts::show(p);
        ts::show(u);
        let h = ft.window(p, 0);
        ft.show(h);
        owe(fx, p, w.hwnd());
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, None);
        let declined = Declined { promotions: vec![], placements: vec![id(p)] };
        assert_eq!(outcome, Outcome::Blocked(declined.clone()), "1: declined");
        assert!(ts::owner(w.hwnd()).is_null() && !w.state().owner_repair, "1: green");
        assert!(!positioned(&records, p));
        lift(p);
        for _ in 0..3 {
            let (outcome, records) = seat_no_wait(&w, None);
            assert_eq!(outcome, Outcome::Blocked(declined.clone()), "2: NotSupported");
            assert!(writes(&records).is_empty(), "2: nothing written");
            assert!(ts::above(p, u), "P stays where the application raised it");
        }
        drop(paused);
        ft.destroy(h);
        let (outcome, records) = seat_records(&w, None);
        assert_eq!(outcome, Outcome::Applied, "4: the placement made");
        assert!(order_calls(&records).contains(&(id(p), id(w.hwnd()), NOZ)));
        let (outcome, records) = seat_records(&w, None);
        assert_eq!(outcome, Outcome::Unchanged, "5: a no-op");
        assert!(writes(&records).is_empty());
    });
}

/// **A member that leaves the family takes its blocked work with it**: P, a winit window always on
/// top that owns a topmost foreign window, has a placement above W owed. P is re-owned, by its own
/// call, to an ordinary X while the foreign window stays open; in a second run P is destroyed.
/// W's later calls neither refuse nor decline anything for P's work, and after the foreign window
/// closes, no call on W positions P.
#[test]
fn xthread_a_member_that_leaves_takes_its_blocked_work() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread leaves", Duration::from_secs(30));
        let ft = ForeignThread::new(fx.desktop);
        for destroyed in [false, true] {
            let r = shown(fx, WindowLevel::Normal);
            let w = shown(fx, WindowLevel::Normal);
            let x = ts::raw_window(NONE, 0);
            ts::show(x);
            let p = shown(fx, WindowLevel::AlwaysOnTop);
            trace::start();
            assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied, "gate");
            assert_eq!(seat(&p, Some(w.hwnd())), Outcome::Applied, "gate");
            let h = ft.window(p.hwnd(), WS_EX_TOPMOST);
            ft.show(h);
            owe(fx, p.hwnd(), w.hwnd());
            let ph = p.hwnd();
            let p = if destroyed {
                drop(p);
                assert!(ts::pump_until(|| unsafe { IsWindow(ph) } == 0, Duration::from_secs(5)));
                None
            } else {
                assert_eq!(seat(&p, Some(x)), Outcome::Applied, "P re-owned by its own call");
                Some(p)
            };
            let paused = ft.pause();
            for owner in [Some(r.hwnd()), None, Some(r.hwnd())] {
                let (outcome, records) = seat_no_wait(&w, owner);
                let case = format!("destroyed {destroyed}, {owner:?}");
                assert!(matches!(outcome, Outcome::Applied | Outcome::Unchanged), "{case}");
                assert!(!positioned(&records, ph), "{case}: P never positioned");
            }
            drop(paused);
            if !destroyed {
                ft.destroy(h);
            }
            let (_, records) = seat_records(&w, None);
            assert!(!positioned(&records, ph), "destroyed {destroyed}: after the window closed");
            drop((p, w, r));
            ts::destroy(x);
            ts::pump();
        }
    });
}

/// **A window of the loop's thread owned by a foreign window W owns is not in W's family**, and
/// the foreign window is never positioned: W, inheriting from a topmost O, owns a paused thread's
/// window H, which owns Y, a window of the test's thread. `None` demotes W and names neither H nor
/// Y.
#[test]
fn xthread_the_family_stops_at_a_foreign_window_in_reseat() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread stops", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = ts::raw_window(NONE, WS_EX_TOPMOST);
        ts::show(o);
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        let y = ts::raw_window(h, 0);
        ts::show(y);
        let paused = ft.pause();
        let (outcome, records) = seat_no_wait(&w, None);
        drop(paused);
        assert_eq!(outcome, Outcome::Applied);
        assert!(!ts::topmost(w.hwnd()), "W demoted");
        assert!(!positioned(&records, h) && !positioned(&records, y), "neither H nor Y named");
        ts::destroy(y);
    });
}

/// **The no-op path is cheaper than the full call it skips**: the same fixture, W owning P and Q
/// under an ordinary R, timed over 50 pairs: the full call (`Some(R)` from unowned, then `None`)
/// against the no-op (`Some(R)` again). The receipt is printed. Plant: a no-op path that writes
/// (red: the no-op's writes, and its time).
#[test]
fn xthread_the_no_op_is_cheaper_than_the_full_call() {
    ts::run(|fx| {
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        for _ in 0..2 {
            let x = ts::raw_window(w.hwnd(), 0);
            ts::show(x);
        }
        let (mut full, mut noop) = (Duration::ZERO, Duration::ZERO);
        const PAIRS: u32 = 50;
        for _ in 0..PAIRS {
            assert!(w.set_owner_window(None).is_ok());
            full += ts::timed(|| assert!(w.set_owner_window(Some(r.hwnd())).is_ok()));
            noop += ts::timed(|| assert!(w.set_owner_window(Some(r.hwnd())).is_ok()));
        }
        trace::start();
        let (outcome, records) = seat_records(&w, Some(r.hwnd()));
        assert_eq!(outcome, Outcome::Unchanged, "gate: the no-op");
        assert!(writes(&records).is_empty(), "the no-op path reads only");
        let (full, noop) = (full / PAIRS, noop / PAIRS);
        let receipt = format!("no-op cost: full call {full:?}, no-op {noop:?}, over {PAIRS} pairs");
        let _ = writeln!(std::io::stderr(), "{receipt}");
        assert!(noop < full, "the no-op ({noop:?}) costs less than the full call ({full:?})");
    });
}

// ---------------------------------------------------------------------------------------------
// Adoption: twenty owner fixtures, each with W at the top, at the bottom and below O, with and
// without P, hidden and shown
// ---------------------------------------------------------------------------------------------

/// The owner's side of an adoption fixture.
struct Side {
    /// The window given as the owner; a child window stands for its top-level window.
    owner: HWND,
    /// Its top-level window, R.
    root: HWND,
    /// The fixture's other windows: outside W's family and R.
    outside: Vec<HWND>,
    /// The windows the fixture made, to destroy after the case.
    raw: Vec<HWND>,
    winit: Vec<Window>,
    /// The window the fixture made active, if any.
    active: Option<HWND>,
}

impl Side {
    fn raw(owner: HWND, outside: Vec<HWND>) -> Side {
        let mut raw = outside.clone();
        raw.push(owner);
        Side { owner, root: owner, outside, raw, winit: Vec::new(), active: None }
    }
}

/// A shown window of the test's thread that winit did not create, owned by `owner`.
fn raw_shown(owner: HWND, ex_style: u32) -> HWND {
    let hwnd = ts::raw_window(owner, ex_style);
    ts::show(hwnd);
    hwnd
}

/// Makes `hwnd` the thread's active window. Another window of the thread is active (the test's
/// anchor), so the activation is quick.
fn activate(hwnd: HWND) {
    unsafe { SetActiveWindow(hwnd) };
    assert_eq!(unsafe { GetActiveWindow() }, hwnd, "gate: activated");
}

/// The adoption fixtures: O, the owner given, and the windows around it.
fn adopt_side(fx: &Fixture<'_>, case: usize) -> (&'static str, Side) {
    let top = WS_EX_TOPMOST;
    match case {
        0 => ("an ordinary O", Side::raw(raw_shown(NONE, 0), vec![])),
        1 => ("O the only topmost window", Side::raw(raw_shown(NONE, top), vec![])),
        2 => {
            let o = raw_shown(NONE, top);
            let (t1, t2) = (raw_shown(NONE, top), raw_shown(NONE, top));
            ("O the lowest topmost window", Side::raw(o, vec![t1, t2]))
        },
        3 => {
            let t1 = raw_shown(NONE, top);
            let o = raw_shown(NONE, top);
            let t2 = raw_shown(NONE, top);
            ("O a middle topmost window", Side::raw(o, vec![t1, t2]))
        },
        4 => {
            let (t1, t2) = (raw_shown(NONE, top), raw_shown(NONE, top));
            ("O the highest topmost window", Side::raw(raw_shown(NONE, top), vec![t1, t2]))
        },
        5 => ("O hidden", Side::raw(ts::raw_window(NONE, 0), vec![])),
        6 => ("O hidden and topmost", Side::raw(ts::raw_window(NONE, top), vec![])),
        7 => {
            let o = raw_shown(NONE, 0);
            unsafe { ShowWindow(o, SW_SHOWMINNOACTIVE) };
            ("O minimized", Side::raw(o, vec![]))
        },
        8 => {
            let o = raw_shown(NONE, 0);
            ("O owning an ordinary D", Side::raw(o, vec![raw_shown(o, 0)]))
        },
        9 => {
            let o = raw_shown(NONE, 0);
            ("O owning an independently topmost D", Side::raw(o, vec![raw_shown(o, top)]))
        },
        10 => {
            let o = raw_shown(NONE, top);
            ("a topmost O owning D", Side::raw(o, vec![raw_shown(o, 0)]))
        },
        11..=13 => {
            let q = raw_shown(NONE, if case == 13 { top } else { 0 });
            let o = raw_shown(q, 0);
            let sibling = raw_shown(q, if case == 12 { top } else { 0 });
            let name = match case {
                11 => "O owned by Q, which owns another window",
                12 => "O owned by Q, which owns a topmost window",
                _ => "O owned by a topmost Q",
            };
            (name, Side::raw(o, vec![q, sibling]))
        },
        14 => {
            let xa = raw_shown(NONE, 0);
            activate(xa);
            let mut side = Side::raw(raw_shown(NONE, 0), vec![xa]);
            side.active = Some(xa);
            ("an unrelated window active", side)
        },
        15 => {
            let o = raw_shown(NONE, 0);
            activate(o);
            let mut side = Side::raw(o, vec![]);
            side.active = Some(o);
            ("O active", side)
        },
        16 => {
            let xa = raw_shown(NONE, 0);
            activate(xa);
            let mut side = Side::raw(raw_shown(NONE, top), vec![xa]);
            side.active = Some(xa);
            ("a topmost O, an unrelated window active", side)
        },
        17 => {
            let r = raw_shown(NONE, 0);
            let child = child_window(r);
            let mut side = Side::raw(r, vec![]);
            side.owner = child;
            ("a child window of R given", side)
        },
        18 => {
            let o = shown(fx, WindowLevel::AlwaysOnTop);
            let side = Side {
                owner: o.hwnd(),
                root: o.hwnd(),
                outside: vec![],
                raw: vec![],
                winit: vec![o],
                active: None,
            };
            ("a winit O always on top", side)
        },
        19 => ("O made after W", Side::raw(raw_shown(NONE, 0), vec![])),
        _ => unreachable!(),
    }
}

/// The owned edges among `windows` that hold: an owned window above its owner, or in a higher band.
fn holding_edges(windows: &[HWND]) -> Vec<(HWND, HWND)> {
    let mut edges = Vec::new();
    for &x in windows {
        let owner = ts::owner(x);
        if windows.contains(&owner) && (ts::topmost(x) != ts::topmost(owner) || ts::above(x, owner))
        {
            edges.push((x, owner));
        }
    }
    edges
}

/// One adoption fixture, each of its twelve cases: W, a winit window at `Normal`, at the top, at
/// the bottom, or directly below R; with and without P, a window W owns; hidden and shown. Each
/// case: `W.set_owner_window(Some(O))` returns `Ok`, W's owner is R, W and P are in R's band, R's
/// band is as it was, W is directly above R and P above W, every edge that held among the fixture's
/// windows still holds, the windows outside W, P and R keep their bands and their order among
/// themselves, the active window is unchanged, and no call names a window outside W, P and R.
/// Plants: no `NOZ`; no subtree step; `HWND_TOP` instead of W's placement; band after place (red
/// on the fixtures with a topmost R, where W and P change band, but the one where R is the highest
/// topmost window: there the band call made after W's placement puts W at the top of the topmost
/// band, which is directly above R, and the fixture stays green; with an ordinary R no window
/// changes band, and the order of the band and placement calls cannot matter).
fn adopt(case: usize) {
    ts::run(move |fx| {
        // An anchor kept active, so that no activation starts from no active window.
        let anchor = raw_shown(NONE, 0);
        activate(anchor);
        for position in ["top", "bottom", "below O"] {
            for with_p in [false, true] {
                for visible in [false, true] {
                    let made_after = case == 19;
                    let early = (!made_after).then(|| adopt_side(fx, case));
                    let w = quiet(fx, NONE, WindowLevel::Normal);
                    if visible {
                        w.set_visible(true);
                    }
                    let p = with_p.then(|| ts::raw_window(w.hwnd(), 0));
                    if let (Some(p), true) = (p, visible) {
                        ts::show(p);
                    }
                    let (name, side) = early.unwrap_or_else(|| adopt_side(fx, case));
                    let label = format!("{name}, W {position}, P {with_p}, shown {visible}");
                    match position {
                        "top" => {
                            lift(w.hwnd());
                            p.into_iter().for_each(lift);
                        },
                        "bottom" => {
                            let bottom = windows_sys::Win32::UI::WindowsAndMessaging::HWND_BOTTOM;
                            for hwnd in p.into_iter().chain([w.hwnd()]) {
                                unsafe { SetWindowPos(hwnd, bottom, 0, 0, 0, 0, NOZ) };
                            }
                        },
                        _ => {
                            let mut above = side.root;
                            for hwnd in p.into_iter().chain([w.hwnd()]) {
                                put_below(hwnd, above);
                                above = hwnd;
                            }
                        },
                    }
                    let mut all = vec![w.hwnd(), side.root];
                    all.extend(p);
                    all.extend(&side.outside);
                    let edges = holding_edges(&all);
                    let bands_of = |windows: &[HWND]| -> Vec<bool> {
                        windows.iter().map(|&h| ts::topmost(h)).collect()
                    };
                    let outside_bands = bands_of(&side.outside);
                    let outside_order = |order: Vec<HWND>| -> Vec<HWND> {
                        order.into_iter().filter(|h| side.outside.contains(h)).collect()
                    };
                    let order_before = outside_order(ts::z_order());
                    let r_top = ts::topmost(side.root);
                    let active = unsafe { GetActiveWindow() };

                    trace::start();
                    let (outcome, records) = seat_records(&w, Some(side.owner));
                    let mut names = vec![("W", w.hwnd()), ("R", side.root)];
                    names.extend(p.map(|p| ("P", p)));
                    let order = order(&names);
                    assert_eq!(outcome, Outcome::Applied, "{label}");
                    assert_eq!(ts::owner(w.hwnd()), side.root, "{label}: W's owner");
                    assert_eq!(ts::topmost(side.root), r_top, "{label}: R's band kept");
                    assert_eq!(ts::topmost(w.hwnd()), r_top, "{label}: W in R's band");
                    assert!(ts::knit_above(w.hwnd(), side.root), "{label}: W above R: {order}");
                    if let Some(p) = p {
                        assert_eq!(ts::topmost(p), r_top, "{label}: P in W's band");
                        assert!(ts::knit_above(p, w.hwnd()), "{label}: P above W: {order}");
                    }
                    for (x, owner) in edges.into_iter().filter(|&(x, _)| x != w.hwnd()) {
                        let held = ts::topmost(x) != ts::topmost(owner) || ts::above(x, owner);
                        assert!(held, "{label}: the edge {x:?} above {owner:?} broken: {order}");
                    }
                    let bands = bands_of(&side.outside);
                    assert_eq!(bands, outside_bands, "{label}: the outside windows' bands");
                    let after = outside_order(ts::z_order());
                    assert_eq!(after, order_before, "{label}: the outside windows' order");
                    assert_eq!(unsafe { GetActiveWindow() }, active, "{label}: nothing activated");
                    let family: Vec<isize> = [w.hwnd()].into_iter().chain(p).map(id).collect();
                    assert_reseat_trace(&records, w.hwnd(), side.root, &family);

                    activate(anchor);
                    drop(w);
                    for hwnd in p.into_iter().chain(side.raw.iter().copied()) {
                        ts::destroy(hwnd);
                    }
                    drop(side.winit);
                    ts::pump();
                }
            }
        }
    });
}

#[test]
fn adopt_00_an_ordinary_owner() {
    adopt(0);
}
#[test]
fn adopt_01_the_only_topmost_owner() {
    adopt(1);
}
#[test]
fn adopt_02_the_lowest_topmost_owner() {
    adopt(2);
}
#[test]
fn adopt_03_a_middle_topmost_owner() {
    adopt(3);
}
#[test]
fn adopt_04_the_highest_topmost_owner() {
    adopt(4);
}
#[test]
fn adopt_05_a_hidden_owner() {
    adopt(5);
}
#[test]
fn adopt_06_a_hidden_topmost_owner() {
    adopt(6);
}
#[test]
fn adopt_07_a_minimized_owner() {
    adopt(7);
}
#[test]
fn adopt_08_an_owner_owning_an_ordinary_window() {
    adopt(8);
}
#[test]
fn adopt_09_an_owner_owning_an_independently_topmost_window() {
    adopt(9);
}
#[test]
fn adopt_10_a_topmost_owner_owning_a_window() {
    adopt(10);
}
#[test]
fn adopt_11_an_owner_owned_by_q() {
    adopt(11);
}
#[test]
fn adopt_12_an_owner_owned_by_q_with_a_topmost_sibling() {
    adopt(12);
}
#[test]
fn adopt_13_an_owner_owned_by_a_topmost_q() {
    adopt(13);
}
#[test]
fn adopt_14_an_unrelated_window_active() {
    adopt(14);
}
#[test]
fn adopt_15_the_owner_active() {
    adopt(15);
}
#[test]
fn adopt_16_a_topmost_owner_with_an_unrelated_window_active() {
    adopt(16);
}
#[test]
fn adopt_17_a_child_window_given() {
    adopt(17);
}
#[test]
fn adopt_18_a_winit_owner_always_on_top() {
    adopt(18);
}
#[test]
fn adopt_19_an_owner_made_after_w() {
    adopt(19);
}

// ---------------------------------------------------------------------------------------------
// Characterisation, marked expected: Windows' own behaviour, which tells us if Windows changes
// ---------------------------------------------------------------------------------------------

/// Windows' operations on a member of a family, as the characterisation pins apply them.
#[derive(Clone, Copy, Debug)]
enum Op {
    /// `SW_SHOWNA` on the visible window.
    ShowNa,
    /// `SW_SHOWNOACTIVATE` on the visible window.
    ShowNoActivate,
    /// `SW_HIDE`, then `SW_SHOW`.
    ShowFromHidden,
    /// `HWND_TOP` with `SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE`.
    Raise,
    /// `SW_MINIMIZE`, then `SW_RESTORE`.
    MinimizeRestore,
}

fn apply(op: Op, hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNA, SW_SHOWNOACTIVATE};
    unsafe {
        match op {
            Op::ShowNa => {
                ShowWindow(hwnd, SW_SHOWNA);
            },
            Op::ShowNoActivate => {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            },
            Op::ShowFromHidden => {
                ShowWindow(hwnd, SW_HIDE);
                ts::pump();
                ShowWindow(hwnd, SW_SHOW);
            },
            Op::Raise => {
                SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            },
            Op::MinimizeRestore => {
                ShowWindow(hwnd, SW_MINIMIZE);
                ts::pump();
                ShowWindow(hwnd, SW_RESTORE);
            },
        }
    }
    ts::pump();
}

/// Makes `x` the active window anew, after `k`: an activation brings `x` to the top of its band,
/// as a window newly activated by the user is.
fn activate_anew(k: HWND, x: HWND) {
    activate(k);
    activate(x);
}

/// A family of raw windows, created hidden, parents first, each in its band, shown with
/// `SW_SHOWNOACTIVATE` parents first, then knit parents first (the creation leaves owned windows
/// below their owners): `(owner index, topmost)` per window, the root first.
fn knit_family(shape: &[(Option<usize>, bool)]) -> Vec<HWND> {
    let mut windows: Vec<HWND> = Vec::new();
    for &(owner, topmost) in shape {
        let owner = owner.map_or(NONE, |i| windows[i]);
        windows.push(ts::raw_window(owner, if topmost { WS_EX_TOPMOST } else { 0 }));
    }
    for &hwnd in &windows {
        ts::show(hwnd);
    }
    for (i, &(owner, _)) in shape.iter().enumerate() {
        if let Some(owner) = owner
            && ts::topmost(windows[i]) == ts::topmost(windows[owner])
        {
            let placed = crate::bands::place(windows[i], windows[owner], || true);
            assert_eq!(placed, Placed::Done, "gate: knit");
        }
    }
    windows
}

/// Whether `x` is below its owner `owner` in one band: a broken edge.
fn broken(x: HWND, owner: HWND) -> bool {
    ts::topmost(x) == ts::topmost(owner) && ts::above(owner, x)
}

/// **Windows breaks an edge, shape A** (characterisation, marked expected): Q owns O and a topmost
/// R; O owns a topmost W. With an unrelated window X active, `SW_SHOWNA`, `SW_SHOW` from hidden,
/// `HWND_TOP` and a minimize and restore of W put O below Q; `SW_SHOWNOACTIVATE` keeps the family;
/// and operations on Q, O and R keep it.
#[test]
fn characterisation_windows_breaks_an_edge_in_shape_a() {
    ts::Desktop::new().enter();
    let (k, x) = (raw_shown(NONE, 0), raw_shown(NONE, 0));
    activate(x);
    let shape = [(None, false), (Some(0), false), (Some(0), true), (Some(1), true)];
    let ops = [Op::ShowNa, Op::ShowFromHidden, Op::Raise, Op::MinimizeRestore, Op::ShowNoActivate];
    for member in 0..shape.len() {
        for op in ops {
            let family = knit_family(&shape);
            let (q, o) = (family[0], family[1]);
            assert!(!broken(o, q), "gate: knit");
            activate_anew(k, x);
            apply(op, family[member]);
            let breaks = member == 3 && !matches!(op, Op::ShowNoActivate);
            let names = [("Q", q), ("O", o), ("R", family[2]), ("W", family[3]), ("X", x)];
            let case = format!("member {member}, {op:?}: {}", order(&names));
            assert_eq!(broken(o, q), breaks, "expected: O below Q exactly when W triggers: {case}");
            activate(x);
            for hwnd in family.into_iter().rev() {
                ts::destroy(hwnd);
            }
        }
    }
}

/// **Windows breaks an edge, shape B** (characterisation, marked expected): O owns O2 and W; O2
/// owns a topmost D. With an unrelated window X active, `SW_SHOWNA`, `HWND_TOP`, `SW_SHOW` from
/// hidden and a minimize and restore of W put W below O; `SW_SHOWNOACTIVATE` keeps the family; and
/// no operation on O, O2 or D breaks it.
#[test]
fn characterisation_windows_breaks_an_edge_in_shape_b() {
    ts::Desktop::new().enter();
    let (k, x) = (raw_shown(NONE, 0), raw_shown(NONE, 0));
    activate(x);
    let shape = [(None, false), (Some(0), false), (Some(0), false), (Some(1), true)];
    let ops = [Op::ShowNa, Op::ShowFromHidden, Op::Raise, Op::MinimizeRestore, Op::ShowNoActivate];
    for member in 0..shape.len() {
        for op in ops {
            let family = knit_family(&shape);
            let (o, w) = (family[0], family[2]);
            assert!(!broken(w, o), "gate: knit");
            activate_anew(k, x);
            apply(op, family[member]);
            let breaks = member == 2 && !matches!(op, Op::ShowNoActivate);
            let names = [("O", o), ("O2", family[1]), ("W", w), ("D", family[3]), ("X", x)];
            let case = format!("member {member}, {op:?}: {}", order(&names));
            assert_eq!(broken(w, o), breaks, "expected: W below O exactly when W triggers: {case}");
            activate(x);
            for hwnd in family.into_iter().rev() {
                ts::destroy(hwnd);
            }
        }
    }
}

/// **The first show of each member of shape B** (characterisation, marked expected): the member
/// left hidden while the rest of the family is shown, the family knit, the hidden member included,
/// then the member shown for the first time, with an unrelated window X active. `SW_SHOWNOACTIVATE`
/// keeps every edge; `SW_SHOW` keeps them for O, O2 and D, and puts W below O.
#[test]
fn characterisation_the_first_show_of_each_member_of_shape_b() {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;
    ts::Desktop::new().enter();
    let (k, x) = (raw_shown(NONE, 0), raw_shown(NONE, 0));
    activate(x);
    let shape = [(None, false), (Some(0), false), (Some(0), false), (Some(1), true)];
    for member in 0..shape.len() {
        for command in [SW_SHOW, SW_SHOWNOACTIVATE] {
            let mut family: Vec<HWND> = Vec::new();
            for &(owner, topmost) in &shape {
                let owner = owner.map_or(NONE, |i| family[i]);
                family.push(ts::raw_window(owner, if topmost { WS_EX_TOPMOST } else { 0 }));
            }
            for (i, &hwnd) in family.iter().enumerate() {
                if i != member {
                    ts::show(hwnd);
                }
            }
            // Knit, the hidden member included: `place` works on a hidden window.
            for (i, &(owner, _)) in shape.iter().enumerate() {
                if let Some(owner) = owner
                    && ts::topmost(family[i]) == ts::topmost(family[owner])
                {
                    crate::bands::place(family[i], family[owner], || true);
                }
            }
            activate_anew(k, x);
            unsafe { ShowWindow(family[member], command) };
            ts::pump();
            let (o, o2, w, d) = (family[0], family[1], family[2], family[3]);
            let names = [("O", o), ("O2", o2), ("W", w), ("D", d), ("X", x)];
            let case = format!("member {member}, command {command}: {}", order(&names));
            let w_broken = broken(w, o);
            let breaks = member == 2 && command == SW_SHOW;
            assert_eq!(w_broken, breaks, "expected: {case}");
            assert!(!broken(o2, o), "expected: O2 above O: {case}");
            activate(x);
            for hwnd in family.into_iter().rev() {
                ts::destroy(hwnd);
            }
        }
    }
}

/// **A window created under a hidden owner can land below it** (characterisation, marked expected;
/// the reason for the creation path's placement under a hidden owner): O created hidden, W created
/// owned by O, hidden, then both shown with `SW_SHOWNOACTIVATE`, O first; then shape B the same
/// way, O owning O2 and W, O2 owning a topmost D. On a thread that has never had an active window,
/// every owned window ends above its owner while the process can set the foreground window
/// (`AllowSetForegroundWindow` for itself succeeds), and below it while the process cannot: the
/// process's right decides, not the thread's history, and the session's activity changes it. Once
/// any window of the thread has been activated, even one since destroyed, every owned window ends
/// below its owner, round after round. Each round records the right it ran under.
#[test]
fn characterisation_a_window_created_under_a_hidden_owner_lands_below_it() {
    ts::Desktop::new().enter();
    // What a sub-fixture about to be made expects: whether owned windows end below their owners,
    // and the right it reads.
    let expect = |activated: bool| {
        let right = ts::can_set_foreground();
        (activated || !right, format!("can set the foreground {right}"))
    };
    let rounds = |activated: bool, case: &str| {
        for round in 0..4 {
            let (expected_below, right) = expect(activated);
            let x = raw_shown(NONE, 0);
            let o = ts::raw_window(NONE, 0);
            let w = ts::raw_window(o, 0);
            ts::show(o);
            ts::show(w);
            ts::pump();
            let names = [("O", o), ("W", w), ("X", x)];
            let alone = format!("{case}, {right}, round {round}, O and W: {}", placement(&names));
            assert_eq!(ts::above(o, w), expected_below, "expected: {alone}");
            for hwnd in [w, o] {
                ts::destroy(hwnd);
            }
            let family = [(None, false), (Some(0), false), (Some(0), false), (Some(1), true)];
            let (expected_below, right) = expect(activated);
            let mut made: Vec<HWND> = Vec::new();
            for (owner, topmost) in family {
                let owner = owner.map_or(NONE, |i| made[i]);
                made.push(ts::raw_window(owner, if topmost { WS_EX_TOPMOST } else { 0 }));
            }
            made.iter().for_each(|&hwnd| ts::show(hwnd));
            ts::pump();
            let (o, o2, w) = (made[0], made[1], made[2]);
            let names = [("O", o), ("O2", o2), ("W", w), ("D", made[3]), ("X", x)];
            let shape_b = format!("{case}, {right}, round {round}, shape B: {}", placement(&names));
            assert_eq!(ts::above(o, o2), expected_below, "expected, O2: {shape_b}");
            assert_eq!(ts::above(o, w), expected_below, "expected, W: {shape_b}");
            for hwnd in made.into_iter().rev().chain([x]) {
                ts::destroy(hwnd);
            }
        }
    };
    rounds(false, "never activated");
    let k = ts::raw_window(NONE, 0);
    unsafe { ShowWindow(k, SW_SHOW) };
    ts::pump();
    ts::destroy(k);
    ts::pump();
    rounds(true, "after an activation");
}

/// **An owner minimized before** (characterisation, marked expected): an owner that is already
/// minimized when it becomes the owner does not hide the window at once; it hides it at its next
/// minimize.
#[test]
fn characterisation_an_owner_minimized_before_hides_the_window_at_its_next_minimize() {
    ts::run(|fx| {
        let anchor = raw_shown(NONE, 0);
        activate(anchor);
        let o = raw_shown(NONE, 0);
        unsafe { ShowWindow(o, SW_SHOWMINNOACTIVE) };
        let w = shown(fx, WindowLevel::Normal);
        trace::start();
        assert_eq!(seat(&w, Some(o)), Outcome::Applied, "gate");
        let visible = |hwnd| unsafe { IsWindowVisible(hwnd) } != 0;
        assert!(visible(w.hwnd()), "expected: not hidden at once");
        unsafe { ShowWindow(o, SW_RESTORE) };
        ts::pump();
        activate(anchor);
        assert!(visible(w.hwnd()), "gate: visible with O restored");
        unsafe { ShowWindow(o, SW_SHOWMINNOACTIVE) };
        ts::pump();
        assert!(!visible(w.hwnd()), "expected: hidden at O's next minimize");
        unsafe { ShowWindow(o, SW_RESTORE) };
        ts::pump();
        assert!(visible(w.hwnd()), "expected: shown again at O's restore");
    });
}

/// **Where Windows places a window under an owner of another thread** (characterisation, marked
/// expected; why the creation path adds no call under such an owner): with the test thread's anchor
/// K active and a shown window O of another thread standing directly above K, a new hidden window W
/// that is not topmost, unowned and owned by O, lands directly above K, the thread's highest window
/// with `WS_VISIBLE` that is not topmost, below O; and `SetWindowPos(W, HWND_TOP, NOZ)` from the
/// thread moves it no higher.
#[test]
fn characterisation_a_new_window_lands_by_its_thread_s_own_windows() {
    let desktop = ts::Desktop::new();
    desktop.enter();
    let ft = ForeignThread::new(desktop);
    let k = raw_shown(NONE, 0);
    activate(k);
    let o = ft.window(NONE, 0);
    ft.show(o);
    put_below(k, o);
    ts::pump();
    assert!(ts::directly_above(o, k), "gate: O directly above K: {}", order(&[("K", k), ("O", o)]));
    for (case, owner) in [("unowned", NONE), ("owned by O", o)] {
        let w = ts::raw_window(owner, 0);
        assert_eq!(ts::owner(w), owner, "gate: {case}");
        let names = [("K", k), ("O", o), ("W", w)];
        let landed = ts::directly_above(w, k) && ts::above(o, w);
        assert!(landed, "expected: {case}: W directly above K, below O: {}", order(&names));
        unsafe { SetWindowPos(w, HWND_TOP, 0, 0, 0, 0, NOZ) };
        ts::pump();
        let kept = ts::directly_above(w, k) && ts::above(o, w);
        assert!(kept, "expected: {case}: HWND_TOP moves W no higher: {}", order(&names));
        ts::destroy(w);
        ts::pump();
    }
    ts::destroy(k);
}

thread_local! {
    /// The messages [`recording_proc`] received, each window's handle and the message; the message
    /// [`CREATE_RETURNED`] marks where a window's `WM_CREATE` returned.
    static RAW_LOG: RefCell<Vec<(isize, u32)>> = const { RefCell::new(Vec::new()) };
}

/// Not a message: where a window's `WM_CREATE` returned, in [`RAW_LOG`].
const CREATE_RETURNED: u32 = u32::MAX;

/// `DefWindowProcW`, recording each message in [`RAW_LOG`].
unsafe extern "system" fn recording_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_CREATE};
    RAW_LOG.with_borrow_mut(|log| log.push((id(hwnd), msg)));
    let result = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    if msg == WM_CREATE {
        RAW_LOG.with_borrow_mut(|log| log.push((id(hwnd), CREATE_RETURNED)));
    }
    result
}

/// The messages of `hwnd` in `log`.
fn messages_of(log: &[(isize, u32)], hwnd: HWND) -> Vec<u32> {
    log.iter().filter(|&&(h, _)| h == id(hwnd)).map(|&(_, msg)| msg).collect()
}

/// The child windows of `parent`, top first.
fn child_windows(parent: HWND) -> Vec<HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GW_CHILD, GetWindow};
    let mut order = Vec::new();
    let mut hwnd = unsafe { GetWindow(parent, GW_CHILD) };
    while !hwnd.is_null() {
        order.push(hwnd);
        hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
    }
    order
}

/// **A child window's creation** (characterisation, marked expected; why a `CHILD` window keeps
/// today's creation order), on windows of a class whose procedure is `DefWindowProcW`: after
/// `WM_CREATE` returns and before `CreateWindowExW` returns, Windows sends a child window and a
/// pop-up window `WM_SIZE` and `WM_MOVE`, and an overlapped window neither; a new child window
/// stands at the bottom of its siblings; and `HWND_TOPMOST`, a child window's single level call,
/// sends it no message and leaves its `WS_EX_TOPMOST` clear.
#[test]
fn characterisation_a_child_window_s_creation() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        RegisterClassExW, SW_SHOWNOACTIVATE, WM_MOVE, WM_SIZE, WNDCLASSEXW, WS_CLIPSIBLINGS,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    ts::Desktop::new().enter();
    let class = util::encode_wide("WinitTestRecording");
    let mut wc: WNDCLASSEXW = unsafe { std::mem::zeroed() };
    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(recording_proc);
    wc.hInstance = util::get_instance_handle();
    wc.lpszClassName = class.as_ptr();
    assert_ne!(unsafe { RegisterClassExW(&wc) }, 0, "gate: RegisterClassExW");
    let make = |style: u32, [x, y, cx, cy]: [i32; 4], parent: HWND| {
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                style,
                x,
                y,
                cx,
                cy,
                parent,
                ptr::null_mut(),
                util::get_instance_handle(),
                ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "CreateWindowExW: {}", std::io::Error::last_os_error());
        hwnd
    };
    let rp = make(WS_OVERLAPPEDWINDOW, [100, 100, 700, 500], NONE);
    unsafe { ShowWindow(rp, SW_SHOWNOACTIVATE) };
    let sibling = WS_CHILD | WS_CLIPSIBLINGS | WS_VISIBLE;
    let a1 = make(sibling, [0, 0, 200, 150], rp);
    let a2 = make(sibling, [120, 90, 200, 150], rp);
    ts::pump();
    let cases = [
        ("an overlapped window", WS_OVERLAPPEDWINDOW, NONE, false),
        ("a pop-up window", WS_POPUP, NONE, true),
        ("a child window", WS_CHILD | WS_CLIPSIBLINGS, rp, true),
    ];
    for (case, style, parent, reported) in cases {
        RAW_LOG.with_borrow_mut(|log| log.clear());
        let h = make(style, [10, 20, 300, 200], parent);
        let mine = messages_of(&RAW_LOG.with_borrow_mut(std::mem::take), h);
        let returned = mine.iter().position(|&msg| msg == CREATE_RETURNED);
        let after = &mine[returned.expect("gate: WM_CREATE") + 1..];
        let sent = (after.contains(&WM_SIZE), after.contains(&WM_MOVE));
        assert_eq!(sent, (reported, reported), "expected: {case}: after WM_CREATE {after:x?}");
        if parent == rp {
            let siblings = child_windows(rp);
            assert_eq!(siblings, [a1, a2, h], "expected: a new child window at the bottom");
            unsafe { ShowWindow(h, SW_SHOWNOACTIVATE) };
            ts::pump();
            RAW_LOG.with_borrow_mut(|log| log.clear());
            unsafe { SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, crate::bands::SINGLE_CALL) };
            ts::pump();
            let sent = messages_of(&RAW_LOG.with_borrow_mut(std::mem::take), h);
            assert!(sent.is_empty(), "expected: HWND_TOPMOST sends a child nothing: {sent:x?}");
            assert!(!ts::topmost(h), "expected: the child's WS_EX_TOPMOST clear");
        }
        ts::destroy(h);
    }
    for hwnd in [a1, a2, rp] {
        ts::destroy(hwnd);
    }
}

thread_local! {
    /// The client sizes [`record_sizes`] saw in `WM_SIZE`.
    static SIZES: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
}

/// A subclass that records every `WM_SIZE`'s client size in [`SIZES`], and marks it in the trace.
unsafe extern "system" fn record_sizes(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_SIZE;
    if msg == WM_SIZE {
        let size = ((lparam & 0xffff) as u32, ((lparam >> 16) & 0xffff) as u32);
        SIZES.with_borrow_mut(|sizes| sizes.push(size));
        trace::mark("watch: WM_SIZE");
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// **A pop-up window's creation report** (characterisation, marked expected; why a
/// `WindowType::Popup` with a parent takes the top-level order): created through winit's
/// constructor, with `CW_USEDEFAULT` and no frame, it gets the `WM_SIZE` Windows sends after
/// `WM_CREATE` returns, with a client size of 0x0, and winit delivers no `SurfaceResized` for it.
#[test]
fn characterisation_a_popup_s_creation_report_is_not_delivered() {
    use winit_core::window::{WindowId, WindowType};
    let popup = Rc::new(std::cell::Cell::new(0isize));
    let (first, second) = (popup.clone(), popup);
    ts::runs(vec![
        Box::new(move |fx| {
            let p = shown(fx, WindowLevel::Normal);
            let handle = rwh_06::Win32WindowHandle::new(
                std::num::NonZeroIsize::new(p.hwnd() as isize).unwrap(),
            );
            let raw = Some(rwh_06::RawWindowHandle::Win32(handle));
            let attributes = ts::attributes(NONE).with_window_type(WindowType::Popup);
            let attributes = attributes.with_visible(true).with_active(false);
            SIZES.with_borrow_mut(|sizes| sizes.clear());
            trace::at_mark("WM_CREATE", |w| {
                let installed = unsafe { SetWindowSubclass(w, Some(record_sizes), 1, 0) };
                assert_ne!(installed, 0, "gate: the subclass installed");
            });
            trace::start();
            let w = fx.window(unsafe { attributes.with_parent_window(raw) });
            let records = trace::take();
            let at = |name: &'static str| records.iter().position(|r| r.call == Call::Mark(name));
            let (end, size) = (at("WM_CREATE end").unwrap(), at("watch: WM_SIZE"));
            let returned = at("CreateWindowExW returned").unwrap();
            let reported = size.is_some_and(|size| end < size && size < returned);
            assert!(reported, "expected: a WM_SIZE between: {records:?}");
            let first_size = SIZES.with_borrow(|sizes| sizes.first().copied());
            assert_eq!(first_size, Some((0, 0)), "expected: a client size of 0x0");
            first.set(id(w.hwnd()));
            std::mem::forget((w, p));
        }),
        Box::new(move |_| {
            let w = WindowId::from_raw(second.get() as usize);
            let resized: Vec<String> = ts::delivered()
                .into_iter()
                .filter(|(id, e)| *id == w && e.starts_with("SurfaceResized"))
                .map(|(_, e)| e)
                .collect();
            assert!(!resized.is_empty(), "gate: its later sizes delivered");
            let zero = "SurfaceResized(PhysicalSize { width: 0, height: 0 })";
            assert!(!resized.iter().any(|e| e == zero), "expected: no 0x0 delivered: {resized:?}");
        }),
    ]);
}

// ---------------------------------------------------------------------------------------------
// The fuzz: owner and level changes, and Windows' own operations, under its oracle
// ---------------------------------------------------------------------------------------------

/// The fuzz's generator: xorshift64*, seeded.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// The seed of a fuzz regime: `WINIT_FUZZ_SEED` if set, else the regime's own.
fn fuzz_seed(regime: u64) -> u64 {
    std::env::var("WINIT_FUZZ_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or(0x5eed_0000 + regime)
}

/// The fuzz's windows and what the design was asked of them.
struct Fuzzed {
    windows: Vec<Window>,
    /// Each window's own level.
    own_top: Vec<bool>,
}

impl Fuzzed {
    fn hwnd(&self, i: usize) -> HWND {
        self.windows[i].hwnd()
    }

    fn index(&self, hwnd: HWND) -> Option<usize> {
        self.windows.iter().position(|w| w.hwnd() == hwnd)
    }

    /// Each window's owner among the fuzz's windows, read with `GW_OWNER`.
    fn owners(&self) -> Vec<Option<usize>> {
        (0..self.windows.len()).map(|i| self.index(ts::owner(self.hwnd(i)))).collect()
    }

    /// The edges that do not hold: a window below its owner in one band, or ordinary under a
    /// topmost owner. Every call and operation is held to these.
    fn broken_edges(&self) -> Vec<String> {
        let owners = self.owners();
        let mut found = Vec::new();
        for (i, owner) in owners.into_iter().enumerate() {
            let Some(o) = owner else { continue };
            let (x, owner) = (self.hwnd(i), self.hwnd(o));
            let top = ts::topmost(x);
            if top == ts::topmost(owner) && ts::above(owner, x) {
                found.push(format!("{i} below its owner {o}"));
            }
            if !top && ts::topmost(owner) {
                found.push(format!("{i} ordinary under its topmost owner {o}"));
            }
        }
        found
    }

    /// `i` and the windows it owns, directly or through others: the family a design call on `i`
    /// works on.
    fn family_of(&self, i: usize) -> Vec<usize> {
        let owners = self.owners();
        let mut family = vec![i];
        let mut k = 0;
        while k < family.len() {
            let owner = family[k];
            family.extend((0..owners.len()).filter(|&c| owners[c] == Some(owner)));
            k += 1;
        }
        family
    }

    /// The windows of `scope` off their targets: a window's own level, or its owner's band. A
    /// design call holds its family to these; Windows' own operations can change a band (a lower
    /// moves a window's owned windows to the bottom with it, and a topmost one "loses its topmost
    /// status"), which only the next call on the family repairs.
    fn bands_off(&self, scope: &[usize]) -> Vec<String> {
        let owners = self.owners();
        let target = |mut k: usize| loop {
            if self.own_top[k] {
                return true;
            }
            match owners[k] {
                Some(o) if scope.contains(&o) => k = o,
                Some(o) => return ts::topmost(self.hwnd(o)),
                None => return false,
            }
        };
        let off = |i: &&usize| ts::topmost(self.hwnd(**i)) != target(**i);
        scope.iter().filter(off).map(|i| format!("{i} off its band")).collect()
    }

    /// Every window's band.
    fn bands(&self) -> Vec<bool> {
        (0..self.windows.len()).map(|i| ts::topmost(self.hwnd(i))).collect()
    }

    /// Whether the family of window `i` is of the class where Windows breaks edges, from
    /// single-window reads of owners and bands: an ordinary owned window x owns a topmost window,
    /// directly or through ordinary windows, and x's owner owns another window.
    fn windows_breaks_edges(&self, i: usize) -> bool {
        let owners = self.owners();
        let root = |mut k: usize| {
            while let Some(o) = owners[k] {
                k = o;
            }
            k
        };
        let family_root = root(i);
        let n = self.windows.len();
        let owns_topmost_through_ordinary = |x: usize| {
            let mut stack = vec![x];
            while let Some(k) = stack.pop() {
                for c in (0..n).filter(|&c| owners[c] == Some(k)) {
                    if ts::topmost(self.hwnd(c)) {
                        return true;
                    }
                    stack.push(c);
                }
            }
            false
        };
        (0..n).any(|x| {
            let Some(q) = owners[x] else { return false };
            root(x) == family_root
                && !ts::topmost(self.hwnd(x))
                && owns_topmost_through_ordinary(x)
                && (0..n).any(|y| y != x && owners[y] == Some(q))
        })
    }
}

/// Windows' own operations, which the fuzz makes on a window: every window is visible after each.
/// `HWND_BOTTOM` lowers an ordinary window only.
const WINDOWS_OPS: [&str; 9] = [
    "SW_SHOWNA",
    "SW_SHOWNOACTIVATE",
    "SW_HIDE, SW_SHOWNA",
    "SW_HIDE, SW_SHOW",
    "SW_HIDE, SW_SHOWNOACTIVATE",
    "HWND_TOP",
    "HWND_BOTTOM",
    "SetActiveWindow",
    "SW_MINIMIZE, SW_RESTORE",
];

fn windows_op(op: usize, hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BOTTOM, SW_HIDE, SW_SHOWNA, SW_SHOWNOACTIVATE,
    };
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        match op {
            0 => {
                ShowWindow(hwnd, SW_SHOWNA);
            },
            1 => {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            },
            2..=4 => {
                ShowWindow(hwnd, SW_HIDE);
                ts::pump();
                ShowWindow(hwnd, [SW_SHOWNA, SW_SHOW, SW_SHOWNOACTIVATE][op - 2]);
            },
            5 => {
                SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, flags);
            },
            6 => {
                SetWindowPos(hwnd, HWND_BOTTOM, 0, 0, 0, 0, flags);
            },
            7 => {
                SetActiveWindow(hwnd);
            },
            _ => {
                ShowWindow(hwnd, SW_MINIMIZE);
                ts::pump();
                ShowWindow(hwnd, SW_RESTORE);
            },
        }
    }
    ts::pump();
}

/// What a regime's run found.
#[derive(Debug, Default)]
struct FuzzReport {
    sequences: usize,
    operations: usize,
    design_calls: usize,
    /// The breaks Windows made at its own operations in a family of that class, each of which ended
    /// its sequence: the sequence, the operation and the violations.
    counted: Vec<String>,
}

/// One regime of the fuzz: `sequences` sequences of `length` operations on five winit windows, made
/// unowned and shown, every window at `Normal` (`topmost_from_birth` false: one band) or each
/// always on top from its creation with a chance of one in three. Each operation is a design call
/// (`set_owner_window` to another window or to none, or `set_window_level` to a level the regime
/// allows) or one of Windows' own ([`WINDOWS_OPS`]) on a random window. The oracle after each:
/// every owned window above its owner in one band, and topmost under a topmost owner; after a
/// design call also the bands of the call's family, every other window's band unchanged, and, after
/// an owner change, the window directly above its new owner when they share a band. A violation
/// after a design call fails the pin; one after Windows' own operation fails it unless the family
/// is of the class where Windows breaks edges, where the break is counted, logged, and ends the
/// sequence (the stop mode).
fn fuzz(topmost_from_birth: bool, seed: u64, sequences: usize, length: usize) -> FuzzReport {
    let report = Rc::new(RefCell::new(FuzzReport::default()));
    let result = report.clone();
    ts::run(move |fx| {
        let mut rng = Rng(seed);
        let anchor = raw_shown(NONE, 0);
        activate(anchor);
        let mut report = report.borrow_mut();
        for sequence in 0..sequences {
            let n = 5;
            let own_top: Vec<bool> =
                (0..n).map(|_| topmost_from_birth && rng.below(3) == 0).collect();
            let windows = own_top
                .iter()
                .map(|&top| {
                    let level = if top { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
                    shown(fx, level)
                })
                .collect();
            let mut fuzzed = Fuzzed { windows, own_top };
            let mut log = Vec::new();
            for step in 0..length {
                let i = rng.below(n);
                let kind = rng.below(10);
                let design = kind < 5;
                let at = format!("seed {seed:#x} sequence {sequence} step {step}");
                // A design call works on i's family; every other window keeps its band.
                let family = fuzzed.family_of(i);
                let bands_before = fuzzed.bands();
                let owners_before = fuzzed.owners();
                // A refused call changes nothing, and repairs nothing.
                let mut refused = false;
                // An owner change to an owner in the window's band places it directly above that
                // owner.
                let mut new_owner = None;
                let what = if design {
                    report.design_calls += 1;
                    match kind {
                        0..=2 => {
                            let j = (i + 1 + rng.below(n - 1)) % n;
                            let result = fuzzed.windows[i].set_owner_window(Some(fuzzed.hwnd(j)));
                            refused = matches!(result, Err(RequestError::NotSupported(_)));
                            assert!(result.is_ok() || refused, "{at}: {result:?}: {log:?}");
                            if !refused && owners_before[i] != Some(j) {
                                new_owner = Some(j);
                            }
                            let note = if refused { " refused" } else { "" };
                            format!("{i}.set_owner_window(Some({j})){note}")
                        },
                        3 => {
                            let result = fuzzed.windows[i].set_owner_window(None);
                            assert!(result.is_ok(), "{at}: {result:?}: {log:?}");
                            format!("{i}.set_owner_window(None)")
                        },
                        _ => {
                            let top = topmost_from_birth && rng.below(2) == 0;
                            let level =
                                if top { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
                            fuzzed.windows[i].set_window_level(level);
                            fuzzed.own_top[i] = top;
                            format!("{i}.set_window_level({level:?})")
                        },
                    }
                } else {
                    let mut op = rng.below(WINDOWS_OPS.len());
                    // A lower of a topmost window is a band change ("the window loses its topmost
                    // status"): the level path's, not a move of the family. It is raised instead.
                    if op == 6 && ts::topmost(fuzzed.hwnd(i)) {
                        op = 5;
                    }
                    windows_op(op, fuzzed.hwnd(i));
                    format!("{} on {i}", WINDOWS_OPS[op])
                };
                report.operations += 1;
                log.push(what.clone());
                let mut violations = fuzzed.broken_edges();
                if design && !refused {
                    violations.extend(fuzzed.bands_off(&family));
                }
                if let Some(j) = new_owner {
                    let (w, r) = (fuzzed.hwnd(i), fuzzed.hwnd(j));
                    if ts::topmost(w) == ts::topmost(r) && !ts::knit_above(w, r) {
                        violations.push(format!("{i} not directly above its new owner {j}"));
                    }
                }
                if design {
                    let bands = fuzzed.bands();
                    let outside = (0..n).filter(|k| !family.contains(k));
                    let moved = outside.filter(|&k| bands[k] != bands_before[k]);
                    violations.extend(moved.map(|k| format!("{k} re-banded outside the family")));
                }
                if violations.is_empty() {
                    continue;
                }
                let names: Vec<(String, HWND)> =
                    (0..n).map(|k| (k.to_string(), fuzzed.hwnd(k))).collect();
                let names: Vec<(&str, HWND)> =
                    names.iter().map(|(s, h)| (s.as_str(), *h)).collect();
                let owners = fuzzed.owners();
                let order = order(&names);
                let case = format!(
                    "{at} ({what}): {violations:?}; owners {owners:?}; {order}; the sequence: \
                     {log:?}"
                );
                assert!(!design, "a violation after a design call: {case}");
                let starts = |k: usize| violations.iter().any(|v| v.starts_with(&format!("{k} ")));
                let first = (0..n).find(|&k| starts(k));
                let in_class = first.is_some_and(|k| fuzzed.windows_breaks_edges(k));
                assert!(in_class, "a break outside the class: {case}");
                let _ = writeln!(std::io::stderr(), "fuzz counted break: {case}");
                report.counted.push(case);
                // The stop mode: no operation runs after a counted break.
                assert_eq!(log.len(), step + 1);
                break;
            }
            report.sequences += 1;
            activate(anchor);
            drop(fuzzed);
            ts::pump();
        }
    });
    Rc::try_unwrap(result).map(RefCell::into_inner).unwrap_or_default()
}

/// **The fuzz, one band**: 300 seeded sequences of owner and level changes and Windows' own
/// operations, every window ordinary. The class where Windows breaks edges cannot arise in one
/// band, so no break may be counted. The seed is printed. Plants: the `NOZ`, subtree, detach,
/// placement and level-path plants (red: a violation after a design call), but for those whose
/// fault needs a window to change band: band after place, and today's plain level call, whose
/// `Normal` here changes nothing; both are red on `fuzz_topmost_from_birth`.
#[test]
fn fuzz_one_band() {
    let seed = fuzz_seed(1);
    let _ = writeln!(std::io::stderr(), "fuzz one band: seed {seed:#x}");
    let report = fuzz(false, seed, 300, 24);
    let _ = writeln!(std::io::stderr(), "fuzz one band: {report:?}");
    assert_eq!(report.sequences, 300);
    assert!(report.counted.is_empty(), "no break counted in one band");
}

/// **The fuzz, topmost from birth**: 300 seeded sequences with windows always on top from their
/// creation, a third of them. Breaks Windows makes in that class are counted, logged and end their
/// sequence; any other violation fails the pin. The seed is printed. Plants: as for one band.
#[test]
fn fuzz_topmost_from_birth() {
    let seed = fuzz_seed(2);
    let _ = writeln!(std::io::stderr(), "fuzz topmost from birth: seed {seed:#x}");
    let report = fuzz(true, seed, 300, 24);
    let _ = writeln!(std::io::stderr(),
        "fuzz topmost from birth: {} sequences, {} operations, {} design calls, {} counted \
         breaks",
        report.sequences,
        report.operations,
        report.design_calls,
        report.counted.len()
    );
    assert_eq!(report.sequences, 300);
}

/// **The fuzz's fixed fixtures**, under the same oracle: the level case W^<O | X1 O (W, always on
/// top, owned by O, with an unrelated X1 directly above O; `Normal` on W); a same-owner band repair
/// with an unrelated window between; a minimized owner, restored after the owner change; and the
/// owned-under-hidden-owner creation, then the owner and the window shown without activation.
#[test]
fn fuzz_fixed_fixtures() {
    ts::run(|fx| {
        let anchor = raw_shown(NONE, 0);
        activate(anchor);
        // W^ < O | X1 O.
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::AlwaysOnTop);
        trace::start();
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied);
        let x1 = raw_shown(NONE, 0);
        let placed = crate::bands::place(x1, o.hwnd(), || true);
        assert_eq!(placed, Placed::Done, "gate: X1 directly above O");
        let mut fuzzed = Fuzzed { windows: vec![o, w], own_top: vec![false, true] };
        fuzzed.windows[1].set_window_level(WindowLevel::Normal);
        fuzzed.own_top[1] = false;
        let found = [fuzzed.broken_edges(), fuzzed.bands_off(&[0, 1])].concat();
        assert!(found.is_empty(), "W^<O | X1 O: {:?}", found);
        assert!(ts::above(fuzzed.hwnd(1), x1), "W above X1");
        drop(fuzzed);
        ts::destroy(x1);
        ts::pump();

        // A same-owner band repair with an unrelated window between.
        let r = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied);
        let x = raw_shown(NONE, 0);
        put_below(x, w.hwnd());
        put_band(w.hwnd(), true);
        assert_eq!(seat(&w, Some(r.hwnd())), Outcome::Applied, "the band repair");
        assert!(ts::above(w.hwnd(), x), "the band repair leaves W above X");
        let fuzzed = Fuzzed { windows: vec![r, w], own_top: vec![false, false] };
        let found = [fuzzed.broken_edges(), fuzzed.bands_off(&[0, 1])].concat();
        assert!(found.is_empty(), "band repair: {:?}", found);
        drop(fuzzed);
        ts::destroy(x);
        ts::pump();

        // A minimized owner.
        let o = shown(fx, WindowLevel::Normal);
        let w = shown(fx, WindowLevel::Normal);
        unsafe { ShowWindow(o.hwnd(), SW_SHOWMINNOACTIVE) };
        assert_eq!(seat(&w, Some(o.hwnd())), Outcome::Applied, "a minimized owner");
        let fuzzed = Fuzzed { windows: vec![o, w], own_top: vec![false, false] };
        let found = [fuzzed.broken_edges(), fuzzed.bands_off(&[0, 1])].concat();
        assert!(found.is_empty(), "minimized: {:?}", found);
        unsafe { ShowWindow(fuzzed.hwnd(0), SW_RESTORE) };
        ts::pump();
        let found = [fuzzed.broken_edges(), fuzzed.bands_off(&[0, 1])].concat();
        assert!(found.is_empty(), "restored: {:?}", found);
        drop(fuzzed);
        ts::pump();

        // The owned-under-hidden-owner creation: W created owned by a hidden O, once a window of
        // the thread has been active, then O and W shown without activation, O first.
        let o = quiet(fx, NONE, WindowLevel::Normal);
        let w = quiet(fx, o.hwnd(), WindowLevel::Normal);
        let fuzzed = Fuzzed { windows: vec![o, w], own_top: vec![false, false] };
        let found = [fuzzed.broken_edges(), fuzzed.bands_off(&[0, 1])].concat();
        assert!(found.is_empty(), "created under a hidden owner: {:?}", found);
        fuzzed.windows.iter().for_each(|w| w.set_visible(true));
        let found = [fuzzed.broken_edges(), fuzzed.bands_off(&[0, 1])].concat();
        assert!(found.is_empty(), "shown: {:?}", found);
    });
}
