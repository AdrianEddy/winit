//! The level path's pins, and the decline set on modelled families.
//!
//! The pins make windows on a desktop of their own ([`ts::run`], [`ts::Desktop`]), each in a
//! process of its own, and read the order of their windows there, which the code under test never
//! does. Each pin names the planted faults it must catch: the edit, applied alone, that turns it
//! red.

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::ptr;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, SetActiveWindow};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GW_OWNER, GWL_STYLE, GWLP_HWNDPARENT, GetWindowThreadProcessId, HWND_BOTTOM,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsWindow, IsWindowVisible, IsZoomed, SW_HIDE,
    SW_MAXIMIZE, SW_SHOW, SW_SHOWNA, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, WINDOWPOS,
    WM_STYLECHANGED, WM_WINDOWPOSCHANGED, WM_WINDOWPOSCHANGING, WS_CAPTION, WS_EX_TOPMOST,
};
use winit_core::monitor::{Fullscreen, MonitorHandle as CoreMonitorHandle, MonitorHandleProvider};
use winit_core::window::{Window as _, WindowId, WindowLevel};

use super::trace::{self, Call, Record};
use super::*;
use crate::monitor;
use crate::test_support::{self as ts, Fixture, ForeignThread};
use crate::window::Window;

pub(super) const NONE: HWND = ptr::null_mut();

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// A hidden winit window of the test's thread, owned by `owner` if it is not null, with `level`.
pub(super) fn window(fx: &Fixture<'_>, owner: HWND, level: WindowLevel) -> Window {
    fx.window(ts::attributes(owner).with_window_level(level))
}

pub(super) fn id(hwnd: HWND) -> isize {
    hwnd as isize
}

/// Whether `call` is a `SetWindowPos` placing `x` after (below) `after`.
pub(super) fn places(call: &Call, x: isize, after: isize) -> bool {
    matches!(*call, Call::SetWindowPos { hwnd, after: a, .. } if hwnd == x && a == after)
}

/// The `SetWindowPos` calls recorded: window, insert-after, flags.
pub(super) fn positions(records: &[Record]) -> Vec<(isize, isize, u32)> {
    records
        .iter()
        .filter_map(|record| match record.call {
            Call::SetWindowPos { hwnd, after, flags } if !record.failed => {
                Some((hwnd, after, flags))
            },
            _ => None,
        })
        .collect()
}

/// The `SetWindowPos` calls that can change the order (no `SWP_NOZORDER`): the level path's.
pub(super) fn order_calls(records: &[Record]) -> Vec<(isize, isize, u32)> {
    positions(records).into_iter().filter(|&(_, _, flags)| flags & SWP_NOZORDER == 0).collect()
}

fn shows(records: &[Record]) -> usize {
    records.iter().filter(|record| matches!(record.call, Call::ShowWindow { .. })).count()
}

pub(super) fn outcomes(records: &[Record]) -> Vec<Outcome> {
    records
        .iter()
        .filter_map(|record| match &record.call {
            Call::Outcome(outcome) => Some(outcome.clone()),
            _ => None,
        })
        .collect()
}

/// The outcome of the one level call recorded since the last [`trace::take`].
pub(super) fn outcome() -> Outcome {
    let outcomes = outcomes(&trace::take());
    assert_eq!(outcomes.len(), 1, "one level call: {outcomes:?}");
    outcomes.into_iter().next().unwrap()
}

/// Removes the window's owner, as `SetWindowLongPtrW(GWLP_HWNDPARENT)` does: "Sets a new owner
/// for a top-level window". The write moves nothing in the order.
pub(super) fn unown(hwnd: HWND) {
    unsafe { util::set_window_long(hwnd, GWLP_HWNDPARENT, 0) };
}

/// An unrelated window, shown and active: `XA` of the fixtures.
pub(super) fn active_window() -> HWND {
    let xa = ts::raw_window(NONE, 0);
    unsafe {
        ShowWindow(xa, SW_SHOW);
        SetActiveWindow(xa);
    }
    assert_eq!(unsafe { GetActiveWindow() }, xa, "gate: XA is active");
    xa
}

pub(super) fn assert_bands(windows: &[(&str, HWND, bool)]) {
    for &(name, hwnd, topmost) in windows {
        assert_eq!(ts::topmost(hwnd), topmost, "{name} topmost");
    }
}

/// An exclusive fullscreen in a mode the window's monitor lists. The unit tests never change a
/// display's mode (`change_display_settings`).
fn exclusive(hwnd: HWND) -> Fullscreen {
    let monitor = monitor::current_monitor(hwnd);
    let mode = monitor.video_mode_handles().next().expect("a video mode").mode;
    Fullscreen::Exclusive(CoreMonitorHandle(std::sync::Arc::new(monitor)), mode)
}

fn display_changes(records: &[Record]) -> Vec<bool> {
    records
        .iter()
        .filter_map(|record| match record.call {
            Call::ChangeDisplaySettings { reset } => Some(reset),
            _ => None,
        })
        .collect()
}

fn rect(hwnd: HWND) -> (i32, i32, i32, i32) {
    let r = util::WindowArea::Outer.get_rect(hwnd).unwrap();
    (r.left, r.top, r.right, r.bottom)
}

/// The thread's table of owed edges and repair classifications.
pub(super) fn table(fx: &Fixture<'_>) -> std::rc::Rc<BandTable> {
    fx.event_loop.0.bands.clone()
}

/// Owes the placement of `x` above `owner`, as a declined or failed call does.
pub(super) fn owe(fx: &Fixture<'_>, x: HWND, owner: HWND) {
    let runner = &fx.event_loop.0;
    let watch = |h: HWND| (h, !runner.is_registered(WindowId::from_raw(h as usize)));
    runner.bands.owe(watch(x), watch(owner), false);
}

/// The owed edges of `x`: its placement above the owner each one recorded.
pub(super) fn owed_of(fx: &Fixture<'_>, x: HWND) -> Vec<(isize, isize)> {
    table(fx).edges().into_iter().filter(|&(entry, _)| entry == id(x)).collect()
}

// ---------------------------------------------------------------------------------------------
// The decline set, on modelled families
// ---------------------------------------------------------------------------------------------

/// A family of `n` windows, each owned by the one before it (index 0 is W), all ordinary, with
/// nothing owned elsewhere.
fn chain(n: usize) -> Model {
    Model {
        owner: (0..n).map(|i| i.saturating_sub(1)).collect(),
        band: vec![false; n],
        own_top: vec![false; n],
        foreign: vec![Vec::new(); n],
        owner_top: None,
        owed: vec![false; n],
        owner_change: false,
    }
}

/// **Targets** are a window's own level or its owner's band, and with nothing foreign every
/// promotion is made and every pair it moves is knit. Plant: a target taken from the window's
/// live bit.
#[test]
fn targets_follow_own_levels_and_owners() {
    let mut m = chain(3);
    m.own_top[0] = true;
    let plan = super::plan(&m);
    assert_eq!(plan.target, [true, true, true]);
    assert_eq!(plan.effective, [true, true, true]);
    assert!(!plan.declines());
    assert_eq!(plan.places, [1, 2], "both owned windows knit above their owners, parents first");

    // Under a topmost owner W inherits; its own window with its own level stays topmost alone.
    let mut m = chain(2);
    m.owner_top = Some(true);
    m.band = vec![true, true];
    assert_eq!(super::plan(&m).target, [true, true]);
    m.owner_top = Some(false);
    m.own_top[1] = true;
    let plan = super::plan(&m);
    assert_eq!(plan.effective, [false, true], "W demoted, its own-level window kept");
    assert!(plan.places.is_empty(), "across bands nothing is placed");
}

/// **W's owed edge, the root pair**: an owed placement of W above the owner a call names (left by
/// a failed owner change) makes the pair needed when they share a band, as an owner change does,
/// and W's owned windows follow it; across the bands nothing is placed; a call that does not owe
/// it, as a level call never does, never places W; over a foreign window in W's band the
/// placement is declined. Plant: the owed root edge ignored (red: W not placed).
#[test]
fn an_owed_root_edge_places_w() {
    let mut m = chain(2);
    m.owner_top = Some(false);
    assert!(!super::plan(&m).place_w, "nothing owed: W is never placed");
    m.owed[0] = true;
    let plan = super::plan(&m);
    assert!(plan.place_w, "the owed root edge");
    assert_eq!(plan.places, [1], "W's owned window follows it");
    m.foreign[0] = vec![ForeignBand::Ordinary];
    let plan = super::plan(&m);
    assert!(!plan.place_w && plan.declined_places == [0], "declined over a foreign window");
    m.foreign[0].clear();
    m.own_top[0] = true;
    assert!(!super::plan(&m).place_w, "W topmost over an ordinary owner: across the bands");
}

/// **A promotion of a window that owns a foreign window is declined**, and so is its owners'
/// promotion over it (the upward closure). Plant: the upward closure removed (red: W promoted over
/// its declined P).
#[test]
fn a_declined_promotion_declines_the_promotions_above_it() {
    let mut m = chain(2);
    m.own_top[0] = true;
    m.foreign[1] = vec![ForeignBand::Ordinary];
    let plan = super::plan(&m);
    assert_eq!(plan.declined_promotions, [0, 1], "P's promotion, and W's above it");
    assert_eq!(plan.effective, [false, false]);
    assert!(plan.places.is_empty());
}

/// **A demotion is never declined**, and a placement needed only by the window's own demotion is
/// left out silently (it lands above its owner). Plant: declining it (red: the decline set).
#[test]
fn a_demotion_is_never_declined() {
    // W^ owns P^ (inheriting), which owns a topmost foreign window.
    let mut m = chain(2);
    m.band = vec![true, true];
    m.foreign[1] = vec![ForeignBand::Topmost];
    let plan = super::plan(&m);
    assert_eq!(plan.effective, [false, false]);
    assert!(!plan.declines());
    assert_eq!(plan.places, [1], "W is demoted too, so P is knit above it");

    // W ordinary, P topmost without its own level: P is demoted, its foreign window in its new
    // band: the placement needed only by its demotion is left out, not declined.
    let mut m = chain(2);
    m.band = vec![false, true];
    m.foreign[1] = vec![ForeignBand::Ordinary];
    let plan = super::plan(&m);
    assert_eq!(plan.effective, [false, false]);
    assert!(!plan.declines(), "{plan:?}");
    assert!(plan.places.is_empty(), "skipped silently");

    // The same with W demoted too: still left out, since P itself is demoted. Plant: the skip
    // keyed on "needed only by its own demotion" (red: declined, its owner's demotion counted).
    m.band = vec![true, true];
    let plan = super::plan(&m);
    assert_eq!(plan.effective, [false, false]);
    assert!(!plan.declines(), "{plan:?}");
    assert!(plan.places.is_empty(), "skipped silently");

    // Owed, the same placement is declined: it is needed for something else.
    m.owed[1] = true;
    assert_eq!(super::plan(&m).declined_places, [1]);
}

/// **A placement over a foreign window in the window's band is declined**, and closes over its
/// owner: the owner is not promoted away from it. Plant: that closure removed (red: W promoted, P
/// left below it).
#[test]
fn a_declined_placement_declines_its_owners_promotion() {
    // W ordinary, set on top; P^ with its own level owns a topmost foreign window.
    let mut m = chain(2);
    m.own_top = vec![true, true];
    m.band = vec![false, true];
    m.foreign[1] = vec![ForeignBand::Topmost];
    let plan = super::plan(&m);
    assert_eq!(plan.declined_promotions, [0], "W's promotion, closed under the knit");
    assert!(plan.declined_places.is_empty(), "the placement is no longer needed");
    assert_eq!(plan.effective, [false, true]);
}

/// **A declined placement declines its owner's placement too**, and an owed placement is needed
/// whatever else the call does. Plant: the knit closure not applied to placements.
#[test]
fn a_declined_placement_declines_its_owners_placement() {
    // W owns P owns x, one band; both pairs are owed, as a failed call leaves them; x owns an
    // ordinary foreign window.
    let mut m = chain(3);
    m.owed = vec![false, true, true];
    m.foreign[2] = vec![ForeignBand::Ordinary];
    let plan = super::plan(&m);
    assert_eq!(plan.declined_places, [1, 2], "x's placement, and P's under the knit");
    assert!(plan.places.is_empty());

    // Owed work alone makes a pair needed.
    let mut m = chain(2);
    m.owed[1] = true;
    let plan = super::plan(&m);
    assert_eq!(plan.places, [1]);
}

/// **The knit's closure does not decline the placement of an owner this call demotes**: a demoted
/// owner lands above its own owner, so its placement could only move it down. Plant: the
/// exception removed (red: P's placement declined).
#[test]
fn a_declined_placement_leaves_a_demoted_owner_s_placement() {
    // W^ and P^ demoted; x, ordinary already, owns an ordinary foreign window: (x, P) is declined,
    // needed because only its owner is demoted.
    let mut m = chain(3);
    m.band = vec![true, true, false];
    m.foreign[2] = vec![ForeignBand::Ordinary];
    let plan = super::plan(&m);
    assert_eq!(plan.effective, [false, false, false]);
    assert_eq!(plan.declined_places, [2]);
    assert_eq!(plan.places, [1], "P, demoted, still knit above W");
}

/// **A stale decline is dropped**: a placement declined in the first round whose cause a later
/// round removed is not in the final round's decline set, so nothing is stored for it. Plant: the
/// decline set taken from the first round.
#[test]
fn a_stale_decline_is_not_in_the_decline_set() {
    // W ordinary with its own on-top level; P topmost without one, owning a topmost foreign
    // window. Round one declines (P, W); W's promotion is declined by the knit closure; the final
    // round demotes P with W ordinary.
    let mut m = chain(2);
    m.own_top = vec![true, false];
    m.band = vec![false, true];
    m.foreign[1] = vec![ForeignBand::Topmost];
    let plan = super::plan(&m);
    assert_eq!(plan.declined_promotions, [0]);
    assert!(plan.declined_places.is_empty(), "{plan:?}");
    assert_eq!(plan.effective, [false, false]);
}

/// **A decline whose cause a later round removes is not carried**: only the declined promotions
/// carry from round to round. W has its own on-top level but is ordinary; P, owned by it,
/// inherits; X, owned by P, is topmost by its own level with a topmost foreign window; (P, W) is
/// owed. The first round declines (X, P), so (P, W) for the rest of the round, and P's promotion,
/// then W's. The final round has W and P ordinary and X topmost: (X, P) crosses the bands, and
/// (P, W) is placed. Plant: the knit closure's declines carried across rounds (red: (P, W)
/// declined in the final round).
#[test]
fn a_decline_whose_cause_a_later_round_removes_is_dropped() {
    let mut m = chain(3);
    m.band = vec![false, false, true];
    m.own_top = vec![true, false, true];
    m.foreign[2] = vec![ForeignBand::Topmost];
    m.owed[1] = true;
    let plan = super::plan(&m);
    assert_eq!(plan.declined_promotions, [0, 1]);
    assert_eq!(plan.effective, [false, false, true]);
    assert!(plan.declined_places.is_empty(), "{plan:?}");
    assert_eq!(plan.places, [1], "(P, W) placed");
}

/// **The decline set is the final round's last working-out**: W owns A owns B owns C, one band;
/// A's placement is owed, B's is needed because A is placed, and C's because B is; C owns an
/// ordinary foreign window. C's placement is declined, so B's, so A's; once A stays in place, B's
/// placement is no longer needed, and it is not in the set, nor is C's. Plant: the set taken from
/// every working-out of the round (red: B, and C, stored as owed).
#[test]
fn a_placement_declined_earlier_in_the_round_and_no_longer_needed_is_not_in_the_set() {
    let mut m = chain(4);
    m.owed[1] = true;
    m.foreign[3] = vec![ForeignBand::Ordinary];
    let plan = super::plan(&m);
    assert_eq!(plan.declined_places, [1], "{plan:?}");
    assert!(plan.places.is_empty());
}

/// **A foreign window whose band cannot be read counts as in every band**: W and P, both topmost,
/// P owing a window of another thread whose band cannot be read, with (P, W) owed. With W's own
/// level on top, both stay topmost and the owed placement is in the topmost band; with none, the
/// call demotes both and the placement is in the ordinary band. It is declined in each. Plants: an
/// unreadable band treated as ordinary (red: the placement in the topmost band made); treated as
/// topmost (red: the placement in the ordinary band made).
#[test]
fn an_unreadable_foreign_band_declines_conservatively() {
    for own_top in [true, false] {
        let mut m = chain(2);
        m.band = vec![true, true];
        m.own_top[0] = own_top;
        m.owed[1] = true;
        m.foreign[1] = vec![ForeignBand::Unknown];
        let plan = super::plan(&m);
        assert_eq!(plan.effective, [own_top, own_top], "gate: W's own level {own_top}");
        assert_eq!(plan.declined_places, [1], "W's own level {own_top}");
    }
}

/// **W above its new owner** (the owner change of a later caller): needed only when they share a
/// band, and declined over a foreign window W owns in that band.
#[test]
fn w_above_its_new_owner_is_declined_over_a_foreign_window() {
    let mut m = chain(1);
    m.owner_change = true;
    m.owner_top = Some(false);
    assert!(super::plan(&m).place_w);
    m.foreign[0] = vec![ForeignBand::Ordinary];
    let plan = super::plan(&m);
    assert!(!plan.place_w);
    assert_eq!(plan.declined_places, [0]);
    m.owner_top = Some(true);
    m.own_top[0] = false;
    m.band[0] = true;
    assert!(!super::plan(&m).declines(), "W topmost over a topmost owner: shares a band");
}

// ---------------------------------------------------------------------------------------------
// The two primitives, on raw windows
// ---------------------------------------------------------------------------------------------

/// **`band` moves one window**: a promotion with `SWP_NOOWNERZORDER` leaves the window's owner and
/// owned windows where they were, and its bit is read back. Plant: `NOZ` without
/// `SWP_NOOWNERZORDER` (red: P moved with W).
#[test]
fn band_moves_one_window() {
    ts::Desktop::new().enter();
    let o = ts::raw_window(NONE, 0);
    let w = ts::raw_window(o, 0);
    let p = ts::raw_window(w, 0);
    let x = ts::raw_window(NONE, 0);
    for hwnd in [o, w, p, x] {
        ts::show(hwnd);
    }
    // Order, top first: x, p, w, o.
    assert!(ts::directly_above(x, p) && ts::directly_above(p, w), "gate: creation order");
    assert!(ts::directly_above(w, o), "gate: creation order");
    assert!(band(w, true));
    assert!(ts::topmost(w));
    assert!(!ts::topmost(p) && !ts::topmost(o), "P and O keep their band");
    assert!(ts::directly_above(x, p) && ts::directly_above(p, o), "P and O not moved");
    assert!(band(w, false));
    assert!(!ts::topmost(w));
    assert!(ts::above(w, x), "a demoted window lands above all non-topmost windows");
}

/// **`place` puts the window directly above the other**, which moves one place down.
#[test]
fn place_puts_the_window_directly_above_the_other() {
    ts::Desktop::new().enter();
    let u = ts::raw_window(NONE, 0);
    let a = ts::raw_window(NONE, 0);
    let x = ts::raw_window(NONE, 0);
    let b = ts::raw_window(NONE, 0);
    for hwnd in [u, a, x, b] {
        ts::show(hwnd);
    }
    // Top first: b, x, a, u. x placed above u: b, a, x, u.
    assert_eq!(place(x, u, || true), Placed::Done);
    assert!(ts::directly_above(x, u));
    assert!(ts::directly_above(b, a) && ts::directly_above(a, x), "the others keep their order");
    // Upwards too: u above b.
    assert_eq!(place(u, b, || true), Placed::Done);
    assert!(ts::directly_above(u, b));
}

// ---------------------------------------------------------------------------------------------
// The level shapes, through `set_window_level`
// ---------------------------------------------------------------------------------------------

/// **An owner promoted and demoted keeps its owned window above**: an unowned W owning P, set
/// always on top, then normal: both change band, and P stays directly above W. Plant: today's plain
/// level call (red: P left ordinary below W). (Both windows change band here, and the band calls,
/// parents first, already leave P above W: the knit's removal is red on
/// `level_a_promoted_owner_brings_its_chain`.)
#[test]
fn level_an_owner_promoted_and_demoted_keeps_its_owned_window_above() {
    ts::run(|fx| {
        trace::start();
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        w.set_visible(true);
        ts::show(p);
        trace::take();

        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), true), ("P", p, true)]);
        let names = [("W", w.hwnd()), ("P", p)];
        assert!(ts::knit_above(p, w.hwnd()), "P above W: {}", ts::labelled_order(&names));

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("P", p, false)]);
        assert!(ts::knit_above(p, w.hwnd()), "P above W: {}", ts::labelled_order(&names));
    });
}

/// **A demoted owned window leaves its relatives' bands**: a topmost-by-level W owned by O, O
/// owning a topmost D, an unrelated topmost A; W set normal: W demoted above O, and nothing else
/// changes band. Plant: today's plain level call (`HWND_NOTOPMOST` as a group move: red when it
/// reaches D).
#[test]
fn level_a_demoted_owned_window_leaves_its_relatives_bands() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, 0);
        let d = ts::raw_window(o, WS_EX_TOPMOST);
        let a = ts::raw_window(NONE, WS_EX_TOPMOST);
        let w = window(fx, o, WindowLevel::AlwaysOnTop);
        for hwnd in [o, d, a] {
            ts::show(hwnd);
        }
        w.set_visible(true);
        assert_bands(&[("W", w.hwnd(), true), ("O", o, false), ("D", d, true), ("A", a, true)]);

        trace::start();
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("O", o, false), ("D", d, true), ("A", a, true)]);
        assert!(ts::above(w.hwnd(), o), "W above O");
    });
}

/// **A promoted owner brings its chain**: O owning W owning P, O set always on top: the three
/// promoted, knit P above W above O. And O owning W, topmost by its own level, owning P, topmost
/// with it, O set always on top: O alone changes band, and its band call puts it above W and P,
/// where only the knit puts W back directly above O, and P above W. Plant: the knit removed (red:
/// O left above W and P in the second family).
#[test]
fn level_a_promoted_owner_brings_its_chain() {
    ts::run(|fx| {
        let o = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, o.hwnd(), WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        o.set_visible(true);
        w.set_visible(true);
        ts::show(p);

        trace::start();
        o.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("O", o.hwnd(), true), ("W", w.hwnd(), true), ("P", p, true)]);
        assert!(ts::knit_above(p, w.hwnd()) && ts::knit_above(w.hwnd(), o.hwnd()));

        let o = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, o.hwnd(), WindowLevel::AlwaysOnTop);
        let p = ts::raw_window(w.hwnd(), 0);
        o.set_visible(true);
        w.set_visible(true);
        ts::show(p);
        assert_bands(&[("O", o.hwnd(), false), ("W", w.hwnd(), true), ("P", p, true)]);
        trace::take();
        o.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("O", o.hwnd(), true), ("W", w.hwnd(), true), ("P", p, true)]);
        let names = [("O", o.hwnd()), ("W", w.hwnd()), ("P", p)];
        let order = ts::labelled_order(&names);
        assert!(ts::knit_above(w.hwnd(), o.hwnd()), "W knit above O: {order}");
        assert!(ts::knit_above(p, w.hwnd()), "P knit above W: {order}");
    });
}

/// **An owned window's own level comes from winit**: a topmost O owning W, W owning P with its own
/// topmost level; W unowned, then a level request on W: W demoted to its own level, P kept topmost
/// by its own level, which comes from winit's registry. Plant: P's own level derived from its live
/// bit (red: P demoted, since W was topmost when read).
#[test]
fn level_an_owned_window_s_own_level_comes_from_winit() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, WS_EX_TOPMOST);
        let w = window(fx, o, WindowLevel::Normal);
        let p = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        assert_bands(&[("W", w.hwnd(), true), ("P", p.hwnd(), true)]);
        unown(w.hwnd());
        assert!(ts::owner(w.hwnd()).is_null(), "gate: unowned");

        trace::start();
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("O", o, true), ("W", w.hwnd(), false), ("P", p.hwnd(), true)]);
    });
}

/// **A demoted owner leaves an own-level window on top**: an unowned topmost-by-level W owning P
/// with its own topmost level, W set normal: W demoted, P kept topmost. Plant: P's own level
/// derived from its live bit.
#[test]
fn level_a_demoted_owner_leaves_an_own_level_window_on_top() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let p = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        w.set_visible(true);
        p.set_visible(true);

        trace::start();
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("P", p.hwnd(), true)]);
    });
}

/// The four family cases, each with and without an unrelated active window XA, which no call
/// activates or moves. Bands are asserted in every case. Plant: today's plain level call.
fn family_cases(with_xa: bool) {
    ts::run(move |fx| {
        // 1. O owning W owning P, O set always on top then normal.
        let o = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, o.hwnd(), WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        o.set_visible(true);
        w.set_visible(true);
        ts::show(p);
        let xa = with_xa.then(active_window);
        trace::start();
        o.set_window_level(WindowLevel::AlwaysOnTop);
        assert_bands(&[("O", o.hwnd(), true), ("W", w.hwnd(), true), ("P", p, true)]);
        assert!(ts::knit_above(p, w.hwnd()) && ts::knit_above(w.hwnd(), o.hwnd()));
        o.set_window_level(WindowLevel::Normal);
        assert_bands(&[("O", o.hwnd(), false), ("W", w.hwnd(), false), ("P", p, false)]);
        assert!(ts::knit_above(p, w.hwnd()) && ts::knit_above(w.hwnd(), o.hwnd()));
        if let Some(xa) = xa {
            assert_eq!(unsafe { GetActiveWindow() }, xa, "case 1: XA still active");
        }
        assert!(outcomes(&trace::take()).iter().all(|o| *o == Outcome::Applied));
        drop((o, w));

        // 2. A topmost-by-level O owning W, W set always on top then normal, with an unrelated
        //    topmost T: nothing changes band, and nothing is written.
        let o = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let w = window(fx, o.hwnd(), WindowLevel::Normal);
        let t = ts::raw_window(NONE, WS_EX_TOPMOST);
        o.set_visible(true);
        w.set_visible(true);
        ts::show(t);
        let xa = with_xa.then(active_window);
        trace::take();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert!(order_calls(&records).is_empty(), "case 2: {:?}", order_calls(&records));
        assert_bands(&[("O", o.hwnd(), true), ("W", w.hwnd(), true), ("T", t, true)]);
        assert!(ts::above(w.hwnd(), o.hwnd()));
        if let Some(xa) = xa {
            assert_eq!(unsafe { GetActiveWindow() }, xa, "case 2: XA still active");
        }
        drop((o, w));

        // 3. Q owning O and a topmost R, O owning a topmost D and W; W set always on top then
        //    normal: O stays above Q, R and D keep their band.
        let q = ts::raw_window(NONE, 0);
        let o = ts::raw_window(q, 0);
        let r = ts::raw_window(q, WS_EX_TOPMOST);
        let d = ts::raw_window(o, WS_EX_TOPMOST);
        let w = window(fx, o, WindowLevel::Normal);
        for hwnd in [q, o, r, d] {
            ts::show(hwnd);
        }
        w.set_visible(true);
        let xa = with_xa.then(active_window);
        trace::take();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_bands(&[("W", w.hwnd(), true), ("O", o, false), ("Q", q, false)]);
        assert_bands(&[("R", r, true), ("D", d, true)]);
        assert!(ts::above(o, q), "case 3: O above Q");
        w.set_window_level(WindowLevel::Normal);
        assert_bands(&[("W", w.hwnd(), false), ("O", o, false), ("Q", q, false)]);
        assert_bands(&[("R", r, true), ("D", d, true)]);
        assert!(ts::above(o, q) && ts::above(w.hwnd(), o), "case 3: W above O above Q");
        if let Some(xa) = xa {
            assert_eq!(unsafe { GetActiveWindow() }, xa, "case 3: XA still active");
        }
        assert!(outcomes(&trace::take()).iter().all(|o| *o == Outcome::Applied));
        drop(w);

        // 4. W owning P, W set always on top.
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        w.set_visible(true);
        ts::show(p);
        let xa = with_xa.then(active_window);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_bands(&[("W", w.hwnd(), true), ("P", p, true)]);
        assert!(ts::knit_above(p, w.hwnd()));
        if let Some(xa) = xa {
            assert_eq!(unsafe { GetActiveWindow() }, xa, "case 4: XA still active");
        }
    });
}

#[test]
fn level_family_cases() {
    family_cases(false);
}

#[test]
fn level_family_cases_with_an_unrelated_active_window() {
    family_cases(true);
}

/// **`W^<O | X1 O`, level normal**: a topmost-by-level W owned by O, with an unrelated X1
/// directly above O; W set normal lands above O and X1, which stay as they were. Plant: W placed
/// above O in the level path (red: W below X1).
#[test]
fn level_w_topmost_over_o_with_x1_between_set_normal() {
    ts::run(|fx| {
        let o = ts::raw_window(NONE, 0);
        let w = window(fx, o, WindowLevel::AlwaysOnTop);
        ts::show(o);
        // W's activating show lifts its owner with it; X1 comes after.
        w.set_visible(true);
        let x1 = ts::raw_window(NONE, 0);
        ts::show(x1);
        let names = [("W", w.hwnd()), ("O", o), ("X1", x1)];
        assert!(ts::knit_above(x1, o), "gate: X1 directly above O: {}", ts::labelled_order(&names));

        trace::start();
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("O", o, false), ("X1", x1, false)]);
        let order = ts::labelled_order(&names);
        assert!(ts::above(w.hwnd(), x1) && ts::knit_above(x1, o), "W above X1 above O: {order}");
    });
}

/// **The frame refresh leaves the band**: the refresh writes the whole extended style from the
/// window's own flags, and the write changes the topmost bit in neither direction: an
/// inherited-topmost W stays topmost, and a W whose promotion is declined stays ordinary. Plant:
/// the band read from the style the refresh writes.
#[test]
fn level_style_the_frame_refresh_leaves_the_band() {
    ts::run(|fx| {
        trace::start();
        let o = ts::raw_window(NONE, WS_EX_TOPMOST);
        let w = window(fx, o, WindowLevel::Normal);
        assert!(ts::topmost(w.hwnd()), "gate: inherited");
        trace::take();
        w.set_resizable(false);
        let refreshed = positions(&trace::take())
            .iter()
            .any(|&(h, _, f)| h == id(w.hwnd()) && f & SWP_FRAMECHANGED != 0);
        assert!(refreshed, "gate: the change reached the frame refresh");
        assert!(ts::topmost(w.hwnd()), "an inherited band survives the refresh");

        let ft = ForeignThread::new(fx.desktop);
        let v = window(fx, NONE, WindowLevel::Normal);
        let _h = ft.window(v.hwnd(), 0);
        trace::take();
        v.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: declined");
        assert!(v.state().window_flags.contains(WindowFlags::ALWAYS_ON_TOP));
        v.set_resizable(false);
        let refreshed = positions(&trace::take())
            .iter()
            .any(|&(h, _, f)| h == id(v.hwnd()) && f & SWP_FRAMECHANGED != 0);
        assert!(refreshed, "gate: the change reached the frame refresh");
        assert!(!ts::topmost(v.hwnd()), "a declined promotion survives the refresh");
    });
}

/// **The child fixture**: a child window's level request sends today's single call, with no
/// reconciler, no repair state and no owed level; in exclusive fullscreen both level flags send
/// `HWND_TOPMOST`. Plant: the reconciler on a child window (red: `Os`, and the repair state set at
/// every request).
#[test]
fn level_a_child_window_gets_one_call() {
    ts::run(|fx| {
        let parent = window(fx, NONE, WindowLevel::Normal);
        let handle = rwh_06::Win32WindowHandle::new(
            std::num::NonZeroIsize::new(parent.hwnd() as isize).unwrap(),
        );
        let attributes = unsafe {
            ts::attributes(NONE).with_parent_window(Some(rwh_06::RawWindowHandle::Win32(handle)))
        };
        let child = fx.window(attributes);
        assert!(child.state().window_flags.contains(WindowFlags::CHILD), "gate: a child");

        trace::start();
        child.set_window_level(WindowLevel::AlwaysOnTop);
        let records = trace::take();
        let flags = SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        assert_eq!(order_calls(&records), [(id(child.hwnd()), HWND_TOPMOST as isize, flags)]);
        assert!(outcomes(&records).is_empty(), "no reconciler");
        assert!(!records.iter().any(|r| r.call == Call::Mark("reconcile")));
        assert!(!child.state().owner_repair);

        child.set_window_level(WindowLevel::AlwaysOnBottom);
        let records = trace::take();
        assert_eq!(order_calls(&records), [(id(child.hwnd()), HWND_BOTTOM as isize, flags)]);
        assert!(!child.state().bottom_owed, "a child owes no level");

        // An equal request: no call, as today.
        child.set_window_level(WindowLevel::AlwaysOnBottom);
        assert!(order_calls(&trace::take()).is_empty());
    });
}

// ---------------------------------------------------------------------------------------------
// Every level request reaches the reconciler
// ---------------------------------------------------------------------------------------------

/// With W and its family at their targets and nothing owed, an equal `level` request whose
/// enumeration fails sets W's repair state, the only reason the next equal request has to run:
/// that request runs to its read-back, which clears the state (`Applied`), and a further one is a
/// no-op.
#[track_caller]
fn repair_alone_runs_the_call(w: &Window, level: WindowLevel, name: &str) {
    trace::fail_when(|call| *call == Call::EnumWindows);
    w.set_window_level(level);
    trace::heal();
    let failed = matches!(outcome(), Outcome::Failed(Failure::Membership(_)));
    assert!(failed && w.state().owner_repair, "{name}: gate: the repair state set");
    w.set_window_level(level);
    assert_eq!(outcome(), Outcome::Applied, "{name}: the repair state alone runs the call");
    assert!(!w.state().owner_repair, "{name}: the repair state cleared by the read-back");
    w.set_window_level(level);
    assert_eq!(outcome(), Outcome::Unchanged, "{name}: then a no-op");
}

/// **A level declined over a foreign window is applied by the same request once the window is
/// gone**; and an equal request whose only reason to run is the repair state runs. Plants:
/// `apply_diff`'s empty-diff return before the reconciler (red: the second request writes
/// nothing); a gate that tests the bands alone (red: the request with the repair state set and the
/// bands right is a no-op, and leaves the state set).
#[test]
fn level_an_equal_request_applies_a_declined_level_once_unblocked() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let h = ft.window(w.hwnd(), 0);

        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        let records = trace::take();
        assert!(matches!(outcomes(&records)[..], [Outcome::DeclinedWhole(_)]), "{records:?}");
        assert!(order_calls(&records).is_empty(), "a declined level writes nothing");
        assert!(!ts::topmost(w.hwnd()));
        assert!(!w.state().owner_repair, "a declined level sets no repair state");

        ft.destroy(h);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(w.hwnd()));

        repair_alone_runs_the_call(&w, WindowLevel::AlwaysOnTop, "W");
    });
}

/// Exclusive fullscreen whose promotion is declined over a foreign window; the window closes; the
/// same `set_fullscreen` again, from the loop's thread or another. The reconciler runs on the
/// loop's thread, after the window-state lock is released; the window is promoted; the video mode
/// is not set again; and leaving fullscreen restores the bounds saved before it.
fn equal_fullscreen_after_a_decline(from_the_loop_thread: bool) {
    ts::run(move |fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let h = ft.window(w.hwnd(), 0);
        let before = rect(w.hwnd());
        let fullscreen = exclusive(w.hwnd());

        trace::start();
        w.set_fullscreen(Some(fullscreen.clone()));
        let records = trace::take();
        assert!(matches!(outcomes(&records)[..], [Outcome::DeclinedWhole(_)]), "{records:?}");
        assert_eq!(display_changes(&records), [false], "gate: the mode set once");
        assert!(!ts::topmost(w.hwnd()), "gate: the promotion declined");

        ft.destroy(h);
        let loop_thread = this_thread();
        if from_the_loop_thread {
            // A reconciler run while `set_fullscreen` holds the lock would never return: "this
            // function will not return on the second call" (`Mutex::lock`).
            let watchdog = ts::Watchdog::new(
                "level_an_equal_fullscreen_from_the_loop_thread_applies_a_declined_promotion",
                Duration::from_secs(5),
            );
            w.set_fullscreen(Some(fullscreen.clone()));
            drop(watchdog);
        } else {
            std::thread::scope(|scope| {
                scope.spawn(|| w.set_fullscreen(Some(fullscreen.clone())));
            });
            assert!(ts::pump_until(|| ts::topmost(w.hwnd()), Duration::from_secs(5)));
        }
        let records = trace::take();
        let entries: Vec<u32> = records
            .iter()
            .filter(|record| record.call == Call::Mark("reconcile"))
            .map(|record| record.thread)
            .collect();
        assert_eq!(entries, [loop_thread], "the reconciler ran once, on the loop's thread");
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        assert!(ts::topmost(w.hwnd()), "promoted");
        assert!(display_changes(&records).is_empty(), "the video mode is not set again");

        w.set_fullscreen(None);
        let records = trace::take();
        assert_eq!(display_changes(&records), [true], "the mode reset at the exit");
        assert!(!ts::topmost(w.hwnd()));
        assert_eq!(rect(w.hwnd()), before, "the bounds saved before fullscreen are restored");
    });
}

/// Plants: `set_fullscreen`'s early returns before the reconciler (red: not promoted); dropping
/// those returns (red: the mode set again, and the fullscreen bounds restored); the reconciler run
/// on the caller's thread (red by the recorded thread).
#[test]
fn level_an_equal_fullscreen_from_another_thread_applies_a_declined_promotion() {
    equal_fullscreen_after_a_decline(false);
}

/// Plant: the reconciler run while `set_fullscreen` still holds the window-state lock (red by the
/// watchdog).
#[test]
fn level_an_equal_fullscreen_from_the_loop_thread_applies_a_declined_promotion() {
    equal_fullscreen_after_a_decline(true);
}

// ---------------------------------------------------------------------------------------------
// The bottom level at run time
// ---------------------------------------------------------------------------------------------

pub(super) fn this_thread() -> u32 {
    unsafe { GetCurrentThreadId() }
}

/// Asserts that `w` owns no window but the thread's default IME window, so that it passes the
/// family test, and says which windows it owns otherwise.
fn assert_alone(w: HWND) {
    let ime = unsafe { windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd(w) };
    let owned: Vec<HWND> = ts::z_order().into_iter().filter(|&h| ts::owner(h) == w).collect();
    assert!(owned.iter().all(|&h| h == ime), "W owns {owned:?} (IME window {ime:?})");
    assert!(family_test(w, &TopLevel::read().unwrap()), "gate: W passes the family test");
}

fn bottom_calls(records: &[Record], w: HWND) -> usize {
    order_calls(records)
        .iter()
        .filter(|&&(h, after, _)| h == id(w) && after == HWND_BOTTOM as isize)
        .count()
}

/// **The family test and the default IME window**: a window that owns only the thread's default
/// IME window passes; it still passes with a window of its own thread under the IME window, and
/// fails with a window of another thread there, and with a second window of its own. Plants: the
/// IME window excluded whatever is under it (red: passes over a foreign window); every owned
/// window counted (red: fails alone).
#[test]
fn level_the_family_test_excludes_the_ime_window_only_over_the_loop_s_thread() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        // The default IME window is owned by the thread's active window.
        w.set_visible(true);
        let ime = unsafe { ImmGetDefaultIMEWnd(w.hwnd()) };
        assert_eq!(ts::owner(ime), w.hwnd(), "gate: W owns the default IME window");
        let passes = || family_test(w.hwnd(), &TopLevel::read().unwrap());
        assert!(passes(), "only the IME window");

        let own = ts::raw_window(ime, 0);
        assert!(passes(), "a window of the loop's thread under the IME window");
        let ft = ForeignThread::new(fx.desktop);
        let foreign = ft.window(own, 0);
        assert!(!passes(), "a window of another thread under the IME window");
        ft.destroy(foreign);
        assert!(passes(), "gate: the foreign window gone");

        let second = ts::raw_window(w.hwnd(), 0);
        assert!(!passes(), "a second owned window");
        ts::destroy(second);
        ts::destroy(own);
    });
}

/// **From normal, and from always on top, to always on bottom**: the window ends ordinary at the
/// bottom of the desktop's order; an equal request then sends nothing. Plants: the reconciler
/// without the bottom step (red: not at the bottom); the band read-back taken as proof the step
/// ran; the step on a healthy repeat.
#[test]
fn level_always_on_bottom_puts_the_window_at_the_bottom() {
    ts::run(|fx| {
        for from in [WindowLevel::Normal, WindowLevel::AlwaysOnTop] {
            let w = window(fx, NONE, from);
            w.set_visible(true);
            let x = ts::raw_window(NONE, 0);
            ts::show(x);
            assert_alone(w.hwnd());

            trace::start();
            w.set_window_level(WindowLevel::AlwaysOnBottom);
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Applied], "from {from:?}");
            assert_eq!(bottom_calls(&records, w.hwnd()), 1, "from {from:?}");
            assert!(!ts::topmost(w.hwnd()), "from {from:?}: ordinary");
            assert!(ts::at_bottom(w.hwnd()), "from {from:?}: at the bottom");
            assert!(!w.state().bottom_owed);

            w.set_window_level(WindowLevel::AlwaysOnBottom);
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Unchanged], "from {from:?}");
            assert!(order_calls(&records).is_empty(), "from {from:?}: a healthy repeat");
            ts::destroy(x);
        }
    });
}

/// **Always on bottom and exclusive fullscreen, in both orders**: no panic, topmost while
/// exclusive, ordinary at the bottom once it leaves, with `HWND_BOTTOM` sent at the exit. Plant:
/// the step under exclusive fullscreen. (The exit's demotion moves the window, which owes its level
/// again by the move rule, so an owed level not set again at the exit is red on the transition pin
/// `the_bottom_level_is_owed_when_the_masked_level_becomes_always_on_bottom`, not here.)
#[test]
fn level_always_on_bottom_and_exclusive_fullscreen_in_both_orders() {
    ts::run(|fx| {
        for bottom_first in [true, false] {
            let w = window(fx, NONE, WindowLevel::Normal);
            w.set_visible(true);
            let x = ts::raw_window(NONE, 0);
            ts::show(x);
            let fullscreen = exclusive(w.hwnd());
            trace::start();
            if bottom_first {
                w.set_window_level(WindowLevel::AlwaysOnBottom);
                assert!(ts::at_bottom(w.hwnd()), "gate: at the bottom");
                w.set_fullscreen(Some(fullscreen));
            } else {
                w.set_fullscreen(Some(fullscreen));
                w.set_window_level(WindowLevel::AlwaysOnBottom);
            }
            let case = format!("bottom first {bottom_first}");
            assert!(ts::topmost(w.hwnd()), "{case}: topmost while exclusive");
            // Owed once the masked level becomes always on bottom: after a bottom call, by the band
            // change into exclusive fullscreen; otherwise at the exit.
            assert_eq!(w.state().bottom_owed, bottom_first, "{case}: owed through exclusive");
            assert_eq!(bottom_calls(&trace::take(), w.hwnd()), usize::from(bottom_first), "{case}");

            w.set_fullscreen(None);
            let records = trace::take();
            assert_eq!(bottom_calls(&records, w.hwnd()), 1, "{case}: sent at the exit");
            assert!(!ts::topmost(w.hwnd()), "{case}: ordinary");
            assert!(ts::at_bottom(w.hwnd()), "{case}: at the bottom");
            ts::destroy(x);
        }
    });
}

/// **Always on bottom in a family is not applied, and kept owed; a request for another level
/// clears it**: after `Normal`, the family dissolved, and an equal `Normal`, no `HWND_BOTTOM`.
/// Plants: a bottom move in a family; an owed level cleared only by a successful call (red: the
/// equal `Normal` sends `HWND_BOTTOM`).
#[test]
fn level_always_on_bottom_in_a_family_is_kept_owed_until_another_level() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        w.set_visible(true);
        ts::show(p);

        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnBottom);
        assert_eq!(bottom_calls(&trace::take(), w.hwnd()), 0, "not applied in a family");
        assert!(w.state().bottom_owed, "kept owed");

        w.set_window_level(WindowLevel::Normal);
        assert!(!w.state().bottom_owed, "cleared by a request for another level");
        ts::destroy(p);
        trace::take();
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(bottom_calls(&trace::take(), w.hwnd()), 0);
    });
}

/// **An always-on-bottom window whose only owned window is released**, with no re-show, in both
/// orders: its level applied before the owned window exists, which is then shown with `SW_SHOW`
/// (owed exactly if Windows moves the owner with it, which is recorded), and applied while the
/// family exists (not applied, kept owed). At the bottom after an equal request in both, owing
/// nothing. Plant: an owed level kept while the family exists (red: the second order sends a
/// bottom call in the family).
#[test]
fn level_always_on_bottom_applies_once_the_family_dissolves() {
    ts::run(|fx| {
        for before_the_family in [true, false] {
            let case = format!("level before the family: {before_the_family}");
            let w = window(fx, NONE, WindowLevel::Normal);
            w.set_visible(true);
            let x = ts::raw_window(NONE, 0);
            ts::show(x);
            let p = if before_the_family {
                w.set_window_level(WindowLevel::AlwaysOnBottom);
                assert!(ts::at_bottom(w.hwnd()), "{case}: gate: at the bottom");
                let p = ts::raw_window(w.hwnd(), 0);
                unsafe { ShowWindow(p, SW_SHOW) };
                p
            } else {
                let p = ts::raw_window(w.hwnd(), 0);
                ts::show(p);
                w.set_window_level(WindowLevel::AlwaysOnBottom);
                p
            };
            let moved = !ts::at_bottom(w.hwnd());
            if before_the_family {
                let _ = writeln!(std::io::stderr(), "{case}: SW_SHOW moved the owner: {moved}");
            } else {
                assert!(moved, "{case}: gate: off the bottom in the family");
            }
            assert_eq!(w.state().bottom_owed, moved, "{case}: owed exactly when off the bottom");

            // The release can move W too: a destroyed active window activates its owner.
            ts::destroy(p);
            let off = !ts::at_bottom(w.hwnd());
            assert_eq!(w.state().bottom_owed, off, "{case}: owed exactly when off the bottom");
            trace::start();
            w.set_window_level(WindowLevel::AlwaysOnBottom);
            let sent = bottom_calls(&trace::take(), w.hwnd());
            assert_eq!(sent, usize::from(off), "{case}");
            assert!(ts::at_bottom(w.hwnd()), "{case}: at the bottom");
            assert!(!w.state().bottom_owed, "{case}");
            ts::destroy(x);
        }
    });
}

/// **The group move**: an always-on-bottom window at the bottom, sent there alone, whose owned
/// window, made after it reached the bottom, is shown with `SW_SHOW` or `SW_SHOWNA`, given
/// `HWND_TOP`, activated, or hidden while it is the active window; run with W the thread's active
/// window, with another window of the thread active, and with no window of the thread active (a
/// window of another thread activated while the two threads share their input state, which they
/// stop sharing after; the hide of the active owned window runs there from its own state, the
/// owned window active, since it cannot run with none). For each, whether Windows moved W is
/// recorded, and W's bottom level is owed exactly when it moved (a `WM_WINDOWPOSCHANGED` without
/// `SWP_NOZORDER` reached it). The run with another window active counts only if some operation
/// moved W. `SW_MAXIMIZE` on an always-on-bottom window already maximized moves nothing, owes
/// nothing and sends no `HWND_BOTTOM`. Plants: the level owed only at winit's own shows (red: not
/// owed after a group move); the level owed at every message (red: the maximize owes).
#[test]
fn level_a_group_move_owes_the_bottom_level() {
    let operations = ["SW_SHOW", "SW_SHOWNA", "activation", "HWND_TOP", "hidden while active"];
    ts::run(move |fx| {
        let ft = ForeignThread::new(fx.desktop);
        for active in ["W", "another window", "no window"] {
            let mut any_moved = false;
            for operation in operations {
                let case = format!("{operation}, {active} active");
                let level = WindowLevel::AlwaysOnBottom;
                let w = fx.window(ts::attributes(NONE).with_window_level(level));
                w.set_visible(true);
                let x = ts::raw_window(NONE, 0);
                ts::show(x);
                let xa = (active == "another window").then(active_window);
                // A window of another thread activated while the two threads share their input
                // state, which they stop sharing after: the active window stays with its thread.
                // The hide of the active owned window runs from its own state, P active.
                let none_active = active == "no window" && operation != "hidden while active";
                let fa = none_active.then(|| {
                    let fa = ft.window(NONE, 0);
                    ft.show(fa);
                    let own = unsafe { GetCurrentThreadId() };
                    let other = unsafe { GetWindowThreadProcessId(fa, ptr::null_mut()) };
                    let shared = unsafe { AttachThreadInput(own, other, 1) };
                    let activated = unsafe { SetActiveWindow(fa) };
                    let split = unsafe { AttachThreadInput(own, other, 0) };
                    ts::pump();
                    let now = unsafe { GetActiveWindow() };
                    let calls = format!("{shared} {activated:?} {split}, active {now:?}");
                    assert!(now.is_null(), "{case}: gate: no window of the thread active: {calls}");
                    fa
                });
                assert!(ts::at_bottom(w.hwnd()) && !w.state().bottom_owed, "{case}: gate");
                let p = ts::raw_window(w.hwnd(), 0);
                match operation {
                    "SW_SHOW" => unsafe {
                        ShowWindow(p, SW_SHOW);
                    },
                    "SW_SHOWNA" => unsafe {
                        ShowWindow(p, SW_SHOWNA);
                    },
                    "activation" => {
                        ts::show(p);
                        unsafe { SetActiveWindow(p) };
                    },
                    "HWND_TOP" => {
                        ts::show(p);
                        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                        unsafe { SetWindowPos(p, HWND_TOP, 0, 0, 0, 0, flags) };
                    },
                    _ => {
                        ts::show(p);
                        unsafe { SetActiveWindow(p) };
                        assert_eq!(unsafe { GetActiveWindow() }, p, "{case}: gate: P active");
                        unsafe { ShowWindow(p, SW_HIDE) };
                    },
                }
                let moved = !ts::at_bottom(w.hwnd());
                assert_eq!(w.state().bottom_owed, moved, "{case}: owed exactly when moved");
                let _ = writeln!(std::io::stderr(), "{case}: moved the owner: {moved}");
                any_moved |= moved;
                ts::destroy(p);
                ts::destroy(x);
                if let Some(xa) = xa {
                    ts::destroy(xa);
                }
                if let Some(fa) = fa {
                    ft.destroy(fa);
                }
            }
            if active == "another window" {
                assert!(any_moved, "{active} active: gate: some operation moved W");
            }
        }

        let attributes = ts::attributes(NONE)
            .with_window_level(WindowLevel::AlwaysOnBottom)
            .with_visible(true)
            .with_maximized(true);
        let m = fx.window(attributes);
        assert!(ts::at_bottom(m.hwnd()) && !m.state().bottom_owed, "gate: maximized at the bottom");
        trace::start();
        m.set_resizable(false);
        let records = trace::take();
        let maximize = records.iter().any(|record| {
            matches!(record.call, Call::ShowWindow { hwnd, command }
                if hwnd == id(m.hwnd()) && command == SW_MAXIMIZE)
        });
        assert!(maximize, "gate: SW_MAXIMIZE sent");
        assert!(!m.state().bottom_owed, "SW_MAXIMIZE on a maximized window owes nothing");
        assert_eq!(bottom_calls(&records, m.hwnd()), 0);
        assert!(ts::at_bottom(m.hwnd()));
    });
}

/// Where in `records` the bottom call on `w` falls, against a mark: whether every bottom call comes
/// after the mark `name`.
fn bottom_after_mark(records: &[Record], w: HWND, name: &'static str) -> bool {
    let mark = records.iter().position(|r| r.call == Call::Mark(name)).expect(name);
    let bottom = records.iter().position(|r| {
        matches!(r.call, Call::SetWindowPos { hwnd, after, .. }
            if hwnd == id(w) && after == HWND_BOTTOM as isize && !r.failed)
    });
    bottom.is_some_and(|bottom| bottom > mark)
}

/// **Borderless fullscreen**: a visible, inactive always-on-bottom window at the bottom enters
/// borderless fullscreen. The frame refresh's activation moves it, which owes its bottom level;
/// the bottom step runs at the end of `set_fullscreen`'s work, after its taskbar mark and bounds
/// call, so the window ends at the bottom owing nothing, and the next equal request sends nothing.
/// Plants: the level owed only at winit's own shows (red: off the bottom after the change); the
/// level call's end inside the flag change (red: the bottom call before the bounds call).
#[test]
fn level_borderless_fullscreen_owes_the_bottom_level() {
    ts::run(|fx| {
        let attributes =
            ts::attributes(NONE).with_window_level(WindowLevel::AlwaysOnBottom).with_active(false);
        let w = fx.window(attributes);
        w.set_visible(true);
        let xa = active_window();
        let names = [("W", w.hwnd()), ("XA", xa)];
        let gate = ts::labelled_order(&names);
        assert!(ts::at_bottom(w.hwnd()) && !w.state().bottom_owed, "gate: at the bottom: {gate}");

        trace::start();
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        let records = trace::take();
        assert_eq!(bottom_calls(&records, w.hwnd()), 1, "applied once");
        assert!(
            bottom_after_mark(&records, w.hwnd(), "fullscreen moves done"),
            "after the bounds call"
        );
        let order = ts::labelled_order(&names);
        assert!(ts::at_bottom(w.hwnd()) && !w.state().bottom_owed, "at the bottom: {order}");

        w.set_window_level(WindowLevel::AlwaysOnBottom);
        assert_eq!(bottom_calls(&trace::take(), w.hwnd()), 0, "nothing owed");
    });
}

/// **Leaving exclusive fullscreen**: the bottom level the exit owes is applied after the placement
/// restore, the last of `set_fullscreen`'s calls that can move the window. Plant: the level call's
/// end inside the flag change (red: the bottom call before the restore).
#[test]
fn level_leaving_exclusive_fullscreen_applies_the_bottom_level_last() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::AlwaysOnBottom);
        w.set_visible(true);
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        w.set_fullscreen(Some(exclusive(w.hwnd())));
        assert!(ts::topmost(w.hwnd()), "gate: topmost while exclusive");
        trace::start();
        w.set_fullscreen(None);
        let records = trace::take();
        assert!(bottom_after_mark(&records, w.hwnd(), "fullscreen moves done"), "{records:?}");
        assert!(!ts::topmost(w.hwnd()) && ts::at_bottom(w.hwnd()), "ordinary at the bottom");
        assert!(!w.state().bottom_owed);
    });
}

/// An always-on-bottom window that owes its level, with an unrelated window: raised above that
/// window, or, `at_bottom`, sent back to the bottom by a raw `HWND_BOTTOM` of the application's,
/// a move off winit's own calls that owes the level too.
fn owing_bottom_window(fx: &Fixture<'_>, at_bottom: bool) -> (Window, HWND) {
    let w = window(fx, NONE, WindowLevel::AlwaysOnBottom);
    w.set_visible(true);
    let x = ts::raw_window(NONE, 0);
    ts::show(x);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe { SetWindowPos(w.hwnd(), HWND_TOP, 0, 0, 0, 0, flags) };
    if at_bottom {
        w.state().bottom_owed = false;
        unsafe { SetWindowPos(w.hwnd(), HWND_BOTTOM, 0, 0, 0, 0, flags) };
        assert!(ts::at_bottom(w.hwnd()), "gate: at the bottom by a raw HWND_BOTTOM");
    } else {
        assert!(!ts::at_bottom(w.hwnd()), "gate: raised");
    }
    assert!(w.state().bottom_owed, "gate: owed");
    (w, x)
}

/// **A plain bottom call owes nothing**, of a window that owns nothing and of one that owns the
/// thread's default IME window, from the middle of the order and from the bottom: an
/// always-on-bottom window owes its level, and the bottom call that applies it owes nothing again,
/// and a further equal request writes nothing. From the middle its own messages are one
/// `WM_WINDOWPOSCHANGING` and one `WM_WINDOWPOSCHANGED`; a window already at the bottom (sent there
/// by a raw `HWND_BOTTOM`) gets the `WM_WINDOWPOSCHANGING` alone and is not moved. Their
/// insert-after reads `HWND_BOTTOM`, also for the window owning the IME window, as the call carries
/// `SWP_NOOWNERZORDER` (without it, Windows reports the IME window there). Plants: the call's own
/// messages counted as moves off the bottom (red: owed after every bottom call); a lone
/// `WM_WINDOWPOSCHANGING` counted as owing (red: the raw `HWND_BOTTOM` case's second request
/// writes).
#[test]
fn level_the_bottom_call_s_own_move_owes_nothing() {
    ts::run(|fx| {
        for (owns_ime, at_bottom) in [(true, false), (false, false), (true, true), (false, true)] {
            let case = format!("owning the IME window {owns_ime}, from the bottom {at_bottom}");
            let (w, x) = owing_bottom_window(fx, at_bottom);
            let ime = unsafe { ImmGetDefaultIMEWnd(w.hwnd()) };
            let _xa = (!owns_ime).then(active_window);
            let owned: Vec<HWND> =
                ts::z_order().into_iter().filter(|&h| ts::owner(h) == w.hwnd()).collect();
            let expected = if owns_ime { vec![ime] } else { Vec::new() };
            assert_eq!(owned, expected, "{case}: gate: what W owns");
            let watch = Interference::new(WM_WINDOWPOSCHANGING, Action::Watch, false);
            let data = &watch as *const Interference as usize;
            unsafe { SetWindowSubclass(w.hwnd(), Some(interfere), 1, data) };
            trace::start();
            w.set_window_level(WindowLevel::AlwaysOnBottom);
            unsafe { RemoveWindowSubclass(w.hwnd(), Some(interfere), 1) };
            let records = trace::take();
            assert_eq!(bottom_calls(&records, w.hwnd()), 1, "{case}: gate: the bottom call");
            let own = if at_bottom { "g" } else { "gd" };
            assert_eq!(watch.sequence(), own, "{case}: the call's own messages");
            let to_bottom = watch.messages.borrow().iter().all(|m| m.3 == HWND_BOTTOM as isize);
            assert!(to_bottom, "{case}: their insert-after");
            assert_eq!(outcomes(&records), [Outcome::Applied], "{case}");
            assert!(!w.state().bottom_owed && ts::at_bottom(w.hwnd()), "{case}: nothing owed");
            w.set_window_level(WindowLevel::AlwaysOnBottom);
            let records = trace::take();
            assert_eq!(bottom_calls(&records, w.hwnd()), 0, "{case}: a further request");
            drop(w);
            ts::destroy(x);
        }
    });
}

/// What [`interfere`], a window procedure of the application's above winit's, does to its window
/// at the first message of the kind `at` that moves the window in the z-order, before or after
/// passing it on: once (one-shot), or at every such message (installed for good). It records the
/// window's position messages.
struct Interference {
    at: u32,
    action: Action,
    /// Acts before passing the message on.
    before: bool,
    /// Acts at every such message, not once.
    forever: bool,
    /// The window [`Action::Redirect`] names: the unrelated window above W, or, for
    /// [`Action::RedirectDown`], the one below it.
    target: Cell<HWND>,
    done: Cell<bool>,
    inside: Cell<bool>,
    /// A message that moves the window in the z-order has come: the bottom call's first, or the
    /// procedure's. The frame refresh of a level change, before the bottom call, moves none.
    recording: Cell<bool>,
    /// The window's `WM_WINDOWPOSCHANGING` and `WM_WINDOWPOSCHANGED` messages from then on, in the
    /// order the procedure gets them: whether each came from its own move, the message, and its
    /// `WINDOWPOS.flags` and `hwndInsertAfter` as sent.
    messages: RefCell<Vec<(bool, u32, u32, isize)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// Moves the window to the top (`HWND_TOP`).
    Lift,
    /// The same, and strips the message's own z-order move (`SWP_NOZORDER` on its `WINDOWPOS`).
    LiftStripped,
    /// The same with `SWP_NOSENDCHANGING`, which sends `WM_WINDOWPOSCHANGED` alone.
    LiftUnannounced,
    /// A `SetWindowPos` of the window that moves nothing in the z-order (`SWP_NOZORDER`).
    Neutral,
    /// Vetoes the message's z-order move (`SWP_NOZORDER` on its `WINDOWPOS`), moving nothing.
    Veto,
    /// Redirects the message's z-order move below the unrelated window above W.
    Redirect,
    /// Redirects it below the unrelated window below W, which moves W.
    RedirectDown,
    /// Adds `SWP_FRAMECHANGED` to every `WM_WINDOWPOSCHANGING`.
    FrameChange,
    /// Withholds every position message from winit's procedure.
    Withhold,
    /// Nothing: the procedure only records.
    Watch,
    /// Makes the window owned by this window.
    Reown(HWND),
}

impl Interference {
    fn new(at: u32, action: Action, before: bool) -> Interference {
        let (done, inside, recording) = (Cell::new(false), Cell::new(false), Cell::new(false));
        let (target, messages) = (Cell::new(NONE), RefCell::new(Vec::new()));
        let forever = false;
        Interference { at, action, before, forever, target, done, inside, recording, messages }
    }

    /// The same, installed for good: it acts at every such message.
    fn forever(self) -> Interference {
        Interference { forever: true, ..self }
    }

    /// The messages the procedure got, by kind and origin: `'g'` for a `WM_WINDOWPOSCHANGING`,
    /// `'d'` for a `WM_WINDOWPOSCHANGED`, upper case for those of its own move.
    fn sequence(&self) -> String {
        let letter = |&(inside, msg, ..): &(bool, u32, u32, isize)| {
            let letter = if msg == WM_WINDOWPOSCHANGING { 'g' } else { 'd' };
            if inside { letter.to_ascii_uppercase() } else { letter }
        };
        self.messages.borrow().iter().map(letter).collect()
    }

    fn act(&self, hwnd: HWND, pos: *mut WINDOWPOS) {
        self.inside.set(true);
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        match self.action {
            Action::Lift | Action::LiftStripped => unsafe {
                SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, flags);
            },
            Action::LiftUnannounced => unsafe {
                SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, flags | SWP_NOSENDCHANGING);
            },
            Action::Neutral => unsafe {
                SetWindowPos(hwnd, ptr::null_mut(), 0, 0, 0, 0, flags | SWP_NOZORDER);
            },
            Action::Veto => unsafe { (*pos).flags |= SWP_NOZORDER },
            Action::Redirect | Action::RedirectDown => unsafe {
                (*pos).hwndInsertAfter = self.target.get();
            },
            Action::FrameChange | Action::Withhold | Action::Watch => {},
            Action::Reown(owner) => unsafe {
                util::set_window_long(hwnd, GWLP_HWNDPARENT, owner as isize);
            },
        }
        self.inside.set(false);
        if self.action == Action::LiftStripped {
            unsafe { (*pos).flags |= SWP_NOZORDER };
        }
    }
}

unsafe extern "system" fn interfere(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let interference = unsafe { &*(data as *const Interference) };
    let pos = lparam as *mut WINDOWPOS;
    let positions = msg == WM_WINDOWPOSCHANGING || msg == WM_WINDOWPOSCHANGED;
    let flags = if positions { unsafe { (*pos).flags } } else { 0 };
    if positions && flags & SWP_NOZORDER == 0 {
        interference.recording.set(true);
    }
    if positions && interference.recording.get() {
        let after = unsafe { (*pos).hwndInsertAfter } as isize;
        interference.messages.borrow_mut().push((interference.inside.get(), msg, flags, after));
    }
    match interference.action {
        Action::Withhold if positions => {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        },
        Action::FrameChange if msg == WM_WINDOWPOSCHANGING => unsafe {
            (*pos).flags |= SWP_FRAMECHANGED;
        },
        _ => {},
    }
    let acts = positions
        && interference.action != Action::Watch
        && msg == interference.at
        && flags & SWP_NOZORDER == 0
        && !interference.inside.get()
        && (interference.forever || !interference.done.get());
    if acts && interference.before {
        interference.done.set(true);
        interference.act(hwnd, pos);
    }
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if acts && !interference.before {
        interference.done.set(true);
        interference.act(hwnd, pos);
    }
    result
}

/// An ordinary window W between two unrelated windows, or at the bottom below them, set always on
/// bottom with [`interfere`] on it, which stays on through `check`: `check` gets W and the call's
/// record.
fn interfered_bottom_call(
    fx: &Fixture<'_>,
    at_bottom: bool,
    interference: &Interference,
    check: impl FnOnce(&Window, &[Record]),
) {
    let below = ts::raw_window(NONE, 0);
    ts::show(below);
    let w = window(fx, NONE, WindowLevel::Normal);
    w.set_visible(true);
    let above = ts::raw_window(NONE, 0);
    ts::show(above);
    if at_bottom {
        unsafe { SetWindowPos(w.hwnd(), HWND_BOTTOM, 0, 0, 0, 0, NOZ) };
        assert!(ts::at_bottom(w.hwnd()), "gate: W at the bottom");
    } else {
        assert!(ts::above(w.hwnd(), below) && ts::above(above, w.hwnd()), "gate: W in the middle");
    }
    let down = interference.action == Action::RedirectDown;
    interference.target.set(if down { below } else { above });
    let data = interference as *const Interference as usize;
    unsafe { SetWindowSubclass(w.hwnd(), Some(interfere), 1, data) };
    trace::start();
    w.set_window_level(WindowLevel::AlwaysOnBottom);
    let records = trace::take();
    assert_eq!(bottom_calls(&records, w.hwnd()), 1, "gate: one bottom call");
    check(&w, &records);
    unsafe { RemoveWindowSubclass(w.hwnd(), Some(interfere), 1) };
    drop(w);
    ts::destroy(below);
    ts::destroy(above);
}

/// The level owed after an interfered bottom call converges: the next equal request sends one
/// bottom call, which leaves W at the bottom owing nothing, and a further one writes nothing.
#[track_caller]
fn assert_converges(w: &Window, case: &str) {
    assert!(w.state().bottom_owed, "{case}: the level owed");
    w.set_window_level(WindowLevel::AlwaysOnBottom);
    let records = trace::take();
    assert_eq!(bottom_calls(&records, w.hwnd()), 1, "{case}: the next equal request");
    assert!(ts::at_bottom(w.hwnd()) && !w.state().bottom_owed, "{case}: then at the bottom");
    w.set_window_level(WindowLevel::AlwaysOnBottom);
    let records = trace::take();
    assert_eq!(bottom_calls(&records, w.hwnd()), 0, "{case}: a further one writes nothing");
}

/// **A window procedure's z-order moves during the bottom call leave the level owed** (the own
/// message), each by a one-shot procedure: a lift nested inside the call's `WM_WINDOWPOSCHANGING`,
/// W starting in the middle of the order and at the bottom (W ends at the bottom); a procedure
/// above winit's that lifts W before passing the call's own `WM_WINDOWPOSCHANGED` on, W starting
/// mid-order (W ends at the top, though winit sees what it sees for a nested lift), and one that
/// lifts W before passing `WM_WINDOWPOSCHANGING` on (W ends at the bottom); a nested lift that
/// strips the call's z-order move; a veto of the z-order move before passing
/// `WM_WINDOWPOSCHANGING` on, with no nested move; a redirect of the move below an unrelated window
/// before passing it on, another unrelated window still below W; a redirect made after passing it
/// on that moves W below the other unrelated window; a nested lift with `SWP_NOSENDCHANGING`. The
/// messages and W's place are recorded. Each leaves the level owed, and converges. Plants: the own
/// message told by nesting, or by `hwndInsertAfter` alone (red: the lift before the own
/// `WM_WINDOWPOSCHANGED` leaves W at the top owing nothing); a mark the first message consumes
/// (red: the nested `SWP_NOSENDCHANGING` lift owes nothing).
#[test]
fn level_a_move_during_the_bottom_call_leaves_the_level_owed() {
    ts::run(|fx| {
        let (g, d) = (WM_WINDOWPOSCHANGING, WM_WINDOWPOSCHANGED);
        // (case, message, action, before passing it on, W at the bottom first)
        let cases = [
            ("a nested lift, W in the middle", g, Action::Lift, false, false),
            ("a nested lift, W at the bottom", g, Action::Lift, false, true),
            ("a lift before the own CHANGED", d, Action::Lift, true, false),
            ("a lift before the own CHANGING", g, Action::Lift, true, false),
            ("a nested lift, stripped", g, Action::LiftStripped, false, false),
            ("a veto of the z-order move", g, Action::Veto, true, false),
            ("a redirect below another window", g, Action::Redirect, true, false),
            ("a redirect after, moving W", g, Action::RedirectDown, false, false),
            ("a nested lift, SWP_NOSENDCHANGING", g, Action::LiftUnannounced, false, false),
        ];
        for (case, at, action, before, at_bottom) in cases {
            let interference = Interference::new(at, action, before);
            interfered_bottom_call(fx, at_bottom, &interference, |w, records| {
                assert!(interference.done.get(), "{case}: gate: the procedure acted");
                let sequence = interference.sequence();
                let bottom = ts::at_bottom(w.hwnd());
                let _ = writeln!(
                    std::io::stderr(),
                    "{case}: messages {sequence}, W at the bottom after the call: {bottom}"
                );
                assert_eq!(outcomes(records), [Outcome::Applied], "{case}: the call succeeds");
                assert_converges(w, case);
            });
        }
    });
}

/// **What winit's procedure never receives it cannot count** (interference no call can see,
/// recorded as such): a one-shot procedure above winit's that vetoes the call's z-order move after
/// passing `WM_WINDOWPOSCHANGING` on. winit received the call's own message; Windows moves nothing
/// and sends no `WM_WINDOWPOSCHANGED`; W stays in the middle of the order, and nothing is owed.
#[test]
fn level_a_veto_after_the_message_reached_winit_is_not_counted() {
    ts::run(|fx| {
        let interference = Interference::new(WM_WINDOWPOSCHANGING, Action::Veto, false);
        interfered_bottom_call(fx, false, &interference, |w, records| {
            assert!(interference.done.get(), "gate: the procedure vetoed the move");
            assert_eq!(interference.sequence(), "g", "the call's own message alone");
            assert_eq!(outcomes(records), [Outcome::Applied]);
            assert!(!ts::at_bottom(w.hwnd()), "W stays in place");
            assert!(!w.state().bottom_owed, "nothing owed");
        });
    });
}

/// **Messages that cannot move W in the z-order are left out**: a nested call that moves nothing
/// in the z-order (`SWP_NOZORDER`), one-shot and installed for good, from the middle of the order
/// and from the bottom; a procedure installed for good that adds `SWP_FRAMECHANGED` to every
/// `WM_WINDOWPOSCHANGING`. The call owes nothing, W ends at the bottom, and a further request
/// writes nothing. Plant: a message carrying `SWP_NOZORDER` counted (red: owed, at every call for
/// the procedures installed for good).
#[test]
fn level_a_message_that_moves_nothing_in_the_z_order_is_left_out() {
    ts::run(|fx| {
        let g = WM_WINDOWPOSCHANGING;
        // (case, action, installed for good, W at the bottom first)
        let cases = [
            ("a neutral nested call, from the middle", Action::Neutral, false, false),
            ("a neutral nested call, from the bottom", Action::Neutral, false, true),
            ("a neutral nested call for good, from the middle", Action::Neutral, true, false),
            ("a neutral nested call for good, from the bottom", Action::Neutral, true, true),
            ("a frame change for good, from the middle", Action::FrameChange, true, false),
            ("a frame change for good, from the bottom", Action::FrameChange, true, true),
        ];
        for (case, action, forever, at_bottom) in cases {
            let interference = Interference::new(g, action, true);
            let interference = if forever { interference.forever() } else { interference };
            interfered_bottom_call(fx, at_bottom, &interference, |w, records| {
                let sequence = interference.sequence();
                let _ = writeln!(std::io::stderr(), "{case}: messages {sequence}");
                assert_eq!(outcomes(records), [Outcome::Applied], "{case}");
                assert!(ts::at_bottom(w.hwnd()), "{case}: W at the bottom");
                assert!(!w.state().bottom_owed, "{case}: nothing owed");
                w.set_window_level(WindowLevel::AlwaysOnBottom);
                let records = trace::take();
                assert_eq!(bottom_calls(&records, w.hwnd()), 0, "{case}: a further request");
            });
        }
    });
}

/// **A procedure installed for good that moves W at every bottom call owes the level at every
/// call** (the stated cost): one that lifts W inside every bottom call's `WM_WINDOWPOSCHANGING`,
/// and one that withholds all of W's position messages from winit's procedure. Each later request
/// sends one bottom call, which owes the level again, and none comes in between. Plant: a
/// procedure's move settled by the call's own message (red: the lift owes nothing).
#[test]
fn level_a_procedure_installed_for_good_owes_at_every_call() {
    ts::run(|fx| {
        let g = WM_WINDOWPOSCHANGING;
        for (case, action) in [("a lift", Action::Lift), ("withheld messages", Action::Withhold)] {
            let interference = Interference::new(g, action, false).forever();
            interfered_bottom_call(fx, false, &interference, |w, records| {
                let sequence = interference.sequence();
                let _ = writeln!(std::io::stderr(), "{case}: messages {sequence}");
                assert_eq!(outcomes(records), [Outcome::Applied], "{case}");
                assert!(w.state().bottom_owed, "{case}: owed after the call");
                for later in 1..=2 {
                    w.set_window_level(WindowLevel::AlwaysOnBottom);
                    let records = trace::take();
                    let sent = bottom_calls(&records, w.hwnd());
                    assert_eq!(sent, 1, "{case}: one bottom call at request {later}");
                    assert!(w.state().bottom_owed, "{case}: owed again after request {later}");
                }
            });
        }
    });
}

/// **A re-own during the bottom call owes nothing by the count**: a procedure that re-owns W
/// inside the call's own `WM_WINDOWPOSCHANGED` sends W no position message, so the call owes
/// nothing; the read-back catches the new owner (`Os` naming W's owner, the repair state set), and
/// the next level request finds W no longer eligible: no bottom call. A procedure that moves W
/// there leaves the level owed. Plant: every message during the call taken as its own (red: the
/// move owes nothing).
#[test]
fn level_a_re_own_during_the_bottom_call_owes_nothing() {
    ts::run(|fx| {
        let interference = Interference::new(WM_WINDOWPOSCHANGED, Action::Lift, false);
        interfered_bottom_call(fx, false, &interference, |w, records| {
            assert!(interference.done.get(), "gate: the procedure moved W");
            assert_eq!(interference.sequence(), "gdGD", "the own pair, then W's move");
            assert_eq!(outcomes(records), [Outcome::Applied]);
            assert_converges(w, "moved inside the own CHANGED");
        });

        let owner = ts::raw_window(NONE, 0);
        let interference = Interference::new(WM_WINDOWPOSCHANGED, Action::Reown(owner), false);
        interfered_bottom_call(fx, false, &interference, |w, records| {
            assert_eq!(ts::owner(w.hwnd()), owner, "gate: re-owned");
            assert_eq!(interference.sequence(), "gd", "re-owning sends no position message");
            let failed = Outcome::Failed(Failure::Owner(id(w.hwnd())));
            assert_eq!(outcomes(records), [failed], "the read-back catches it");
            assert!(w.state().owner_repair, "the repair state stays set");
            assert!(!w.state().bottom_owed, "nothing owed by the count");
            assert!(!family_test(w.hwnd(), &TopLevel::read().unwrap()), "W no longer eligible");
            w.set_window_level(WindowLevel::AlwaysOnBottom);
            assert_eq!(bottom_calls(&trace::take(), w.hwnd()), 0, "no bottom call");
        });
        ts::destroy(owner);
    });
}

/// **The show fixtures**: an always-on-bottom window with no family, hidden then shown, active
/// (`SW_SHOW`) and not (`SW_SHOWNOACTIVATE`), and shown maximized from hidden (`SW_MAXIMIZE`): at
/// the bottom after each show and re-show. Plants: the bottom level not owed again at a show (red:
/// at the top after `SW_SHOW`); the show-time step at the level block, before `maximize_command`
/// (red: the maximized window at the top).
#[test]
fn level_an_always_on_bottom_window_is_at_the_bottom_after_each_show() {
    ts::run(|fx| {
        for (active, maximized) in [(true, false), (false, false), (true, true)] {
            let attributes = ts::attributes(NONE)
                .with_window_level(WindowLevel::AlwaysOnBottom)
                .with_active(active);
            let w = fx.window(attributes);
            let x = ts::raw_window(NONE, 0);
            ts::show(x);
            assert_alone(w.hwnd());
            if maximized {
                w.set_maximized(true);
            }
            trace::start();
            w.set_visible(true);
            let records = trace::take();
            let case = format!("active {active}, maximized {maximized}");
            assert!(shows(&records) > 0, "{case}: gate: shown");
            assert!(ts::at_bottom(w.hwnd()), "{case}: at the bottom after the show");
            assert!(!ts::topmost(w.hwnd()), "{case}");
            assert!(!w.state().bottom_owed, "{case}");
            if maximized {
                assert!(w.is_maximized(), "{case}: gate: maximized");
            }

            w.set_visible(false);
            w.set_visible(true);
            assert!(ts::at_bottom(w.hwnd()), "{case}: at the bottom after a re-show");
            ts::destroy(x);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Healthy repeats, and retries after a failure: the level path
// ---------------------------------------------------------------------------------------------

/// **A repeated level call with nothing off writes nothing**, of either level. Plants: a restack
/// regardless of state; the repair state never cleared (red: the repeat knits again).
#[test]
fn level_a_healthy_repeat_writes_nothing() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        w.set_visible(true);
        ts::show(p);
        trace::start();
        for level in [WindowLevel::AlwaysOnTop, WindowLevel::Normal] {
            w.set_window_level(level);
            assert_eq!(outcome(), Outcome::Applied, "{level:?}");
            w.set_window_level(level);
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Unchanged], "{level:?}");
            assert!(positions(&records).is_empty(), "{level:?}: {:?}", positions(&records));
            assert_eq!(shows(&records), 0, "{level:?}");
        }
    });
}

/// **A band repair knits only the pairs it needs**: W owns x (its own on-top level, left ordinary
/// by its own failed call) and s, with an unrelated window U between s and W. W's equal request
/// promotes x, which sets W's repair state, and leaves s above U: the sibling is not placed. Plant:
/// the state making a call knit every pair (red: s placed directly above W, below U).
#[test]
fn level_a_band_repair_leaves_a_sibling_in_place() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let x = window(fx, w.hwnd(), WindowLevel::Normal);
        let s = ts::raw_window(w.hwnd(), 0);
        let u = ts::raw_window(NONE, 0);
        w.set_visible(true);
        x.set_visible(true);
        ts::show(u);
        ts::show(s);
        // U to the top, then s alone above it.
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        unsafe {
            SetWindowPos(u, HWND_TOP, 0, 0, 0, 0, flags);
            SetWindowPos(s, HWND_TOP, 0, 0, 0, 0, NOZ);
        }
        let order = ts::labelled_order(&[("W", w.hwnd()), ("s", s), ("U", u)]);
        assert!(ts::above(s, u) && ts::above(u, w.hwnd()), "gate: U between s and W: {order}");
        let xh = id(x.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == xh && after == HWND_TOPMOST as isize)
        });
        x.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(xh)), "gate");

        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        assert!(ts::topmost(x.hwnd()), "x repaired");
        assert!(!positions(&records).iter().any(|&(h, ..)| h == id(s)), "s not placed");
        let order = ts::labelled_order(&[("W", w.hwnd()), ("s", s), ("U", u)]);
        assert!(ts::above(s, u) && ts::above(u, w.hwnd()), "s left above U: {order}");
    });
}

/// W owning P, one band; W set always on top with the calls `fault` picks made to fail: the call
/// returns `Os` naming its step and leaves the repair state set, and the same level again
/// converges, then is a no-op. Then, the family at its targets and nothing owed, the repair state
/// alone runs an equal request ([`repair_alone_runs_the_call`]).
fn retry_converges(
    step: &'static str,
    mut fault: impl FnMut(&Call, isize, isize) -> bool + Send + 'static,
) {
    ts::run(move |fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        w.set_visible(true);
        ts::show(p);
        let (wh, ph) = (id(w.hwnd()), id(p));
        trace::start();
        trace::fail_when(move |call| fault(call, wh, ph));
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert!(matches!(outcome(), Outcome::Failed(_)), "{step}: the call fails");
        assert!(w.state().owner_repair, "{step}: the repair state stays set");

        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied, "{step}: the retry converges");
        assert!(!w.state().owner_repair, "{step}: cleared by the read-back");
        assert_bands(&[("W", w.hwnd(), true), ("P", p, true)]);
        assert!(ts::knit_above(p, w.hwnd()), "{step}: P knit above W");

        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Unchanged, "{step}: then a no-op");

        repair_alone_runs_the_call(&w, WindowLevel::AlwaysOnTop, step);
    });
}

/// Plants: the repair state removed (red: the retry finds the bands right and leaves P unknit);
/// a pending state only one path honours (red: the request with the repair state set, the bands
/// right and nothing owed is a no-op, and leaves the state set).
#[test]
fn level_a_band_failure_converges_on_retry() {
    retry_converges("the bands", |call, _, p| {
        matches!(*call, Call::SetWindowPos { hwnd, after, .. }
            if hwnd == p && after == HWND_TOPMOST as isize)
    });
}

/// Plant: the knit keyed on the repair state the same call's no-op gate set (red: the failed call's
/// knit is never redone, as the retry's entry state was set by the failed call, not by itself).
#[test]
fn level_a_placement_failure_converges_on_retry() {
    retry_converges("the knit", |call, w, p| places(call, p, w));
}

/// Plant: the read-back removed (red: the failed read returns `Ok`).
#[test]
fn level_a_read_back_failure_converges_on_retry() {
    // P's reads in the call: before the writes, after its band call, and in the read-back.
    let mut reads = 0;
    retry_converges("the read-back", move |call, _, p| {
        if *call == Call::ReadExStyle(p) {
            reads += 1;
            return reads == 3;
        }
        false
    });
}

/// **A retry reaches the targets of the failed call**: W^ with its own level owns P, which winit
/// did not create and which inherits; W set normal with P's demotion made to fail leaves P topmost
/// over an ordinary W, where it reads as independently topmost; an equal request then demotes P,
/// from the classification the failed call stored. Plant: the classification derived again on retry
/// (red: P left topmost).
#[test]
fn level_a_retry_keeps_the_failed_call_s_classification() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let p = ts::raw_window(w.hwnd(), 0);
        assert!(ts::topmost(p), "gate: P inherits");
        let ph = id(p);
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == ph && after == HWND_NOTOPMOST as isize)
        });
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(ph)));
        assert_bands(&[("W", w.hwnd(), false), ("P", p, true)]);

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("P", p, false)]);
    });
}

/// **The classification serves a call on another window** (the four-window fixture, in the level
/// path's form): W^ with its own level owns Y (a winit window that inherits), which owns X (a
/// window winit did not create, inheriting). W set normal with X's demotion made to fail leaves X
/// topmost over an ordinary Y, where it reads as independently topmost; Y's equal request, whose
/// family holds X, demotes X from the classification W's call made. Y's call ends clean, but W's
/// repair is still outstanding, so the classification stays; W's next call clears W's repair state
/// and drops it. Plant: the classification kept under the window whose call made it (red: X left
/// topmost by Y's call).
#[test]
fn level_a_classification_serves_a_call_on_another_window() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let y = window(fx, w.hwnd(), WindowLevel::Normal);
        let x = ts::raw_window(y.hwnd(), 0);
        assert_bands(&[("Y", y.hwnd(), true), ("X", x, true)]);
        let xh = id(x);
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == xh && after == HWND_NOTOPMOST as isize)
        });
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(xh)), "gate");
        assert_bands(&[("W", w.hwnd(), false), ("Y", y.hwnd(), false), ("X", x, true)]);
        assert_eq!(table(fx).own_top(x), Some(false), "gate: X classified as inheriting");

        y.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(!ts::topmost(x), "X demoted by Y's call");
        assert!(!y.state().owner_repair && w.state().owner_repair);
        assert_eq!(table(fx).own_top(x), Some(false), "kept: W's repair is outstanding");

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(!w.state().owner_repair);
        assert_eq!(table(fx).own_top(x), None, "dropped by W's clean call");
        assert!(table(fx).watched().is_empty());
    });
}

/// **A descendant's success does not end an ancestor's classification**: W, ordinary, owns Y (a
/// winit window, ordinary), which owns X (a window winit did not create, topmost on its own). W set
/// always on top fails after W and Y are promoted, at Y's placement, so X is classified as topmost
/// on its own while Y is still ordinary. Y's equal request knits X and ends clean, but keeps X's
/// classification for W's repair; W set normal then demotes W and Y and leaves X topmost, and its
/// clean end drops the classification. Plant: a classification dropped by a descendant's clean call
/// while an ancestor's repair is outstanding (red: X demoted, read as inheriting from a topmost Y).
#[test]
fn level_a_descendant_s_success_keeps_an_ancestor_s_classification() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let y = window(fx, w.hwnd(), WindowLevel::Normal);
        let x = ts::raw_window(y.hwnd(), WS_EX_TOPMOST);
        w.set_visible(true);
        y.set_visible(true);
        ts::show(x);
        assert_bands(&[("W", w.hwnd(), false), ("Y", y.hwnd(), false), ("X", x, true)]);
        let (wh, yh) = (id(w.hwnd()), id(y.hwnd()));
        trace::start();
        trace::fail_when(move |call| places(call, yh, wh));
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(yh, wh)), "gate");
        assert_bands(&[("W", w.hwnd(), true), ("Y", y.hwnd(), true), ("X", x, true)]);
        assert_eq!(table(fx).own_top(x), Some(true), "gate: X classified as topmost on its own");

        y.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied, "Y's call ends clean");
        assert!(!y.state().owner_repair && w.state().owner_repair);
        assert_eq!(table(fx).own_top(x), Some(true), "kept for W's repair");

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("Y", y.hwnd(), false), ("X", x, true)]);
        assert_eq!(table(fx).own_top(x), None, "dropped by W's clean call");
    });
}

/// **A read-back mismatch leaves every pair owed**, as a failed write does: W owns P, which owns
/// Q, neither created by winit; W set always on top with P's read-back made to fail returns `Os`,
/// with (P, W) and (Q, P) owed though both were placed; the same level again converges and drops
/// them. Plant: a mismatch that owes nothing (red: no entries).
#[test]
fn level_a_read_back_mismatch_owes_every_pair() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = ts::raw_window(p, 0);
        w.set_visible(true);
        ts::show(p);
        ts::show(q);
        let (wh, ph, qh) = (id(w.hwnd()), id(p), id(q));
        // P's reads in the call: before the writes, after its band call, and in the read-back.
        let mut reads = 0;
        trace::start();
        trace::fail_when(move |call| {
            if *call == Call::ReadExStyle(ph) {
                reads += 1;
                return reads == 3;
            }
            false
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::ReadBack(ph)));
        assert!(w.state().owner_repair);
        assert_eq!(owed_of(fx, p), [(ph, wh)]);
        assert_eq!(owed_of(fx, q), [(qh, ph)]);

        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(table(fx).edges().is_empty() && table(fx).watched().is_empty());
        assert!(ts::knit_above(p, w.hwnd()) && ts::knit_above(q, p));
    });
}

/// What [`destroy_at_changed`] does inside its window's first `WM_WINDOWPOSCHANGED`.
struct Destruction {
    /// A window re-owned first, and its new owner.
    reown: Option<(HWND, HWND)>,
    /// The re-owned window is then put directly below its new owner.
    below: bool,
    /// The window destroyed, if any.
    victim: HWND,
}

/// A window procedure of the application's, as a subclass, that re-owns a window and destroys
/// another ([`Destruction`]) inside its window's first `WM_WINDOWPOSCHANGED`, then removes
/// itself.
unsafe extern "system" fn destroy_at_changed(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        let destruction = unsafe { &*(data as *const Destruction) };
        unsafe { RemoveWindowSubclass(hwnd, Some(destroy_at_changed), id) };
        if let Some((x, owner)) = destruction.reown {
            unsafe { util::set_window_long(x, GWLP_HWNDPARENT, owner as isize) };
            if destruction.below {
                unsafe { SetWindowPos(x, owner, 0, 0, 0, 0, NOZ) };
            }
        }
        if !destruction.victim.is_null() {
            ts::destroy(destruction.victim);
        }
    }
    result
}

/// Sets W always on top with [`destroy_at_changed`] on W, which acts inside W's band call, the
/// call's first write: the call's record.
fn promote_destroying(w: &Window, destruction: &Destruction) -> Vec<Record> {
    let data = destruction as *const Destruction as usize;
    unsafe { SetWindowSubclass(w.hwnd(), Some(destroy_at_changed), 1, data) };
    trace::start();
    w.set_window_level(WindowLevel::AlwaysOnTop);
    trace::take()
}

/// **A member destroyed during the call fails it**: W owns P and Q, neither created by winit; a
/// window procedure of the application's on W destroys Q inside W's band call, the call's first
/// write. W set always on top: Q is dropped from the call before its own writes and gets no entry;
/// the call finishes its other writes (P promoted) and returns `Os` naming Q, with the repair state
/// set and every pair owed; the next call converges. Plants: the call's members not told of a
/// destruction (red: Q written to); a call that lost a member returning `Ok` (red: the outcome).
#[test]
fn level_a_member_destroyed_during_the_call_fails_it() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = ts::raw_window(w.hwnd(), 0);
        w.set_visible(true);
        ts::show(p);
        ts::show(q);
        let (wh, ph, qh) = (id(w.hwnd()), id(p), id(q));
        let records = promote_destroying(&w, &Destruction { reown: None, below: false, victim: q });
        assert!(unsafe { IsWindow(q) } == 0, "gate: Q destroyed during the call");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Destroyed(qh))]);
        assert!(!positions(&records).iter().any(|&(h, ..)| h == qh), "Q never written to");
        assert!(owed_of(fx, q).is_empty() && !table(fx).watched().contains(&qh), "no entry");
        assert!(ts::topmost(p), "the other writes made");
        assert!(w.state().owner_repair, "the repair state set");
        assert_eq!(owed_of(fx, p), [(ph, wh)], "every pair owed");

        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(p, w.hwnd()) && table(fx).edges().is_empty());
        assert!(!w.state().owner_repair);
    });
}

/// **The members below a destroyed member go with it, keeping their classifications**: W owns P,
/// which owns the thread's default IME window; a window procedure of the application's on W
/// destroys P inside W's band call, before P's turn. The IME window survives P and is given to W,
/// but the call's targets for it no longer hold: no write of the call names it, and the call
/// returns `Os` naming P, with the IME window's current edge, above W, owed: its new owner came
/// from no activation of the call's. The classification the call stored for it before its first
/// write stays, and the next call on W knits the IME window above W, in W's band. Plants: only
/// the destroyed window dropped (red: the IME window written to); a survivor's classification
/// removed with the dropped subtree (red: no classification); a call that lost a member returning
/// `Ok` (red: the outcome).
#[test]
fn level_the_members_below_a_destroyed_member_go_with_it() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let p = ts::raw_window(w.hwnd(), 0);
        unsafe {
            ShowWindow(p, SW_SHOW);
            SetActiveWindow(p);
        }
        let ime = unsafe { ImmGetDefaultIMEWnd(p) };
        assert_eq!(ts::owner(ime), p, "gate: P owns the default IME window");
        let records = promote_destroying(&w, &Destruction { reown: None, below: false, victim: p });
        assert!(unsafe { IsWindow(p) } == 0, "gate: P destroyed during the call");
        assert!(unsafe { IsWindow(ime) } != 0, "gate: the IME window survives it");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Destroyed(id(p)))]);
        let named = |&(h, after, _): &(isize, isize, u32)| h == id(ime) || after == id(ime);
        assert!(!positions(&records).iter().any(named), "no write names the IME window");
        assert_eq!(table(fx).own_top(ime), Some(false), "its classification stays");
        assert_eq!(ts::owner(ime), w.hwnd(), "gate: the IME window given to W");
        let (imeh, wh) = (id(ime), id(w.hwnd()));
        assert_eq!(owed_of(fx, ime), [(imeh, wh)], "its current edge owed");

        w.set_window_level(WindowLevel::AlwaysOnTop);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        assert!(ts::topmost(ime), "in W's band after the next call on W");
        assert!(order_calls(&records).contains(&(imeh, wh, NOZ)), "and knit above W");
    });
}

/// **A window re-owned away from a member that is then destroyed** (the call in progress): W owns
/// P, which owns X, neither created by winit; a window procedure of the application's on W re-owns
/// X to W, then destroys P, inside W's call: in W's promotion, and, all ordinary, in a call that
/// knits an owed (P, W). X, below P in the call's family, gets no write, and the call returns `Os`
/// naming P with X's current edge, (X, W), owed; the next call on W makes it, X under W. Plants:
/// only the destroyed window dropped (red: X written to from the call's stale family); a survivor
/// whose current edge is not owed (red: X not knit above W in the ordinary case).
#[test]
fn level_a_window_re_owned_before_its_owner_s_destruction_is_knit_next() {
    ts::run(|fx| {
        for promote in [true, false] {
            let case = if promote { "a promotion" } else { "all ordinary" };
            let w = window(fx, NONE, WindowLevel::Normal);
            let p = ts::raw_window(w.hwnd(), 0);
            let x = ts::raw_window(p, 0);
            w.set_visible(true);
            ts::show(p);
            ts::show(x);
            let below = ts::raw_window(NONE, 0);
            ts::show(below);
            unsafe { SetWindowPos(below, w.hwnd(), 0, 0, 0, 0, NOZ) };
            let destruction = Destruction { reown: Some((x, w.hwnd())), below: false, victim: p };
            let data = &destruction as *const Destruction as usize;
            unsafe { SetWindowSubclass(w.hwnd(), Some(destroy_at_changed), 1, data) };
            trace::start();
            let level = if promote { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
            if !promote {
                owe(fx, p, w.hwnd());
            }
            w.set_window_level(level);
            let records = trace::take();
            assert!(unsafe { IsWindow(p) } == 0 && ts::owner(x) == w.hwnd(), "{case}: gate");
            let destroyed = Outcome::Failed(Failure::Destroyed(id(p)));
            assert_eq!(outcomes(&records), [destroyed], "{case}");
            let x_written = positions(&records).iter().any(|&(h, ..)| h == id(x));
            assert!(!x_written, "{case}: X never written to");
            assert_eq!(owed_of(fx, x), [(id(x), id(w.hwnd()))], "{case}: X's current edge owed");

            // X below W, as a procedure can leave it.
            unsafe { SetWindowPos(x, below, 0, 0, 0, 0, NOZ) };
            w.set_window_level(level);
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Applied], "{case}");
            assert_eq!(ts::topmost(x), promote, "{case}: X in W's band");
            assert!(ts::knit_above(x, w.hwnd()), "{case}: X knit above W");
            assert!(owed_of(fx, x).is_empty(), "{case}");
            drop(w);
            ts::destroy(x);
            ts::destroy(below);
        }
    });
}

/// **A failed call owes the current edges**: W owns P, which owns X, all ordinary, P and X made by
/// the application; (P, W) owed. Inside the call's placement of P a window procedure on P re-owns X
/// to W and puts it below W, and the placement's second half is made to fail. The call owes each
/// member's edge above the owner it has at the end, (X, W) among them, not the pair it planned, (X,
/// P); the next call places X above W. Plant: the planned pairs owed instead of the current edges
/// (red: X left below W).
#[test]
fn level_a_failed_call_owes_the_current_edges() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let x = ts::raw_window(p, 0);
        w.set_visible(true);
        ts::show(p);
        ts::show(x);
        owe(fx, p, w.hwnd());
        let destruction = Destruction { reown: Some((x, w.hwnd())), below: true, victim: NONE };
        let data = &destruction as *const Destruction as usize;
        unsafe { SetWindowSubclass(p, Some(destroy_at_changed), 1, data) };
        let (wh, ph, xh) = (id(w.hwnd()), id(p), id(x));
        trace::start();
        trace::fail_when(move |call| places(call, wh, ph));
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(ph, wh)), "gate");
        assert!(ts::owner(x) == w.hwnd() && ts::above(w.hwnd(), x), "gate: X re-owned below W");
        assert_eq!(owed_of(fx, x), [(xh, wh)], "X's current edge owed");
        assert_eq!(owed_of(fx, p), [(ph, wh)]);

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::above(x, w.hwnd()), "X placed above W");
        assert!(table(fx).edges().is_empty());
    });
}

/// **The read-back reads the members' owners**: W owns A and B, A owns X, all ordinary, A, B and X
/// made by the application; (A, W) owed. Inside the call's placement of A a window procedure on A
/// re-owns X to B and puts it below B, and every write succeeds. The read-back finds X's owner
/// changed: `Os` naming X, the repair state set, and the current edges owed, (X, B) among them; the
/// next call knits X above B. Plant: the members' owners not read back (red: `Ok`, X left below B).
#[test]
fn level_the_read_back_reads_the_members_owners() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let a = ts::raw_window(w.hwnd(), 0);
        let b = ts::raw_window(w.hwnd(), 0);
        let x = ts::raw_window(a, 0);
        w.set_visible(true);
        for window in [a, b, x] {
            ts::show(window);
        }
        owe(fx, a, w.hwnd());
        let destruction = Destruction { reown: Some((x, b)), below: true, victim: NONE };
        let data = &destruction as *const Destruction as usize;
        unsafe { SetWindowSubclass(a, Some(destroy_at_changed), 1, data) };
        trace::start();
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Failed(Failure::Owner(id(x))), "the read-back catches it");
        assert!(ts::owner(x) == b && ts::above(b, x), "gate: X re-owned below B");
        assert!(w.state().owner_repair, "the repair state set");
        assert_eq!(owed_of(fx, x), [(id(x), id(b))], "X's current edge owed");

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(x, b), "X knit above B");
        assert!(!w.state().owner_repair);
    });
}

/// **A classification outlives the window whose call made it**: W^ with its own level owns X, a
/// window the application made, which inherits. W set normal with X's demotion made to fail
/// classifies X as inheriting, and leaves X topmost. The application re-owns X to W2, an ordinary
/// window, and W is destroyed; W2's call takes X's stored classification and demotes it, where a
/// live reading would find X independently topmost. Plant: a classification dropped with the window
/// whose call made it (red: X left topmost).
#[test]
fn level_a_classification_outlives_the_window_whose_call_made_it() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let x = ts::raw_window(w.hwnd(), 0);
        let w2 = window(fx, NONE, WindowLevel::Normal);
        assert!(ts::topmost(x), "gate: X inherits");
        let xh = id(x);
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == xh && after == HWND_NOTOPMOST as isize)
        });
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(xh)), "gate");
        assert_eq!(table(fx).own_top(x), Some(false), "gate: X classified as inheriting");

        unsafe { util::set_window_long(x, GWLP_HWNDPARENT, w2.hwnd() as isize) };
        let wh = w.hwnd();
        drop(w);
        assert!(ts::pump_until(|| unsafe { IsWindow(wh) } == 0, Duration::from_secs(5)));
        assert_eq!(table(fx).own_top(x), Some(false), "the classification outlives W");
        assert!(ts::topmost(x) && !ts::topmost(w2.hwnd()), "gate: X topmost over W2");

        w2.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(!ts::topmost(x), "W2's call demotes X from its classification");
        assert_eq!(table(fx).own_top(x), None, "dropped by W2's clean call");
    });
}

/// **A subclass that cannot be installed fails the call before any write**: W owns P, Q and R,
/// none created by winit, P already watched for an owed edge. W set always on top with the second
/// new installation made to fail returns `Os` naming that window, writes nothing and sets no
/// repair state; the subclass this call installed first is taken off, and P's older one stays.
/// The same level again applies. Plants: the installation after the first write (red: a write);
/// the call's new subclasses kept (red: the first one still on).
#[test]
fn level_a_failed_subclass_installation_fails_the_call_before_any_write() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = ts::raw_window(w.hwnd(), 0);
        let r = ts::raw_window(w.hwnd(), 0);
        owe(fx, p, w.hwnd());
        assert!(is_watched(p), "gate: P watched");
        let tried = Arc::new(Mutex::new(Vec::new()));
        let attempts = tried.clone();
        trace::start();
        trace::fail_when(move |call| match *call {
            Call::SetWindowSubclass(hwnd) => {
                let mut attempts = attempts.lock().unwrap();
                attempts.push(hwnd);
                attempts.len() == 2
            },
            _ => false,
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        let records = trace::take();
        let tried = tried.lock().unwrap().clone();
        assert_eq!(tried.len(), 2, "gate: two installations tried, then none: {tried:x?}");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Subclass(tried[1]))]);
        assert!(order_calls(&records).is_empty(), "no write");
        assert!(!w.state().owner_repair, "no repair state");
        assert!(!is_watched(tried[0] as HWND), "the call's first subclass taken off");
        assert!(is_watched(p) && owed_of(fx, p).len() == 1, "P's older subclass stays");

        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(q) && ts::topmost(r));
    });
}

/// **Identity, by destruction**: an owed edge naming a window winit did not create puts the
/// subclass on it; the window's destruction drops the edge, so a new window of the same thread and
/// class finds no entry and owes nothing. An edge that is made drops the subclass with it. Plants:
/// the subclass not installed (red: the edge outlives the window); the subclass kept after the
/// last entry goes.
#[test]
fn level_an_entry_never_outlives_the_window_it_names() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        owe(fx, p, w.hwnd());
        assert_eq!(owed_of(fx, p), [(id(p), id(w.hwnd()))], "gate: owed");
        assert!(is_watched(p), "a window winit did not create carries the subclass");

        ts::destroy(p);
        assert!(owed_of(fx, p).is_empty(), "dropped at the window's destruction");
        assert!(table(fx).watched().is_empty());
        let q = ts::raw_window(w.hwnd(), 0);
        trace::start();
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Unchanged], "the new window owes nothing");
        assert!(positions(&records).is_empty(), "{:?}", positions(&records));

        // An edge made drops its entry, and the subclass goes with its last entry.
        owe(fx, q, w.hwnd());
        assert!(is_watched(q), "gate: watched");
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        assert!(order_calls(&records).contains(&(id(q), id(w.hwnd()), NOZ)), "the edge made");
        assert!(owed_of(fx, q).is_empty() && !is_watched(q), "made, so dropped, unwatched");
    });
}

/// **The table lives as long as the event loop**: a failed call in one run of the event loop
/// (`run_app_on_demand`) leaves (P, W) owed; the entry is there in the next run, whose call on W
/// knits P above W and drops it. Plant: the table reset at a run's end (red: no entry in the second
/// run, and no placement).
#[test]
fn level_owed_work_survives_from_one_run_to_the_next() {
    let shared: Rc<RefCell<Option<(Window, HWND)>>> = Rc::default();
    let first = shared.clone();
    let second = shared;
    ts::runs(vec![
        Box::new(move |fx| {
            let w = window(fx, NONE, WindowLevel::Normal);
            let p = ts::raw_window(w.hwnd(), 0);
            w.set_visible(true);
            ts::show(p);
            let (wh, ph) = (id(w.hwnd()), id(p));
            trace::start();
            trace::fail_when(move |call| places(call, ph, wh));
            w.set_window_level(WindowLevel::AlwaysOnTop);
            trace::heal();
            assert_eq!(outcome(), Outcome::Failed(Failure::Place(ph, wh)), "gate");
            assert_eq!(owed_of(fx, p), [(ph, wh)], "gate: owed");
            *first.borrow_mut() = Some((w, p));
        }),
        Box::new(move |fx| {
            let (w, p) = second.borrow_mut().take().unwrap();
            let (wh, ph) = (id(w.hwnd()), id(p));
            assert_eq!(owed_of(fx, p), [(ph, wh)], "the entry outlives the first run");
            w.set_window_level(WindowLevel::AlwaysOnTop);
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Applied]);
            assert!(order_calls(&records).contains(&(ph, wh, NOZ)), "P knit above W");
            assert!(owed_of(fx, p).is_empty() && ts::knit_above(p, w.hwnd()));
        }),
    ]);
}

/// What [`xthread_a_level_request_after_the_event_loop_is_dropped_makes_no_level_call`] keeps
/// across the event loop's drop.
struct AfterDrop {
    owner: Window,
    w: Window,
    child: Window,
    /// A hidden unowned top-level window.
    lone: Window,
    /// A window in borderless fullscreen.
    fs: Window,
    ft: ForeignThread,
    worker: HWND,
}

/// **After the event loop is dropped, a top-level window gets no level call**: W, owned by a
/// topmost window and owning a paused second thread's window, outlives its event loop. A level
/// request on W records the level and makes no level call: no write, no subclass, the owner's band
/// unchanged, and nothing waits. A hidden unowned top-level window given always on bottom then and
/// shown is shown, with no bottom call: no bottom step runs after the drop. An equal
/// `set_fullscreen` from another thread runs and posts nothing. A child window keeps its single
/// call. Plants: the single call made for a top-level window after the drop (red: a write,
/// today's group call, which waits); the bottom step at a show after the drop (red: a bottom
/// call); an equal `set_fullscreen` that posts after the drop (red: winit's assertion on the
/// failed post).
#[test]
fn xthread_a_level_request_after_the_event_loop_is_dropped_makes_no_level_call() {
    let shared: Rc<RefCell<Option<AfterDrop>>> = Rc::default();
    let made = shared.clone();
    let made_fixture: ts::FixtureFn = Box::new(move |fx| {
        let owner = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let w = window(fx, owner.hwnd(), WindowLevel::Normal);
        owner.set_visible(true);
        w.set_visible(true);
        let handle =
            rwh_06::Win32WindowHandle::new(std::num::NonZeroIsize::new(w.hwnd() as isize).unwrap());
        let attributes = unsafe {
            ts::attributes(NONE).with_parent_window(Some(rwh_06::RawWindowHandle::Win32(handle)))
        };
        let child = fx.window(attributes);
        let ft = ForeignThread::new(fx.desktop);
        let worker = ft.window(w.hwnd(), 0);
        ft.show(worker);
        let lone = window(fx, NONE, WindowLevel::Normal);
        let fs = window(fx, NONE, WindowLevel::Normal);
        fs.set_fullscreen(Some(Fullscreen::Borderless(None)));
        *made.borrow_mut() = Some(AfterDrop { owner, w, child, lone, fs, ft, worker });
    });
    ts::runs_then(vec![made_fixture], move || {
        let _watchdog = ts::Watchdog::new("xthread after the drop", Duration::from_secs(20));
        let after_drop = shared.borrow_mut().take().unwrap();
        let AfterDrop { owner, w, child, lone, fs, ft, worker } = after_drop;
        assert!(ts::topmost(owner.hwnd()) && ts::topmost(w.hwnd()), "gate: W inherits");
        let paused = ft.pause();
        trace::start();
        assert_no_wait("the level request", || w.set_window_level(WindowLevel::AlwaysOnBottom));
        let records = trace::take();
        let level_call = records.iter().any(|record| record.call == Call::Mark("reconcile"));
        assert!(!level_call, "no level call after the drop");
        let subclass =
            records.iter().any(|record| matches!(record.call, Call::SetWindowSubclass(_)));
        assert!(!subclass, "no subclass after the drop");
        let writes = order_calls(&records);
        assert!(writes.is_empty(), "no z-order write: {writes:?}");
        assert!(w.state().window_flags.contains(WindowFlags::ALWAYS_ON_BOTTOM), "recorded");
        assert!(ts::topmost(owner.hwnd()), "the owner's band unchanged");
        drop(paused);

        child.set_window_level(WindowLevel::AlwaysOnTop);
        let single = (id(child.hwnd()), HWND_TOPMOST as isize, SINGLE_CALL);
        assert_eq!(order_calls(&trace::take()), [single], "the child's single call");
        lone.set_window_level(WindowLevel::AlwaysOnBottom);
        lone.set_visible(true);
        let records = trace::take();
        assert!(shows(&records) > 0, "the lone window shown");
        assert_eq!(bottom_calls(&records, lone.hwnd()), 0, "no bottom call after the drop");
        // An equal set_fullscreen from another thread runs and posts nothing: the loop's message
        // window is gone, and a post to it would fail.
        let equal = std::thread::scope(|scope| {
            scope.spawn(|| fs.set_fullscreen(Some(Fullscreen::Borderless(None)))).join()
        });
        assert!(equal.is_ok(), "an equal set_fullscreen from another thread posts nothing");
        ft.destroy(worker);
        drop((child, w, owner, lone, fs));
    });
}

/// **A failed level call owes the root edge, unmarked**: R owns W with an unrelated window X
/// between them. A level call on R made to fail at its first band write leaves every pair of its
/// family owed, (W, R) among them, unmarked: it stands for no owner change. R's next equal call
/// knits it. A level call on W that fails owes W's own edge above its owner the same way, and R's
/// next call makes it. Plants: W's own edge not owed by a failed call (red: no (W, R) entry); a
/// level call that marks an edge (red: marked).
#[test]
fn level_a_failed_level_call_owes_the_root_edge_unmarked() {
    ts::run(|fx| {
        let r = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, r.hwnd(), WindowLevel::Normal);
        let x = ts::raw_window(NONE, 0);
        r.set_visible(true);
        w.set_visible(true);
        ts::show(x);
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        unsafe {
            SetWindowPos(x, HWND_TOP, 0, 0, 0, 0, flags);
            SetWindowPos(w.hwnd(), HWND_TOP, 0, 0, 0, 0, NOZ);
        }
        let order = ts::labelled_order(&[("R", r.hwnd()), ("W", w.hwnd()), ("X", x)]);
        assert!(ts::above(w.hwnd(), x) && ts::above(x, r.hwnd()), "gate: X between: {order}");
        let rh = id(r.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == rh && after == HWND_TOPMOST as isize)
        });
        r.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(rh)), "gate");
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(false), "(W, R) owed, unmarked");
        r.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(w.hwnd(), r.hwnd()) && table(fx).edges().is_empty(), "knit");

        // W's own edge, from a failed level call on W: W (topmost, inheriting) owns P, made
        // ordinary, whose promotion fails.
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        unsafe { SetWindowPos(p, HWND_NOTOPMOST, 0, 0, 0, 0, NOZ) };
        let ph = id(p);
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == ph && after == HWND_TOPMOST as isize)
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(ph)), "gate");
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(false), "W's own edge, unmarked");
        r.set_window_level(WindowLevel::AlwaysOnTop);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        let (wh, rh) = (id(w.hwnd()), id(r.hwnd()));
        assert!(order_calls(&records).contains(&(wh, rh, NOZ)), "R's call makes W's own edge");
        assert!(table(fx).edges().is_empty());
    });
}

/// **A clean call's own classification goes at its end**: W's failed promotion, whose family never
/// held X, leaves W's repair state set. X, a window the application made, comes to be owned by Y,
/// an ordinary winit window W owns, with (X, Y) owed. Y's equal request classifies X live, knits it
/// and ends clean: the classification it stored has no claim and goes. X then becomes topmost on
/// its own, and Y's next equal request leaves it so. Plant: a clean call's own classification kept
/// (red: X's own topmost request undone).
#[test]
fn level_a_clean_call_s_own_classification_goes_at_its_end() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let y = window(fx, w.hwnd(), WindowLevel::Normal);
        w.set_visible(true);
        y.set_visible(true);
        let wh = id(w.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == wh && after == HWND_TOPMOST as isize)
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(wh)), "gate");
        assert!(w.state().owner_repair && !ts::topmost(y.hwnd()), "gate");

        let x = ts::raw_window(y.hwnd(), 0);
        ts::show(x);
        owe(fx, x, y.hwnd());
        y.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(w.state().owner_repair, "gate: W's repair outstanding");
        assert_eq!(table(fx).own_top(x), None, "the call's own classification gone");

        unsafe { SetWindowPos(x, HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives Y's next call");
    });
}

/// **A claim stands only for a repair that used the classification**: W's failed call leaves W's
/// repair state set before Y joins W's family. Y's failed promotion stores X's classification (X
/// inherits) and claims it. The application re-owns Y to W; Y's call then demotes Y and ends clean,
/// removing Y's claim, and the classification goes, though W's unrelated repair is outstanding. X
/// becomes topmost on its own, and Y's next equal call leaves it so. Plant: a claim for an ancestor
/// that never used the classification (red: X demoted).
#[test]
fn level_a_claim_stands_only_for_a_repair_that_used_the_classification() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let wh = id(w.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == wh && after == HWND_TOPMOST as isize)
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(wh)), "gate");

        let y = window(fx, NONE, WindowLevel::Normal);
        let x = ts::raw_window(y.hwnd(), 0);
        y.set_visible(true);
        ts::show(x);
        let xh = id(x);
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == xh && after == HWND_TOPMOST as isize)
        });
        y.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(xh)), "gate");
        assert_eq!(table(fx).claims(x), Some(vec![id(y.hwnd())]), "Y's failed call claims it");

        unsafe { util::set_window_long(y.hwnd(), GWLP_HWNDPARENT, w.hwnd() as isize) };
        y.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(w.state().owner_repair, "gate: W's unrelated repair outstanding");
        assert_eq!(table(fx).own_top(x), None, "no claim left: the classification goes");

        unsafe { SetWindowPos(x, HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives Y's next call");
    });
}

/// **A survivor keeps its classification**: W2, topmost, owns P, ordinary (a window the application
/// made), which owns X, topmost on its own. During a writing call on W2 a procedure re-owns X to W2
/// and destroys P; the call fails naming P and claims X's classification, stored at its no-op gate,
/// or, in a second run, by an earlier failed call. W2 is then demoted by its next call, and X stays
/// topmost from its classification, where a live reading would find it inheriting; that clean call
/// leaves the classification no claim, and it goes. Plant: a survivor's classification removed with
/// the dropped subtree (red: X demoted with W2).
#[test]
fn level_a_survivor_keeps_its_classification() {
    ts::run(|fx| {
        for earlier_failure in [false, true] {
            let case = format!("stored by an earlier failed call: {earlier_failure}");
            let w2 = window(fx, NONE, WindowLevel::AlwaysOnTop);
            w2.set_visible(true);
            let p = ts::raw_window(w2.hwnd(), 0);
            ts::show(p);
            unsafe { SetWindowPos(p, HWND_NOTOPMOST, 0, 0, 0, 0, NOZ) };
            let x = ts::raw_window(p, WS_EX_TOPMOST);
            ts::show(x);
            assert!(!ts::topmost(p) && ts::topmost(x), "{case}: gate");
            let ph = id(p);
            trace::start();
            if earlier_failure {
                trace::fail_when(move |call| {
                    matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                        if hwnd == ph && after == HWND_TOPMOST as isize)
                });
                w2.set_window_level(WindowLevel::AlwaysOnTop);
                trace::heal();
                assert_eq!(outcome(), Outcome::Failed(Failure::Band(ph)), "{case}: gate");
                assert_eq!(table(fx).own_top(x), Some(true), "{case}: gate: stored");
            }

            let destruction = Destruction { reown: Some((x, w2.hwnd())), below: false, victim: p };
            let data = &destruction as *const Destruction as usize;
            unsafe { SetWindowSubclass(w2.hwnd(), Some(destroy_at_changed), 1, data) };
            w2.set_window_level(WindowLevel::AlwaysOnTop);
            let failed = Outcome::Failed(Failure::Destroyed(ph));
            assert_eq!(outcome(), failed, "{case}: gate: P destroyed during the call");
            assert_eq!(ts::owner(x), w2.hwnd(), "{case}: gate: X re-owned to W2");
            assert_eq!(table(fx).own_top(x), Some(true), "{case}: X's classification stays");
            assert_eq!(table(fx).claims(x), Some(vec![id(w2.hwnd())]), "{case}: claimed");

            w2.set_window_level(WindowLevel::Normal);
            assert_eq!(outcome(), Outcome::Applied, "{case}");
            assert!(!ts::topmost(w2.hwnd()) && ts::topmost(x), "{case}: X stays topmost");
            assert_eq!(table(fx).own_top(x), None, "{case}: then no claim, and it goes");
            drop(w2);
            ts::destroy(x);
        }
    });
}

/// W^, with its own level, owning X, a window the application made that inherits; W set normal
/// with X's demotion made to fail, so X stays topmost and its classification (inheriting) is
/// claimed by W.
fn failed_demotion_under(
    fx: &Fixture<'_>,
    owner_of_x: impl FnOnce(&Window) -> HWND,
) -> (Window, HWND) {
    let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
    let x = ts::raw_window(owner_of_x(&w), 0);
    assert!(ts::topmost(x), "gate: X inherits");
    let xh = id(x);
    trace::start();
    trace::fail_when(move |call| {
        matches!(*call, Call::SetWindowPos { hwnd, after, .. }
            if hwnd == xh && after == HWND_NOTOPMOST as isize)
    });
    w.set_window_level(WindowLevel::Normal);
    trace::heal();
    assert_eq!(outcome(), Outcome::Failed(Failure::Band(xh)), "gate");
    assert_eq!(table(fx).claims(x), Some(vec![id(w.hwnd())]), "gate: W claims X's classification");
    (w, x)
}

/// **A claimant's own clean call that no longer covers the window releases nothing on it**: after
/// W's failed demotion of X, the application re-owns X to W2, an ordinary window. W's next call
/// ends clean without using X's classification, which turns W's claim on it orphaned; W2's call
/// uses it, demotes X, and releases W's claim, live or orphaned, as X has left W's family. X ends
/// ordinary under W2, whether W's call comes before W2's first call or after it. Plant: a clean
/// call releasing its own window's claims on every classification (red: X left topmost under W2
/// when W's call comes first).
#[test]
fn level_a_claimant_s_clean_call_releases_nothing_it_did_not_use() {
    ts::run(|fx| {
        for w_first in [true, false] {
            let case = format!("W's call first: {w_first}");
            let (w, x) = failed_demotion_under(fx, |w| w.hwnd());
            let w2 = window(fx, NONE, WindowLevel::Normal);
            unsafe { util::set_window_long(x, GWLP_HWNDPARENT, w2.hwnd() as isize) };
            if w_first {
                w.set_window_level(WindowLevel::Normal);
                assert_eq!(outcome(), Outcome::Applied, "{case}: W's call ends clean");
                assert!(table(fx).orphaned(x) == Some(true), "{case}: W's claim orphaned");
            }
            w2.set_window_level(WindowLevel::Normal);
            assert_eq!(outcome(), Outcome::Applied, "{case}");
            assert!(!ts::topmost(x), "{case}: X demoted under W2 from its classification");
            assert_eq!(table(fx).own_top(x), None, "{case}: W's claim released, and it goes");
            if !w_first {
                w.set_window_level(WindowLevel::Normal);
                assert_eq!(outcome(), Outcome::Applied, "{case}");
                assert!(!ts::topmost(x), "{case}: X still ordinary");
            }
            drop((w, w2));
            ts::destroy(x);
        }
    });
}

/// **A claim is released when the window leaves the claimant's family**: W^ owns Y, a winit window
/// that inherits, which owns X, a window the application made that inherits; W's failed demotion
/// leaves X topmost and W's claim on its classification. The application takes Y out of W's family;
/// Y's call demotes X from the stored classification, ends clean, and releases W's claim. X then
/// becomes topmost on its own, and an equal call on Y leaves it so. Plant: a claim kept after the
/// window left the claimant's family (red: X demoted by Y's equal call).
#[test]
fn level_a_claim_is_released_when_the_window_leaves_the_claimant_s_family() {
    ts::run(|fx| {
        let y = Rc::new(RefCell::new(None));
        let made = y.clone();
        let (w, x) = failed_demotion_under(fx, move |w| {
            let y = window(fx, w.hwnd(), WindowLevel::Normal);
            let hwnd = y.hwnd();
            *made.borrow_mut() = Some(y);
            hwnd
        });
        let y = y.borrow_mut().take().unwrap();
        unsafe { util::set_window_long(y.hwnd(), GWLP_HWNDPARENT, 0) };
        y.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(!ts::topmost(x), "X demoted from its classification");
        assert_eq!(table(fx).own_top(x), None, "W's claim released, and it goes");

        unsafe { SetWindowPos(x, HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives Y's equal call");
        drop(w);
    });
}

/// What [`call_inside`] does inside its window's first `WM_WINDOWPOSCHANGED`: two level requests
/// on Y, and X's band after them.
struct Inside<'a> {
    y: &'a Window,
    x: HWND,
    x_topmost: Cell<Option<bool>>,
}

/// A window procedure of the application's, as a subclass, that makes the level requests of
/// [`Inside`] inside its window's first `WM_WINDOWPOSCHANGED`, then removes itself.
unsafe extern "system" fn call_inside(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe { RemoveWindowSubclass(hwnd, Some(call_inside), id) };
        let inside = unsafe { &*(data as *const Inside<'_>) };
        inside.y.set_window_level(WindowLevel::AlwaysOnTop);
        inside.y.set_window_level(WindowLevel::Normal);
        inside.x_topmost.set(Some(ts::topmost(inside.x)));
    }
    result
}

/// **A call holds the classifications it uses**: X, a window the application made, with a stored
/// independent topmost classification and only an orphaned claim (its claimant Z destroyed), is
/// owned by Y^, a winit window with its own top level, which W, ordinary, owns. During W's call,
/// which knits an owed (Q, W), Q an ordinary window the application made that W owns, a window
/// procedure on W makes an equal call on Y, which uses X's classification and releases the orphaned
/// claim, and then demotes Y. W's call holds the classification throughout, so the second call
/// still takes it, and X stays topmost after both. Plant: no hold for a call in progress (red: X
/// demoted by the second call, read as inheriting).
#[test]
fn level_a_call_holds_the_classifications_it_uses() {
    ts::run(|fx| {
        let z = window(fx, NONE, WindowLevel::Normal);
        let x = ts::raw_window(z.hwnd(), WS_EX_TOPMOST);
        let zh = id(z.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == zh && after == HWND_TOPMOST as isize)
        });
        z.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(zh)), "gate");
        assert_eq!(table(fx).own_top(x), Some(true), "gate: X classified topmost on its own");

        let w = window(fx, NONE, WindowLevel::Normal);
        let y = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        unsafe { util::set_window_long(x, GWLP_HWNDPARENT, y.hwnd() as isize) };
        drop(z);
        assert!(ts::pump_until(|| unsafe { IsWindow(zh as HWND) } == 0, Duration::from_secs(5)));
        assert_eq!(table(fx).claims(x), Some(Vec::new()), "gate: only an orphaned claim");

        let inside = Inside { y: &y, x, x_topmost: Cell::new(None) };
        let data = &inside as *const Inside<'_> as usize;
        unsafe { SetWindowSubclass(w.hwnd(), Some(call_inside), 1, data) };
        let q = ts::raw_window(w.hwnd(), 0);
        owe(fx, q, w.hwnd());
        w.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(!ts::topmost(w.hwnd()) && !ts::topmost(y.hwnd()), "gate: Y demoted under W");
        assert_eq!(inside.x_topmost.get(), Some(true), "X topmost after both calls on Y");
        assert!(ts::topmost(x), "and after W's call");
    });
}

/// **Windows' hand-over of the default IME window is not a failure**: M owns D, with the focus in
/// D, so that D owns the thread's default IME window, which owns X, a window the application made.
/// M entering exclusive fullscreen, and M leaving exclusive fullscreen for borderless with D always
/// on top: the change activates M after the level call's writes, and Windows gives the IME window
/// to M, the active window, and re-bands it with M (from topmost to ordinary in the second case)
/// before the read-back. X keeps the IME window as its owner but not its band: in the second case
/// it stays topmost. The read-back does not compare the IME window's owner, compares its band
/// against the band M gives it, and compares X's owner but not X's band. Each call ends with
/// nothing failed and the repair state clear, and an equal request writes nothing. Plants: the IME
/// window compared after Windows moved it (red: the call fails, with the repair state set); the
/// windows under the IME window band-compared after a hand-over (red: the second case fails naming
/// X).
#[test]
fn level_windows_hand_over_of_the_ime_window_is_not_a_failure() {
    ts::run(|fx| {
        for from_exclusive in [false, true] {
            let case = if from_exclusive { "exclusive to borderless" } else { "into exclusive" };
            let m = window(fx, NONE, WindowLevel::Normal);
            let level = if from_exclusive { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
            let d = window(fx, m.hwnd(), level);
            m.set_visible(true);
            d.set_visible(true);
            let exclusive = exclusive(m.hwnd());
            if from_exclusive {
                m.set_fullscreen(Some(exclusive.clone()));
            }
            unsafe { SetActiveWindow(d.hwnd()) };
            let ime = unsafe { ImmGetDefaultIMEWnd(d.hwnd()) };
            assert_eq!(ts::owner(ime), d.hwnd(), "{case}: gate: D owns the IME window");
            let x = ts::raw_window(ime, 0);
            if from_exclusive {
                assert!(ts::topmost(ime), "{case}: gate: the IME window topmost under D");
                assert!(ts::topmost(x), "{case}: gate: X topmost under it");
            }
            let target = if from_exclusive { Fullscreen::Borderless(None) } else { exclusive };
            trace::start();
            m.set_fullscreen(Some(target.clone()));
            let records = trace::take();
            assert_eq!(ts::owner(ime), m.hwnd(), "{case}: gate: Windows gave the IME window to M");
            let active = unsafe { GetActiveWindow() };
            assert_eq!(active, m.hwnd(), "{case}: gate: M the active window");
            assert_owned_by_ime(x, ime, case);
            if from_exclusive {
                assert!(!ts::topmost(ime), "{case}: gate: the IME window re-banded with M");
                assert!(ts::topmost(x), "{case}: gate: X still topmost");
            }
            assert_eq!(outcomes(&records), [Outcome::Applied], "{case}: nothing failed");
            assert!(!m.state().owner_repair, "{case}: the repair state clear");
            m.set_fullscreen(Some(target));
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Unchanged], "{case}: an equal request");
            assert!(order_calls(&records).is_empty(), "{case}: it writes nothing");
            m.set_fullscreen(None);
            ts::destroy(x);
            drop((d, m));
        }
    });
}

/// **A declined promotion keeps its classification**: X, a window the application made, topmost on
/// its own and classified so by Z's failed call, is re-owned to W^, made ordinary as a failure
/// leaves it, and given an ordinary window H of another thread. W's demotion declines X's promotion
/// over H and ends with its repair state clear: it adds no claim on X's classification and releases
/// none, so Z's claim keeps it. After H closes, the next equal call on W promotes X from it. Plant:
/// a declined promotion releasing claims (red: X ordinary after H closes).
#[test]
fn level_a_declined_promotion_keeps_its_classification() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let z = window(fx, NONE, WindowLevel::Normal);
        let x = ts::raw_window(z.hwnd(), WS_EX_TOPMOST);
        let zh = id(z.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == zh && after == HWND_TOPMOST as isize)
        });
        z.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(zh)), "gate");
        assert_eq!(table(fx).own_top(x), Some(true), "gate: X classified topmost on its own");

        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        unsafe { util::set_window_long(x, GWLP_HWNDPARENT, w.hwnd() as isize) };
        unsafe { SetWindowPos(x, HWND_NOTOPMOST, 0, 0, 0, 0, NOZ) };
        let h = ft.window(x, 0);
        assert!(!ts::topmost(x) && !ts::topmost(h), "gate: X and H ordinary");
        w.set_window_level(WindowLevel::Normal);
        assert!(matches!(outcome(), Outcome::Blocked(_)), "gate: X's promotion declined");
        assert!(!w.state().owner_repair, "the repair state clear");
        assert_eq!(table(fx).own_top(x), Some(true), "the classification kept");
        assert_eq!(table(fx).claims(x), Some(vec![zh]), "the failure's claim; W's call adds none");

        ft.destroy(h);
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(x), "X promoted from its classification");
        drop(z);
    });
}

/// **A finished claimant's claim is orphaned**: after W's failed demotion of X, the application
/// re-owns X to W2, an ordinary window. W's next call ends clean without using X's classification,
/// which turns W's claim on it orphaned. The application then attaches W2 under W, and W2's call
/// uses the classification, demotes X and releases the orphaned claim. X's later topmost request of
/// its own survives. Plant: a finished claimant's claim kept live (red: X demoted after the
/// attachment under W).
#[test]
fn level_a_finished_claimant_s_claim_is_orphaned() {
    ts::run(|fx| {
        let (w, x) = failed_demotion_under(fx, |w| w.hwnd());
        let w2 = window(fx, NONE, WindowLevel::Normal);
        unsafe { util::set_window_long(x, GWLP_HWNDPARENT, w2.hwnd() as isize) };
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied, "W's call ends clean");
        assert_eq!(table(fx).claims(x), Some(Vec::new()), "W's claim no longer live");
        assert_eq!(table(fx).orphaned(x), Some(true), "but orphaned");

        unsafe { util::set_window_long(w2.hwnd(), GWLP_HWNDPARENT, w.hwnd() as isize) };
        w2.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(!ts::topmost(x), "X demoted from its classification");
        assert_eq!(table(fx).own_top(x), None, "the orphaned claim released, and it goes");

        unsafe { SetWindowPos(x, HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        w2.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
    });
}

/// **A declining call adds no claim**: W owns Y, a winit window, which owns X, a window the
/// application made, which owns an ordinary window H of another thread. Y's `AlwaysOnTop` is
/// declined whole. W, topmost alone by the application, is demoted by its own level call, which
/// declines the promotions of Y and X, ends clean, and adds no claim on the classification it
/// stored for X, which goes. After H closes, an equal `AlwaysOnTop` on Y promotes Y and X, then
/// `Normal` on Y demotes both; the application makes X topmost on its own, and the next equal
/// `Normal` on Y leaves X topmost. Plant: a declined promotion adding a live claim (red: X's
/// classification kept after W's call).
#[test]
fn level_a_declining_call_adds_no_claim() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let y = window(fx, w.hwnd(), WindowLevel::Normal);
        let x = ts::raw_window(y.hwnd(), 0);
        let h = ft.window(x, 0);
        trace::start();
        y.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: Y's promotion declined");
        unsafe { SetWindowPos(w.hwnd(), HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        assert!(ts::topmost(w.hwnd()) && !ts::topmost(y.hwnd()), "gate: W topmost alone");

        w.set_window_level(WindowLevel::Normal);
        let declined = match outcome() {
            Outcome::Blocked(declined) => declined,
            other => panic!("gate: W's demotion runs over declined work: {other:?}"),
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
        unsafe { SetWindowPos(x, HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
    });
}

/// **A clean declining call orphans its own claim**: ordinary A owns W^, a winit window with its
/// own on-top level, which owns Y, a winit window at `Normal`, which owns X, a window the
/// application made; Y and X inherit. `Normal` on W demotes all three and fails at its first knit:
/// W claims X's classification. X then owns an ordinary window H of another thread, and Y's
/// `AlwaysOnTop` is declined. The application makes W topmost alone; W's next `Normal`, a demotion,
/// declines the promotions of Y and X and ends clean, which turns W's claim orphaned. After H
/// closes, an equal `AlwaysOnTop` on Y promotes Y and X and releases it, then `Normal` on Y demotes
/// both; the application makes X topmost on its own, and the next equal `Normal` on Y leaves X
/// topmost. Plant: a clean declining call keeping its own live claim (red: W's claim still live
/// after its clean call).
#[test]
fn level_a_clean_declining_call_orphans_its_own_claim() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let a = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, a.hwnd(), WindowLevel::Normal);
        let y = window(fx, w.hwnd(), WindowLevel::Normal);
        let x = ts::raw_window(y.hwnd(), 0);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_bands(&[("W", w.hwnd(), true), ("Y", y.hwnd(), true), ("X", x, true)]);
        let wh = id(w.hwnd());
        let special = [HWND_TOP, HWND_TOPMOST, HWND_NOTOPMOST, HWND_BOTTOM].map(|h| h as isize);
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { after, .. } if !special.contains(&after))
        });
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert!(matches!(outcome(), Outcome::Failed(Failure::Place(..))), "gate: a knit failed");
        assert_bands(&[("W", w.hwnd(), false), ("Y", y.hwnd(), false), ("X", x, false)]);
        assert_eq!(table(fx).claims(x), Some(vec![wh]), "gate: W's claim on X");

        let h = ft.window(x, 0);
        y.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: Y's promotion declined");
        unsafe { SetWindowPos(w.hwnd(), HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        assert!(ts::topmost(w.hwnd()) && !ts::topmost(y.hwnd()), "gate: W topmost alone");
        w.set_window_level(WindowLevel::Normal);
        let declined = match outcome() {
            Outcome::Blocked(declined) => declined,
            other => panic!("gate: W's demotion runs over declined work: {other:?}"),
        };
        let promotions = [id(y.hwnd()), id(x)];
        assert!(promotions.iter().all(|h| declined.promotions.contains(h)), "{declined:?}");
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
        assert!(!ts::topmost(y.hwnd()) && !ts::topmost(x), "Y and X demoted");
        unsafe { SetWindowPos(x, HWND_TOPMOST, 0, 0, 0, 0, NOZ) };
        y.set_window_level(WindowLevel::Normal);
        trace::take();
        assert!(ts::topmost(x), "X's own topmost level survives");
        drop(a);
    });
}

/// **A declining call that fails claims**: U owns V, both winit windows at `Normal`, and V owns X,
/// a window the application made, topmost on its own, and Q. V's equal request fails at the knit of
/// an owed (Q, V), which stores X's classification (topmost) under V's claim. U is promoted, with V
/// and Q; X is then made ordinary, as a failure leaves it, and given an ordinary window H of
/// another thread. U's demotion declines X's promotion and fails at U's own band write: it claims
/// X's classification as any failed call. After H closes, V's equal request promotes X from it and
/// releases V's claim; U's retry demotes U, V and Q and leaves X topmost. Plant: a failed declining
/// call adding no claim (red: no claim of U's).
#[test]
fn level_a_failed_declining_call_claims() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let u = window(fx, NONE, WindowLevel::Normal);
        let v = window(fx, u.hwnd(), WindowLevel::Normal);
        let x = ts::raw_window(v.hwnd(), WS_EX_TOPMOST);
        let q = ts::raw_window(v.hwnd(), 0);
        let (uh, vh, qh) = (id(u.hwnd()), id(v.hwnd()), id(q));
        owe(fx, q, v.hwnd());
        trace::start();
        trace::fail_when(move |call| places(call, qh, vh));
        v.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(qh, vh)), "gate");
        assert_eq!(table(fx).own_top(x), Some(true), "gate: X classified topmost on its own");
        assert_eq!(table(fx).claims(x), Some(vec![vh]), "gate: V's claim");

        u.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied, "gate");
        assert_bands(&[("U", u.hwnd(), true), ("V", v.hwnd(), true), ("Q", q, true)]);
        unsafe { SetWindowPos(x, HWND_NOTOPMOST, 0, 0, 0, 0, NOZ) };
        let h = ft.window(x, 0);
        assert!(!ts::topmost(x) && !ts::topmost(h), "gate: X and H ordinary");

        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == uh && after == HWND_NOTOPMOST as isize)
        });
        u.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(uh)), "gate: U's band write failed");
        assert!(!ts::topmost(x), "gate: X's promotion declined");
        assert_eq!(table(fx).claims(x), Some(vec![vh, uh]), "U's failed call claims");

        ft.destroy(h);
        v.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied, "gate");
        assert!(ts::topmost(x), "gate: X promoted from its classification");
        assert_eq!(table(fx).claims(x), Some(vec![uh]), "V's claim released, U's kept");
        u.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        trace::take();
        assert_bands(&[("U", u.hwnd(), false), ("V", v.hwnd(), false), ("Q", q, false)]);
        assert!(ts::topmost(x), "X's own topmost level survives U's retry");
    });
}

/// **Any other change of the IME window's owner is compared**: W owns D, the active window, which
/// owns the thread's default IME window. During W's promotion, which activates nothing, a window
/// procedure of the application's gives the IME window to an unrelated window Z, D staying active.
/// The read-back compares it as any member's: `Os` naming the IME window, the repair state set, and
/// the current edges owed, the IME window's above Z among them. Plant: the IME window left out
/// whenever its owner changed (red: `Applied`).
#[test]
fn level_another_change_of_the_ime_window_s_owner_is_compared() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let d = window(fx, w.hwnd(), WindowLevel::Normal);
        w.set_visible(true);
        d.set_visible(true);
        unsafe { SetActiveWindow(d.hwnd()) };
        let ime = unsafe { ImmGetDefaultIMEWnd(d.hwnd()) };
        assert_eq!(ts::owner(ime), d.hwnd(), "gate: D owns the IME window");
        let z = ts::raw_window(NONE, 0);
        let destruction = Destruction { reown: Some((ime, z)), below: false, victim: NONE };
        let data = &destruction as *const Destruction as usize;
        unsafe { SetWindowSubclass(w.hwnd(), Some(destroy_at_changed), 1, data) };
        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Failed(Failure::Owner(id(ime))), "compared");
        assert_eq!(ts::owner(ime), z, "gate: the IME window given to Z");
        assert_eq!(unsafe { GetActiveWindow() }, d.hwnd(), "gate: D still active");
        assert!(w.state().owner_repair, "the repair state set");
        assert_eq!(owed_of(fx, ime), [(id(ime), id(z))], "its current edge owed");
        assert_eq!(owed_of(fx, d.hwnd()), [(id(d.hwnd()), id(w.hwnd()))]);
        unsafe { util::set_window_long(ime, GWLP_HWNDPARENT, d.hwnd() as isize) };
    });
}

/// What a window procedure of the application's on M does once Windows has handed the default IME
/// window to M ([`after_hand_over`]).
enum AfterHandOver {
    /// Gives the IME window to another window.
    Reown(HWND),
    /// Makes the IME window topmost.
    Promote,
}

/// A window procedure of the application's, as a subclass, that acts on the default IME window
/// ([`AfterHandOver`]) inside its window's first `WM_WINDOWPOSCHANGED` after the IME window became
/// its own, then removes itself.
unsafe extern "system" fn after_hand_over(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    let ime = unsafe { ImmGetDefaultIMEWnd(hwnd) };
    if msg == WM_WINDOWPOSCHANGED && ts::owner(ime) == hwnd {
        unsafe { RemoveWindowSubclass(hwnd, Some(after_hand_over), id) };
        match unsafe { &*(data as *const AfterHandOver) } {
            AfterHandOver::Reown(z) => unsafe {
                util::set_window_long(ime, GWLP_HWNDPARENT, *z as isize);
            },
            AfterHandOver::Promote => unsafe {
                SetWindowPos(ime, HWND_TOPMOST, 0, 0, 0, 0, NOZ);
            },
        }
    }
    result
}

/// The gate after a hand-over of the default IME window: `x`, a window made under it, still reads
/// it as its owner.
fn assert_owned_by_ime(x: HWND, ime: HWND, case: &str) {
    assert_eq!(ts::owner(x), ime, "{case}: gate: X still under the IME window");
}

/// **The destination of the IME window's hand-over is compared**: M enters exclusive fullscreen
/// with the focus in D, and Windows gives the IME window to M. A window procedure on M then gives
/// it to an unrelated window Z, M staying active. Its new owner is not the active window, so the
/// read-back compares it: `Os` naming the IME window's owner, with the repair state set. Plant: the
/// destination not compared (red: the owner left out, and the call fails at the IME window's band,
/// compared against Z's).
#[test]
fn level_a_re_own_of_the_ime_window_after_the_activation_is_compared() {
    ts::run(|fx| {
        let m = window(fx, NONE, WindowLevel::Normal);
        let d = window(fx, m.hwnd(), WindowLevel::Normal);
        m.set_visible(true);
        d.set_visible(true);
        unsafe { SetActiveWindow(d.hwnd()) };
        let ime = unsafe { ImmGetDefaultIMEWnd(d.hwnd()) };
        assert_eq!(ts::owner(ime), d.hwnd(), "gate: D owns the IME window");
        let z = ts::raw_window(NONE, 0);
        let after = AfterHandOver::Reown(z);
        let data = &after as *const AfterHandOver as usize;
        unsafe { SetWindowSubclass(m.hwnd(), Some(after_hand_over), 1, data) };
        trace::start();
        m.set_fullscreen(Some(exclusive(m.hwnd())));
        let records = trace::take();
        assert_eq!(ts::owner(ime), z, "gate: the IME window given to Z");
        assert_eq!(unsafe { GetActiveWindow() }, m.hwnd(), "gate: M active");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Owner(id(ime)))], "compared");
        assert!(m.state().owner_repair, "the repair state set");
        unsafe { util::set_window_long(ime, GWLP_HWNDPARENT, d.hwnd() as isize) };
        m.set_fullscreen(None);
    });
}

/// **The handed-over IME window's band is compared**: as in the hand-over pin's second case, M
/// leaves exclusive fullscreen for borderless with D always on top and the focus in D, and Windows
/// gives the IME window to M, ordinary and active. A window procedure on M then promotes the IME
/// window. Its owner is not compared, but its band is, against the band M gives it: `Os` naming the
/// IME window, with the repair state set. Plant: the handed-over IME window's band not compared
/// (red: `Applied`).
#[test]
fn level_the_handed_over_ime_window_s_band_is_compared() {
    ts::run(|fx| {
        let m = window(fx, NONE, WindowLevel::Normal);
        let d = window(fx, m.hwnd(), WindowLevel::AlwaysOnTop);
        m.set_visible(true);
        d.set_visible(true);
        m.set_fullscreen(Some(exclusive(m.hwnd())));
        unsafe { SetActiveWindow(d.hwnd()) };
        let ime = unsafe { ImmGetDefaultIMEWnd(d.hwnd()) };
        assert_eq!(ts::owner(ime), d.hwnd(), "gate: D owns the IME window");
        let after = AfterHandOver::Promote;
        let data = &after as *const AfterHandOver as usize;
        unsafe { SetWindowSubclass(m.hwnd(), Some(after_hand_over), 1, data) };
        trace::start();
        m.set_fullscreen(Some(Fullscreen::Borderless(None)));
        let records = trace::take();
        assert_eq!(ts::owner(ime), m.hwnd(), "gate: the IME window given to M");
        assert_eq!(unsafe { GetActiveWindow() }, m.hwnd(), "gate: M active");
        assert!(!ts::topmost(m.hwnd()), "gate: M ordinary");
        assert!(ts::topmost(ime), "gate: the IME window promoted");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::ReadBack(id(ime)))], "compared");
        assert!(m.state().owner_repair, "the repair state set");
        m.set_fullscreen(None);
    });
}

/// **A window under the handed-over IME window owes its edge**: X, a window the application made,
/// is owned by the IME window, which D owns, with the focus in D. M enters exclusive fullscreen;
/// the placement of X above the IME window is made to fail between its two calls, and Windows then
/// gives the IME window to M. The call fails naming the placement, X still reads the IME window as
/// its owner, (X, IME) is owed and the IME window owes nothing; the next call on M knits X above
/// the IME window. Plant: the windows under the IME window left out of the owed edges (red: (X,
/// IME) not owed).
#[test]
fn level_a_window_under_the_handed_over_ime_window_owes_its_edge() {
    ts::run(|fx| {
        let m = window(fx, NONE, WindowLevel::Normal);
        let d = window(fx, m.hwnd(), WindowLevel::Normal);
        m.set_visible(true);
        d.set_visible(true);
        unsafe { SetActiveWindow(d.hwnd()) };
        let ime = unsafe { ImmGetDefaultIMEWnd(d.hwnd()) };
        assert_eq!(ts::owner(ime), d.hwnd(), "gate: D owns the IME window");
        let x = ts::raw_window(ime, 0);
        let (xh, imeh) = (id(x), id(ime));
        trace::start();
        trace::fail_when(move |call| places(call, imeh, xh));
        m.set_fullscreen(Some(exclusive(m.hwnd())));
        trace::heal();
        let records = trace::take();
        assert_eq!(ts::owner(ime), m.hwnd(), "gate: the IME window given to M");
        assert_owned_by_ime(x, ime, "after the entry");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Place(xh, imeh))], "gate");
        assert!(m.state().owner_repair, "the repair state set");
        assert_eq!(owed_of(fx, x), [(xh, imeh)], "X's current edge owed");
        assert!(owed_of(fx, ime).is_empty(), "the IME window owes nothing");
        m.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        let knit = order_calls(&records).iter().any(|&(h, after, _)| h == xh && after == imeh);
        assert!(knit, "the next call knits X above the IME window");
        assert!(owed_of(fx, x).is_empty(), "nothing owed after it");
        m.set_fullscreen(None);
    });
}

/// **The placement restore at leaving fullscreen hands the IME window over too**: M, in exclusive
/// fullscreen with the focus in D, which owns the IME window and a window X under it, is minimized;
/// in a second run M is maximized at entry and restored while fullscreen. Leaving fullscreen
/// restores M's saved placement, whose show command activates M, and Windows gives the IME window
/// to M. The call ends with nothing failed and the repair state clear, and an equal request writes
/// nothing. Plant: the placement restore not counted as an activation (red: the exit fails naming
/// the IME window).
#[test]
fn level_the_placement_restore_hands_the_ime_window_over() {
    ts::run(|fx| {
        for maximized in [false, true] {
            let case = if maximized { "maximized at entry, restored" } else { "minimized" };
            let m = window(fx, NONE, WindowLevel::Normal);
            let d = window(fx, m.hwnd(), WindowLevel::Normal);
            m.set_visible(true);
            d.set_visible(true);
            if maximized {
                m.set_maximized(true);
            }
            m.set_fullscreen(Some(exclusive(m.hwnd())));
            if maximized {
                m.set_maximized(false);
            }
            unsafe { SetActiveWindow(d.hwnd()) };
            let ime = unsafe { ImmGetDefaultIMEWnd(d.hwnd()) };
            assert_eq!(ts::owner(ime), d.hwnd(), "{case}: gate: D owns the IME window");
            let x = ts::raw_window(ime, 0);
            if !maximized {
                m.set_minimized(true);
            }
            assert_eq!(ts::owner(ime), d.hwnd(), "{case}: gate: D still owns the IME window");
            trace::start();
            m.set_fullscreen(None);
            let records = trace::take();
            assert_eq!(ts::owner(ime), m.hwnd(), "{case}: gate: the IME window given to M");
            assert_eq!(unsafe { GetActiveWindow() }, m.hwnd(), "{case}: gate: M active");
            assert_owned_by_ime(x, ime, case);
            assert_eq!(outcomes(&records), [Outcome::Applied], "{case}: nothing failed");
            assert!(!m.state().owner_repair, "{case}: the repair state clear");
            m.set_window_level(WindowLevel::Normal);
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Unchanged], "{case}: an equal request");
            assert!(order_calls(&records).is_empty(), "{case}: it writes nothing");
            ts::destroy(x);
            drop((d, m));
        }
    });
}

/// **An equal `set_fullscreen` racing the drop posts before the message window goes, or not at
/// all**: a request from another thread is paused, by a seam, for a bounded time between its read
/// of the dropped flag and its post, while the event loop is dropped. It holds the lock the drop
/// takes to set the flag, so the drop waits until the post is made, to a message window that still
/// exists: no failed post. Plant: the post made after the lock is released (red: the post fails,
/// and winit's assertion fires).
#[test]
fn xthread_a_request_racing_the_drop_never_meets_a_failed_post() {
    let shared: Rc<RefCell<Option<Arc<Window>>>> = Rc::default();
    let made = shared.clone();
    let fixture: ts::FixtureFn = Box::new(move |fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        *made.borrow_mut() = Some(Arc::new(w));
    });
    let request = Rc::new(RefCell::new(None));
    let (started, finished) = (request.clone(), request);
    let window_for_request = shared.clone();
    ts::runs_around_drop(
        vec![fixture],
        move || {
            let w = window_for_request.borrow().clone().unwrap();
            let (paused, at_seam) = mpsc::channel();
            trace::at_post(move || {
                paused.send(()).unwrap();
                // Long enough for the drop to begin, and to wait on the lock.
                std::thread::sleep(Duration::from_millis(200));
            });
            let handle =
                std::thread::spawn(move || w.set_fullscreen(Some(Fullscreen::Borderless(None))));
            at_seam.recv_timeout(Duration::from_secs(5)).expect("the request reached the seam");
            *started.borrow_mut() = Some(handle);
        },
        move || {
            let handle = finished.borrow_mut().take().unwrap();
            assert!(handle.join().is_ok(), "the request never met a failed post");
            drop(shared.borrow_mut().take());
        },
    );
}

/// **A request the loop never ran goes with the drop**: an equal `set_fullscreen` from another
/// thread queues its request for the event loop and posts the message that tells the loop to run
/// it; the loop runs no more, and the event loop is dropped. The drop drops the request, with what
/// it captured: its drop counter reads one, and it never ran. Plant: the drop leaving the requests
/// queued (red: the counter reads zero).
#[test]
fn xthread_a_request_the_loop_never_ran_goes_with_the_drop() {
    let shared: Rc<RefCell<Option<Arc<Window>>>> = Rc::default();
    let made = shared.clone();
    let fixture: ts::FixtureFn = Box::new(move |fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        *made.borrow_mut() = Some(Arc::new(w));
    });
    let window_for_request = shared.clone();
    ts::runs_around_drop(
        vec![fixture],
        move || {
            let w = window_for_request.borrow().clone().unwrap();
            trace::start();
            let request =
                std::thread::spawn(move || w.set_fullscreen(Some(Fullscreen::Borderless(None))));
            assert!(request.join().is_ok(), "gate: the request queued and posted");
            assert_eq!(trace::dropped_requests(), 0, "gate: not dropped before the drop");
        },
        move || {
            assert_eq!(trace::dropped_requests(), 1, "dropped by the drop");
            assert!(outcomes(&trace::take()).is_empty(), "and never run");
            drop(shared.borrow_mut().take());
        },
    );
}

/// **A mark stays through an ancestor's failure**: W's own edge above R owed and marked, as a
/// failed owner change on W leaves it; a level call on R made to fail at its first placement write
/// owes every pair of its family, (W, R) among them, and keeps the mark. Plant: a mark cleared by
/// an ancestor's failure (red: unmarked).
#[test]
fn level_a_mark_stays_through_an_ancestor_s_failure() {
    ts::run(|fx| {
        let r = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, r.hwnd(), WindowLevel::Normal);
        r.set_visible(true);
        w.set_visible(true);
        table(fx).owe((w.hwnd(), false), (r.hwnd(), false), true);
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(true), "gate: marked");
        let (wh, rh) = (id(w.hwnd()), id(r.hwnd()));
        trace::start();
        trace::fail_when(move |call| places(call, wh, rh));
        r.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(wh, rh)), "gate");
        assert_eq!(table(fx).marked(w.hwnd(), r.hwnd()), Some(true), "the mark kept");
    });
}

/// **No entry for an owner of another thread**: a failed level call on W, owned by a window of
/// another thread, owes no edge of W's above it, and tries no subclass on it: no call of this
/// design places a window above such an owner. Plant: an entry for an owner of another thread (red:
/// a subclass tried on it).
#[test]
fn level_a_failed_call_owes_nothing_above_an_owner_of_another_thread() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let o = ft.window(NONE, 0);
        let w = window(fx, o, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let ph = id(p);
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == ph && after == HWND_TOPMOST as isize)
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Band(ph))], "gate");
        assert!(owed_of(fx, w.hwnd()).is_empty(), "no entry above the other thread's owner");
        let tried = records.iter().any(|record| record.call == Call::SetWindowSubclass(id(o)));
        assert!(!tried, "no subclass tried on it");
        assert_eq!(owed_of(fx, p), [(ph, id(w.hwnd()))], "gate: the family's pairs owed");
    });
}

/// **An owed placement across the bands goes only at a clean end**: (P, W) owed, P topmost on its
/// own over an ordinary W, W's repair state set. W's call fails before any write, at a subclass
/// installation, and keeps the entry; the next call ends clean and drops it. Plant: an owed edge
/// across the bands dropped by any call (red: gone after the failed call).
#[test]
fn level_an_owed_edge_across_the_bands_goes_only_at_a_clean_end() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), WS_EX_TOPMOST);
        let q = ts::raw_window(w.hwnd(), 0);
        owe(fx, p, w.hwnd());
        w.state().owner_repair = true;
        let qh = id(q);
        trace::start();
        trace::fail_when(move |call| *call == Call::SetWindowSubclass(qh));
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Subclass(qh)), "gate");
        assert_eq!(owed_of(fx, p), [(id(p), id(w.hwnd()))], "kept by the failed call");

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(owed_of(fx, p).is_empty(), "dropped at the clean end");
        assert!(ts::topmost(p) && !ts::topmost(w.hwnd()));
    });
}

/// **A winit window's entries go at its `WM_NCDESTROY`**: an owed edge naming a winit window is
/// dropped when it is destroyed, with no subclass on it. Plant: the drop left out of winit's
/// `WM_NCDESTROY` (red: the edge outlives the window).
#[test]
fn level_a_winit_window_s_entries_go_at_its_destruction() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = window(fx, w.hwnd(), WindowLevel::Normal);
        let ph = p.hwnd();
        owe(fx, ph, w.hwnd());
        assert!(!is_watched(ph), "winit's own window needs no subclass");
        drop(p);
        assert!(ts::pump_until(|| unsafe { IsWindow(ph) } == 0, Duration::from_secs(5)));
        assert!(owed_of(fx, ph).is_empty(), "dropped at its WM_NCDESTROY");
    });
}

/// **A classification goes with its window**: the classification a failed call made of a window
/// winit did not create, kept under that window, is dropped when the window is destroyed, and the
/// subclass goes with it. Plant: the classification kept by handle (red: an entry for the
/// destroyed window).
#[test]
fn level_a_classification_goes_with_its_window() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let p = ts::raw_window(w.hwnd(), 0);
        let ph = id(p);
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == ph && after == HWND_NOTOPMOST as isize)
        });
        w.set_window_level(WindowLevel::Normal);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(ph)), "gate");
        assert!(w.state().owner_repair && is_watched(p), "classified, so watched");
        assert_eq!(table(fx).own_top(p), Some(false), "P inherits");

        ts::destroy(p);
        assert_eq!(table(fx).own_top(p), None, "dropped at P's destruction");
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(!w.state().owner_repair && table(fx).watched().is_empty());
    });
}

/// **A bottom call made to fail, then the same level again**: `HWND_BOTTOM` sent once more, and a
/// further repeat sends nothing; **a bottom call made to fail, then `Normal`, then an equal
/// `Normal`**: no `HWND_BOTTOM`. Plants: the step on a healthy repeat; an equal request that sets
/// the owed level again; an owed level cleared only by a successful call.
#[test]
fn level_a_failed_bottom_call_is_owed_until_it_succeeds_or_another_level() {
    ts::run(|fx| {
        for then_normal in [false, true] {
            let w = window(fx, NONE, WindowLevel::Normal);
            w.set_visible(true);
            let wh = id(w.hwnd());
            trace::start();
            trace::fail_when(move |call| {
                matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                    if hwnd == wh && after == HWND_BOTTOM as isize)
            });
            w.set_window_level(WindowLevel::AlwaysOnBottom);
            trace::heal();
            assert_eq!(outcome(), Outcome::Failed(Failure::Bottom(wh)));
            assert!(w.state().bottom_owed, "kept owed after a failure");

            let level = if then_normal { WindowLevel::Normal } else { WindowLevel::AlwaysOnBottom };
            w.set_window_level(level);
            let sent = bottom_calls(&trace::take(), w.hwnd());
            assert_eq!(sent, usize::from(!then_normal), "then {level:?}");
            w.set_window_level(level);
            assert_eq!(bottom_calls(&trace::take(), w.hwnd()), 0, "then {level:?} again");
            assert!(!w.state().bottom_owed);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// What a call establishes before it writes: its family, and the window its handle names
// ---------------------------------------------------------------------------------------------

/// The calls of a flag change in the record: every position call made, show command and call of a
/// flag change ([`Call::Native`]), and every change of a display's mode.
fn flag_change_writes(records: &[Record]) -> Vec<&Call> {
    let write = |record: &&Record| match record.call {
        Call::SetWindowPos { .. } => !record.failed,
        Call::ShowWindow { .. } | Call::Native { .. } | Call::ChangeDisplaySettings { .. } => true,
        _ => false,
    };
    records.iter().filter(write).map(|record| &record.call).collect()
}

/// **A failed membership read makes no write**: W, ordinary, owns P, an ordinary window the
/// application made, with (P, W) owed, and H, an ordinary window of another thread. With the
/// top-level windows' enumeration made to fail, `AlwaysOnTop` on W makes no call at all: no band,
/// bottom or knit call, and none of its flag change (no style write, frame refresh or show
/// command); it fails naming W, with the repair state set, (P, W) still owed and nothing new owed,
/// and every window keeps its band and place. Once the enumeration works, the same request is
/// declined whole over H, and once H is gone it promotes W and knits P above it. Plants: a failed
/// pass read as the windows it listed (red: W promoted alone, H left ordinary under it); the flag
/// change's calls made after the failed read (red: the style write and the frame refresh).
#[test]
fn level_a_failed_membership_read_writes_nothing() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        owe(fx, p, w.hwnd());
        let (wh, ph) = (id(w.hwnd()), id(p));
        let order = ts::z_order();

        trace::start();
        trace::fail_when(|call| *call == Call::EnumWindows);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Membership(wh))]);
        let writes = flag_change_writes(&records);
        assert!(writes.is_empty(), "no call: {writes:?}");
        assert_bands(&[("W", w.hwnd(), false), ("P", p, false), ("H", h, false)]);
        // The system can add windows of its own to the desktop meanwhile: every window that was
        // there keeps its place.
        let kept: Vec<HWND> = ts::z_order().into_iter().filter(|h| order.contains(h)).collect();
        assert_eq!(kept, order, "every window in its place");
        assert!(w.state().owner_repair, "the repair state set");
        assert_eq!(table(fx).edges(), [(ph, wh)], "(P, W) still owed, nothing new");

        w.set_window_level(WindowLevel::AlwaysOnTop);
        let records = trace::take();
        assert!(matches!(outcomes(&records)[..], [Outcome::DeclinedWhole(_)]), "{records:?}");
        assert!(order_calls(&records).is_empty() && !ts::topmost(w.hwnd()), "declined over H");

        ft.destroy(h);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), true), ("P", p, true)]);
        assert!(ts::knit_above(p, w.hwnd()), "P knit above W");
        assert!(!w.state().owner_repair && table(fx).edges().is_empty());
    });
}

/// A window procedure of the application's, as a subclass, that makes an equal `Normal` request
/// on the window `data` points to inside its window's first `WM_WINDOWPOSCHANGED`, then removes
/// itself.
unsafe extern "system" fn normal_inside(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe { RemoveWindowSubclass(hwnd, Some(normal_inside), id) };
        let w = unsafe { &*(data as *const Window) };
        w.set_window_level(WindowLevel::Normal);
    }
    result
}

/// **A failed membership read ends its request before the rest of the flag change**, and the
/// request ends with its repair state set: W, ordinary and shown, carries a window procedure of
/// the application's that, at W's first position message, makes a `Normal` request on W, which
/// would end clean and clear the repair state. With the enumeration made to fail once, a changed
/// `AlwaysOnTop` on W fails naming W and makes no call at all: no style write, frame refresh or
/// show command; so no position message reaches the procedure, W's geometry, styles and band
/// stay, and the repair state is set at the return. (A changed `set_fullscreen` reads the family
/// before anything else: `fullscreen_a_failed_membership_read_refuses_the_request_whole`.) Plants:
/// the flag change's calls made after the failed read (red: the style write and the frame
/// refresh); those calls with the repair state not set again at the request's end (red: the nested
/// request clears it, and the repair state is clear at the return).
#[test]
fn level_a_failed_membership_read_ends_the_request_before_its_flag_change() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = id(w.hwnd());
        let data = &w as *const Window as usize;
        unsafe { SetWindowSubclass(w.hwnd(), Some(normal_inside), 1, data) };
        let before = looks(w.hwnd());

        trace::start();
        trace::fail_when(fail_once(Call::EnumWindows));
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Membership(wh))]);
        let writes = flag_change_writes(&records);
        assert!(writes.is_empty(), "no call: {writes:?}");
        assert!(w.state().owner_repair, "the repair state set at the return");
        assert_eq!(looks(w.hwnd()), before, "W as it was");
        unsafe { RemoveWindowSubclass(w.hwnd(), Some(normal_inside), 1) };
    });
}

/// A fault for [`trace::fail_when`] that makes the first call equal to `failing` fail, and no
/// other.
fn fail_once(failing: Call) -> impl FnMut(&Call) -> bool + Send {
    let mut failed = false;
    move |call: &Call| *call == failing && !std::mem::replace(&mut failed, true)
}

/// A fullscreen's kind: none, exclusive (`true`) or borderless. A borderless fullscreen's monitor
/// is left out: winit records the one the window is on once it moves there.
fn kind(fullscreen: &Option<Fullscreen>) -> Option<bool> {
    fullscreen.as_ref().map(|f| matches!(f, Fullscreen::Exclusive(_, _)))
}

/// What a window's fullscreen is, as winit records it and as the window shows it: the recorded
/// fullscreen's kind ([`kind`]) and markers, and what the window shows of itself ([`looks`]).
fn fullscreen_looks(w: &Window) -> (Option<bool>, WindowFlags, Looks) {
    let markers =
        WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN | WindowFlags::MARKER_BORDERLESS_FULLSCREEN;
    (kind(&w.fullscreen()), w.state().window_flags & markers, looks(w.hwnd()))
}

/// The rectangle of the monitor `hwnd` is on, which `set_fullscreen` gives a fullscreen window.
fn monitor_rect(hwnd: HWND) -> (i32, i32, i32, i32) {
    let monitor = monitor::current_monitor(hwnd);
    let (x, y): (i32, i32) = monitor.position().unwrap_or_default().into();
    let (width, height): (u32, u32) = monitor.size().into();
    (x, y, x + width as i32, y + height as i32)
}

/// **A failed membership read refuses a changed `set_fullscreen` whole**: the request reads the
/// family before its display mode change and its markers. W, shown, with the enumeration made to
/// fail once: entering exclusive fullscreen, entering borderless fullscreen, and leaving each,
/// each from a stable state, fails naming W and changes nothing: the recorded fullscreen and its
/// markers, the window's rectangle and styles and the display mode stay as they were, and no call
/// is made. The same request made again applies whole: the fullscreen recorded, its marker set,
/// the window's styles and rectangle the monitor's (back to the windowed ones on leaving), and the
/// display mode changed entering exclusive fullscreen and restored leaving it. Plant: today's
/// order, the membership read at the level call's place, after the display mode change and the
/// markers (red: the failed request entering exclusive fullscreen changes the display mode).
#[test]
fn fullscreen_a_failed_membership_read_refuses_the_request_whole() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = id(w.hwnd());
        let windowed = fullscreen_looks(&w);
        let exclusive = exclusive(w.hwnd());
        let cases: [(&str, Option<Fullscreen>, Option<Fullscreen>); 4] = [
            ("entering exclusive", None, Some(exclusive.clone())),
            ("entering borderless", None, Some(Fullscreen::Borderless(None))),
            ("leaving exclusive", Some(exclusive), None),
            ("leaving borderless", Some(Fullscreen::Borderless(None)), None),
        ];
        for (case, from, to) in cases {
            w.set_fullscreen(from.clone());
            ts::pump();
            assert_eq!(kind(&w.fullscreen()), kind(&from), "{case}: gate: the stable state");
            let before = fullscreen_looks(&w);

            trace::start();
            trace::fail_when(fail_once(Call::EnumWindows));
            w.set_fullscreen(to.clone());
            trace::heal();
            ts::pump();
            let records = trace::take();
            assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Membership(wh))], "{case}");
            let writes = flag_change_writes(&records);
            assert!(writes.is_empty(), "{case}: no call: {writes:?}");
            assert_eq!(fullscreen_looks(&w), before, "{case}: W as it was");

            w.set_fullscreen(to.clone());
            ts::pump();
            let records = trace::take();
            let (recorded, markers, (rect, style, ..)) = fullscreen_looks(&w);
            assert_eq!(recorded, kind(&to), "{case}: the same request again: recorded");
            let caption = style & WS_CAPTION != 0;
            match kind(&to) {
                Some(exclusive) => {
                    let marker = if exclusive {
                        WindowFlags::MARKER_EXCLUSIVE_FULLSCREEN
                    } else {
                        WindowFlags::MARKER_BORDERLESS_FULLSCREEN
                    };
                    assert_eq!(markers, marker, "{case}: the marker");
                    assert!(!caption, "{case}: the fullscreen styles");
                    assert_eq!(rect, monitor_rect(w.hwnd()), "{case}: the monitor's rectangle");
                },
                None => {
                    assert!(markers.is_empty(), "{case}: no marker");
                    assert_eq!((rect, caption), (windowed.2.0, true), "{case}: windowed again");
                },
            }
            let mode = match (kind(&from), kind(&to)) {
                (_, Some(true)) => vec![false],
                (Some(true), _) => vec![true],
                _ => vec![],
            };
            assert_eq!(display_changes(&records), mode, "{case}: the display mode");
            w.set_fullscreen(None);
            ts::pump();
        }
    });
}

/// Asserts that W is in borderless fullscreen as `set_fullscreen` gives it, and that
/// `fullscreen()` reads it: recorded, its marker set, no caption, the monitor's rectangle.
#[track_caller]
fn assert_borderless(w: &Window, what: &str) {
    let (recorded, markers, (rect, style, ..)) = fullscreen_looks(w);
    assert_eq!(recorded, Some(false), "{what}: `fullscreen()` reads borderless");
    assert_eq!(markers, WindowFlags::MARKER_BORDERLESS_FULLSCREEN, "{what}: its marker");
    assert!(style & WS_CAPTION == 0, "{what}: no caption");
    assert_eq!(rect, monitor_rect(w.hwnd()), "{what}: the monitor's rectangle");
}

/// **A refused `set_fullscreen` puts back the fullscreen the event loop last applied**: W, shown
/// and windowed. From another thread, borderless fullscreen and then exclusive fullscreen are
/// recorded, and the event loop refuses both (the enumeration made to fail): `fullscreen()` reads
/// none, the fullscreen W has, and W is as it was. The first request made again then applies
/// whole. Plants: the put-back decided by comparing the recorded fullscreen with the request's
/// (red: `fullscreen()` reads borderless, which no request applied); the put-back of the
/// fullscreen the request found when it was recorded (red: the same).
#[test]
fn fullscreen_two_refused_requests_from_another_thread_put_back_what_the_loop_applied() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = id(w.hwnd());
        let before = fullscreen_looks(&w);
        let mode = exclusive(w.hwnd());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                w.set_fullscreen(Some(Fullscreen::Borderless(None)));
                w.set_fullscreen(Some(mode.clone()));
            });
        });
        assert_eq!(kind(&w.fullscreen()), Some(true), "gate: both recorded, neither run");

        trace::start();
        trace::fail_when(|call| *call == Call::EnumWindows);
        ts::pump();
        trace::heal();
        let records = trace::take();
        let refused = Outcome::Failed(Failure::Membership(wh));
        assert_eq!(outcomes(&records), [refused.clone(), refused], "gate: both refused");
        assert!(flag_change_writes(&records).is_empty(), "gate: no call");
        assert_eq!(fullscreen_looks(&w), before, "`fullscreen()` and W as they were");

        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        ts::pump();
        assert_borderless(&w, "the first request made again");
        w.set_fullscreen(None);
        ts::pump();
    });
}

/// **A refused `set_fullscreen` keeps the record of a later request**: W, shown and windowed. From
/// another thread, borderless fullscreen, none, and borderless fullscreen again are recorded; the
/// event loop refuses the first (the enumeration made to fail once) and applies the other two. W
/// ends as the last request says, in borderless fullscreen, and `fullscreen()` reads it; then
/// `set_fullscreen(None)` leaves it, its caption and rectangle back. Plants: the put-back decided by
/// comparing the recorded fullscreen with the request's (red: `fullscreen()` reads none with W in
/// borderless fullscreen); the put-back made whatever was recorded after the request (red: the
/// same).
#[test]
fn fullscreen_a_refused_request_keeps_the_record_of_a_later_one() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = id(w.hwnd());
        let windowed = fullscreen_looks(&w);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                w.set_fullscreen(Some(Fullscreen::Borderless(None)));
                w.set_fullscreen(None);
                w.set_fullscreen(Some(Fullscreen::Borderless(None)));
            });
        });
        assert_eq!(kind(&w.fullscreen()), Some(false), "gate: the three recorded, none run");

        trace::start();
        trace::fail_when(fail_once(Call::EnumWindows));
        ts::pump();
        trace::heal();
        let records = trace::take();
        let refused = Outcome::Failed(Failure::Membership(wh));
        assert_eq!(
            outcomes(&records),
            [refused, Outcome::Unchanged, Outcome::Unchanged],
            "gate: the first refused, the other two applied"
        );
        assert_borderless(&w, "as the last request says");

        w.set_fullscreen(None);
        ts::pump();
        assert_eq!(fullscreen_looks(&w), windowed, "set_fullscreen(None) leaves it");
    });
}

/// **A refused `set_fullscreen` puts back what the event loop applied, also after a position
/// message rewrote its record**: W, shown and windowed. From another thread, borderless fullscreen
/// with no monitor is recorded; W is moved before the event loop runs the request, and winit's
/// position message records the monitor W is on in it. The event loop then refuses the request
/// (the enumeration made to fail once): `fullscreen()` reads none, W has no marker and keeps its
/// caption, and the same request made again applies whole. Plant: the put-back decided by comparing
/// the recorded fullscreen with the request's (red: `fullscreen()` reads borderless with W
/// windowed).
#[test]
fn fullscreen_a_refusal_after_a_position_message_puts_back_what_the_loop_applied() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = w.hwnd();
        let ((left, top, ..), ..) = looks(wh);
        std::thread::scope(|scope| {
            scope.spawn(|| w.set_fullscreen(Some(Fullscreen::Borderless(None))));
        });
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        unsafe { SetWindowPos(wh, NONE, left + 10, top + 10, 0, 0, flags) };
        let monitor = matches!(w.fullscreen(), Some(Fullscreen::Borderless(Some(_))));
        assert!(monitor, "gate: the position message recorded W's monitor in the request");

        trace::start();
        trace::fail_when(fail_once(Call::EnumWindows));
        ts::pump();
        trace::heal();
        let records = trace::take();
        let refused = [Outcome::Failed(Failure::Membership(id(wh)))];
        assert_eq!(outcomes(&records), refused, "gate: refused");
        let (recorded, markers, (_, style, ..)) = fullscreen_looks(&w);
        assert_eq!(recorded, None, "`fullscreen()` reads none, the fullscreen W has");
        assert!(markers.is_empty() && style & WS_CAPTION != 0, "W windowed");

        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        ts::pump();
        assert_borderless(&w, "the same request made again");
        w.set_fullscreen(None);
        ts::pump();
    });
}

/// **A changed `set_fullscreen`'s level call reads the family at its own place**: the request
/// reads it ahead only to refuse what it cannot read, and its display mode change, its peek and
/// its flag change come between the two reads. W, shown, owns X, a window of the test's thread,
/// shown. Entering exclusive fullscreen, with X destroyed at the level call's start: the call is
/// `Applied`, W topmost, and nothing acts on X. Leaving it, with X2, another such window, destroyed
/// there: `Applied`, W ordinary again. Plant: the level call taking the family read ahead (red: the
/// call fails at X's band read, `Failed(Read(X))`, and W enters exclusive fullscreen ordinary).
#[test]
fn fullscreen_a_member_destroyed_before_the_level_call_is_not_a_member_there() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let mode = exclusive(w.hwnd());
        for (case, to, topmost) in [("entering", Some(mode), true), ("leaving", None, false)] {
            let x = ts::raw_window(w.hwnd(), 0);
            ts::show(x);
            trace::start();
            trace::at_mark("reconcile", move |_| ts::destroy(x));
            w.set_fullscreen(to.clone());
            ts::pump();
            let records = trace::take();
            assert!(unsafe { IsWindow(x) } == 0, "{case}: gate: X destroyed between the reads");
            assert_eq!(outcomes(&records), [Outcome::Applied], "{case}");
            let on: Vec<&Call> = records.iter().map(|r| &r.call).filter(|c| acts_on(c, x)).collect();
            assert!(on.is_empty(), "{case}: nothing acts on X: {on:?}");
            assert_eq!(kind(&w.fullscreen()), kind(&to), "{case}: recorded");
            assert_eq!(ts::topmost(w.hwnd()), topmost, "{case}: W's band");
        }
    });
}

/// **A changed `set_fullscreen`'s level call does not take a window re-owned away for a member**:
/// W, shown, owns X, a window of the test's thread, shown. Entering exclusive fullscreen, with X
/// made unowned at the level call's start: the call is `Applied`, W topmost, X ordinary, and
/// nothing acts on X; leaving it: `Applied`, W ordinary, X still untouched. Plant: the level call
/// taking the family read ahead (red: `Failed(Owner(X))`, X taken for a member, and its owner read
/// back wrong).
#[test]
fn fullscreen_a_member_re_owned_before_the_level_call_is_not_a_member_there() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let x = ts::raw_window(w.hwnd(), 0);
        ts::show(x);
        let mode = exclusive(w.hwnd());
        trace::start();
        trace::at_mark("reconcile", move |_| unown(x));
        w.set_fullscreen(Some(mode));
        ts::pump();
        let mut records = trace::take();
        assert!(ts::owner(x).is_null(), "gate: X unowned between the reads");
        assert_eq!(outcomes(&records), [Outcome::Applied], "entering");
        assert_bands(&[("W", w.hwnd(), true), ("X", x, false)]);

        w.set_fullscreen(None);
        ts::pump();
        let leaving = trace::take();
        assert_eq!(outcomes(&leaving), [Outcome::Applied], "leaving");
        assert_bands(&[("W", w.hwnd(), false), ("X", x, false)]);
        records.extend(leaving);
        let on: Vec<&Call> = records.iter().map(|r| &r.call).filter(|c| acts_on(c, x)).collect();
        assert!(on.is_empty(), "nothing acts on X: {on:?}");
        ts::destroy(x);
    });
}

/// **A changed `set_fullscreen`'s level call whose own read fails takes the family read ahead**:
/// one read decides whether the request is refused, the one ahead of the display mode change and
/// the markers; once they are made, the level call's failed read takes the windows read ahead, and
/// the request is applied whole. W, shown, owns X, a window of the test's thread, shown, with the
/// enumeration made to fail once at the level call's start: entering exclusive fullscreen is
/// `Applied`, with its styles and the monitor's rectangle, W topmost and X knit above it; leaving
/// it is `Applied`, W windowed and both ordinary. Plant: the level call's failed read ending the
/// request, as `set_window_level`'s does (red: `Failed(Membership(W))`, W entering exclusive
/// fullscreen ordinary).
#[test]
fn fullscreen_a_failed_read_at_the_level_call_takes_the_family_read_ahead() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = w.hwnd();
        let (_, _, windowed) = fullscreen_looks(&w);
        let x = ts::raw_window(wh, 0);
        ts::show(x);
        let mode = exclusive(wh);
        for (case, to) in [("entering", Some(mode)), ("leaving", None)] {
            trace::start();
            trace::at_mark("reconcile", |_| trace::fail_when(fail_once(Call::EnumWindows)));
            w.set_fullscreen(to.clone());
            ts::pump();
            trace::heal();
            let records = trace::take();
            let failed = records.iter().filter(|r| r.call == Call::EnumWindows && r.failed);
            assert_eq!(failed.count(), 1, "{case}: gate: the level call's read failed");
            assert_eq!(outcomes(&records), [Outcome::Applied], "{case}");
            let (recorded, _, (rect, style, ..)) = fullscreen_looks(&w);
            assert_eq!(recorded, kind(&to), "{case}: recorded");
            let topmost = to.is_some();
            assert_bands(&[("W", wh, topmost), ("X", x, topmost)]);
            if topmost {
                assert!(ts::knit_above(x, wh), "{case}: X knit above W");
                assert_eq!(rect, monitor_rect(wh), "{case}: the monitor's rectangle");
                assert!(style & WS_CAPTION == 0, "{case}: the fullscreen styles");
            } else {
                assert_eq!((rect, style & WS_CAPTION != 0), (windowed.0, true), "{case}: windowed");
            }
        }
        ts::destroy(x);
    });
}

/// W1, a winit window owned by O, a window the application made, destroyed with O while its
/// `Window` lives on: its handle is free for the system to reuse.
pub(super) fn destroyed_with_its_owner(fx: &Fixture<'_>) -> Window {
    let o = ts::raw_window(NONE, 0);
    let w1 = window(fx, o, WindowLevel::Normal);
    let w1h = w1.hwnd();
    ts::destroy(o);
    assert!(unsafe { IsWindow(w1h) } == 0, "gate: W1 destroyed with its owner");
    w1
}

/// Whether `call` acts on `hwnd`: a position call that names it, as the window positioned or as
/// the one it goes after or as the owner it is given, a show command, a style write, an
/// invalidation, or a call of a flag change ([`Call::Native`]).
pub(super) fn acts_on(call: &Call, hwnd: HWND) -> bool {
    let h = id(hwnd);
    match *call {
        Call::SetWindowPos { hwnd, after, .. } => hwnd == h || after == h,
        Call::SetOwner { hwnd, owner } => hwnd == h || owner == h,
        Call::ShowWindow { hwnd, .. } | Call::Native { hwnd, .. } => hwnd == h,
        Call::SetExStyle { hwnd, .. } | Call::Invalidate(hwnd) => hwnd == h,
        _ => false,
    }
}

/// What a window shows of itself ([`looks`]).
pub(super) type Looks = ((i32, i32, i32, i32), u32, u32, bool);

/// What a window shows of itself: its rectangle, its styles, whether it is visible, and its band.
pub(super) fn looks(hwnd: HWND) -> Looks {
    let style = unsafe { util::get_window_long(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { util::get_window_long(hwnd, GWL_EXSTYLE) } as u32;
    (rect(hwnd), style, ex_style, unsafe { IsWindowVisible(hwnd) } != 0)
}

/// A winit window shown without activation, always on bottom and lifted off the bottom, so that its
/// level is owed: any level call or bottom step that reaches its state through its handle sends it
/// to the bottom.
pub(super) fn owing_its_bottom_level(fx: &Fixture<'_>) -> Window {
    let w2 = fx.window(
        ts::attributes(NONE).with_window_level(WindowLevel::AlwaysOnBottom).with_active(false),
    );
    w2.set_visible(true);
    unsafe { SetWindowPos(w2.hwnd(), HWND_TOP, 0, 0, 0, 0, NOZ) };
    assert!(w2.state().bottom_owed, "gate: W2's bottom level owed");
    w2
}

/// Makes, on W1, whose handle names another window now ([`Window::set_handle`], or the runner's
/// registry holds another lifetime for it, [`reused_in_place`]), each level request that acts on a
/// window through its handle: a level request, the same request again, an equal `set_fullscreen`
/// from the loop's thread and one from another thread, whose request is queued for the loop, then a
/// request for always on bottom and the bottom step at the end of a flag change of W1. Returns the
/// record.
fn level_requests_on_a_stale_window(w1: &Window) -> Vec<Record> {
    trace::start();
    w1.set_window_level(WindowLevel::AlwaysOnTop);
    w1.set_window_level(WindowLevel::AlwaysOnTop);
    w1.set_fullscreen(None);
    let ran = trace::dropped_requests();
    std::thread::scope(|scope| {
        scope.spawn(|| w1.set_fullscreen(None));
    });
    let run = ts::pump_until(|| trace::dropped_requests() > ran, Duration::from_secs(5));
    assert!(run, "gate: the queued request ran");
    w1.set_window_level(WindowLevel::AlwaysOnBottom);
    let lifetime = w1.state().lifetime;
    bottom_after_change(w1.hwnd(), lifetime);
    trace::take()
}

/// Makes, on W1 as in [`level_requests_on_a_stale_window`], changed `set_fullscreen` requests: into
/// borderless fullscreen, from it into exclusive fullscreen on `monitor_of`'s monitor, and out of
/// it. Returns the record.
fn fullscreen_requests_on_a_stale_window(w1: &Window, monitor_of: HWND) -> Vec<Record> {
    trace::start();
    w1.set_fullscreen(Some(Fullscreen::Borderless(None)));
    w1.set_fullscreen(Some(exclusive(monitor_of)));
    w1.set_fullscreen(None);
    trace::take()
}

/// Asserts that the record holds no level call and no call that acts on `hwnd`, and no change of a
/// display's mode.
#[track_caller]
fn assert_nothing_on(records: &[Record], hwnd: HWND, name: &str) {
    assert!(outcomes(records).is_empty(), "{name}: no level call: {:?}", outcomes(records));
    let on: Vec<&Call> = records.iter().map(|r| &r.call).filter(|c| acts_on(c, hwnd)).collect();
    assert!(on.is_empty(), "{name}: nothing acts on it: {on:?}");
    assert!(display_changes(records).is_empty(), "{name}: no display mode change");
}

/// W, a winit window, as a window that reuses W's handle, and its `WindowData`'s address, would
/// be: the runner registers the handle again, with a new lifetime ([`Lifetime`]), while W's own
/// `Window` keeps the one it had. Returns the lifetime the handle had.
fn reused_in_place(fx: &Fixture<'_>, w: &Window) -> Lifetime {
    let had = w.state().lifetime;
    fx.event_loop.0.register_again(w.id());
    had
}

/// **A handle that names another winit window writes nothing** (the window's lifetime): W1 is
/// destroyed with its owner while its `Window` lives on, and its handle is made to name W2, another
/// winit window, shown, always on bottom and owing that level, as a reused handle would name it.
/// Each level request that acts on a window through W1's handle (a level request and an equal one,
/// an equal `set_fullscreen` from the loop's thread and one queued from another thread, and the
/// bottom step) runs no level call and makes no call on W2, whose geometry, styles, visibility,
/// band and state stay as they were; W1 records its level. Plant: the lifetime not compared, the
/// registry's listing of the handle taken for the window (red: the calls run on W2's state, and
/// send W2 to the bottom).
#[test]
fn level_a_handle_naming_another_winit_window_writes_nothing() {
    ts::run(|fx| {
        let mut w1 = destroyed_with_its_owner(fx);
        let w2 = owing_its_bottom_level(fx);
        let (before, w2_flags) = (looks(w2.hwnd()), w2.state().window_flags);
        let w1h = w1.set_handle(w2.hwnd());

        let records = level_requests_on_a_stale_window(&w1);
        assert_nothing_on(&records, w2.hwnd(), "W2");
        assert_eq!(looks(w2.hwnd()), before, "W2 as it was");
        assert_eq!(w2.state().window_flags, w2_flags, "W2's state untouched");
        assert!(w2.state().bottom_owed, "W2's bottom level still owed");
        let level = w1.state().window_flags & WindowFlags::LEVEL;
        assert_eq!(level, WindowFlags::ALWAYS_ON_BOTTOM, "W1 records its level");
        w1.set_handle(w1h);
    });
}

/// **A handle that names a window whose user data is not winit's reads nothing through it**: W1 is
/// destroyed with its owner while its `Window` lives on, and its handle is made to name X, a window
/// the application made, shown, whose `GWL_USERDATA` holds an address that cannot be read. Each
/// level request that acts on a window through W1's handle (as in the previous pin) reads nothing
/// through X's user data, runs no level call and makes no call on X. Plant: the lifetime read
/// through the handle's user data (red: the read faults).
#[test]
fn level_a_handle_naming_a_window_whose_data_is_not_winit_s_reads_nothing() {
    ts::run(|fx| {
        let mut w1 = destroyed_with_its_owner(fx);
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        // The first page of the address space is never mapped: a read through it faults.
        unsafe { util::set_window_long(x, GWL_USERDATA, 8) };
        let before = looks(x);
        let w1h = w1.set_handle(x);

        let records = level_requests_on_a_stale_window(&w1);
        assert_nothing_on(&records, x, "X");
        assert_eq!(looks(x), before, "X as it was");
        assert_eq!(unsafe { util::get_window_long(x, GWL_USERDATA) }, 8, "X's data untouched");
        w1.set_handle(w1h);
        ts::destroy(x);
    });
}

/// **A changed `set_fullscreen` on a stale `Window` writes nothing**: W1 is destroyed with its
/// owner while its `Window` lives on, and its handle is made to name another window, as a reused
/// handle would: W2, a winit window, shown and owing its bottom level, and, in a second W1, X, a
/// window the application made, shown, whose user data is not winit's. `set_fullscreen` on W1 into
/// borderless fullscreen, from it into exclusive fullscreen, and out of it, records each and makes
/// no call: no level call, no change of the display mode, and no call on W2 or X (taskbar mark,
/// bounds, placement, styles, frame refresh), whose geometry, styles, visibility and band stay as
/// they were. Plant: `set_fullscreen`'s calls made before the lifetime is compared, which only its
/// level request does (red: the display mode changed).
#[test]
fn fullscreen_a_changed_request_on_a_stale_window_writes_nothing() {
    ts::run(|fx| {
        let mut w1 = destroyed_with_its_owner(fx);
        let w2 = owing_its_bottom_level(fx);
        let before = looks(w2.hwnd());
        let w1h = w1.set_handle(w2.hwnd());
        let records = fullscreen_requests_on_a_stale_window(&w1, w2.hwnd());
        assert_nothing_on(&records, w2.hwnd(), "W2");
        assert_eq!(looks(w2.hwnd()), before, "W2 as it was");
        assert!(w2.state().bottom_owed && w2.fullscreen().is_none(), "W2's state untouched");
        assert_eq!(w1.fullscreen(), None, "W1 records its fullscreen");
        w1.set_handle(w1h);

        let mut w1 = destroyed_with_its_owner(fx);
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        unsafe { util::set_window_long(x, GWL_USERDATA, 8) };
        let before = looks(x);
        let w1h = w1.set_handle(x);
        let records = fullscreen_requests_on_a_stale_window(&w1, x);
        assert_nothing_on(&records, x, "X");
        assert_eq!(looks(x), before, "X as it was");
        w1.set_handle(w1h);
        ts::destroy(x);
    });
}

/// **A window destroyed during `set_fullscreen`'s flag change gets none of its later calls**: W,
/// shown, carries a window procedure of the application's that destroys W at W's first position
/// message, which the flag change's frame refresh sends. `set_fullscreen` into borderless
/// fullscreen then makes none of its calls after the flag change with W's handle, which could name
/// another window by then (no taskbar mark, bounds call or state report), and its level call fails
/// naming W. Plant: the window not checked again after the flag change (red: the taskbar mark made
/// with W's handle).
#[test]
fn fullscreen_a_window_destroyed_during_the_flag_change_gets_none_of_its_later_calls() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = w.hwnd();
        let destruction = Destruction { reown: None, below: false, victim: wh };
        let data = &destruction as *const Destruction as usize;
        unsafe { SetWindowSubclass(wh, Some(destroy_at_changed), 1, data) };

        trace::start();
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        let records = trace::take();
        assert!(unsafe { IsWindow(wh) } == 0, "gate: W destroyed during the flag change");
        let refresh = records.iter().position(|record| {
            matches!(record.call, Call::SetWindowPos { hwnd, flags, .. }
                if hwnd == id(wh) && flags & SWP_FRAMECHANGED != 0)
        });
        assert!(refresh.is_some(), "gate: the flag change's frame refresh: {records:?}");
        let later = |record: &&Record| {
            matches!(record.call, Call::Native { what, hwnd } if hwnd == id(wh)
                && ["taskbar mark", "fullscreen bounds", "state report"].contains(&what))
        };
        let later: Vec<&Record> = records.iter().filter(later).collect();
        assert!(later.is_empty(), "no later call: {later:?}");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Destroyed(id(wh)))]);
    });
}

/// Makes the handle `hwnd` name another window now, as a window that reuses it after its window's
/// destruction would be ([`reused_in_place`]): marks "reused", records the destruction of the
/// window it names with that window's lifetime, as its `WM_NCDESTROY` does, and registers the
/// handle again with a new lifetime; the window's `Window` keeps the one it had.
fn reuse(hwnd: HWND) {
    trace::mark("reused");
    let runner = event_loop::thread_runner().unwrap();
    let id = WindowId::from_raw(hwnd as usize);
    runner.bands.forget(hwnd, runner.lifetime(id).unwrap());
    runner.register_again(id);
}

/// Where [`reuse_at`] makes its window's handle name another window.
#[derive(Clone, Copy, Debug)]
enum ReusePoint {
    /// The window's first `WM_WINDOWPOSCHANGED`.
    Moved,
    /// The window's first `WM_WINDOWPOSCHANGED` that changes its size.
    Sized,
    /// winit's message that keeps the window's state while a flag change writes its styles, sent
    /// before the writes.
    RetainState,
    /// The `WM_STYLECHANGED` of the window's style.
    Style,
    /// The `WM_STYLECHANGED` of the window's extended style.
    ExtendedStyle,
}

impl ReusePoint {
    fn reached(self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        match self {
            ReusePoint::Moved => msg == WM_WINDOWPOSCHANGED,
            ReusePoint::Sized => {
                msg == WM_WINDOWPOSCHANGED
                    && unsafe { &*(lparam as *const WINDOWPOS) }.flags & SWP_NOSIZE == 0
            },
            ReusePoint::RetainState => {
                msg == event_loop::SET_RETAIN_STATE_ON_SIZE_MSG_ID.get() && wparam == 1
            },
            ReusePoint::Style => msg == WM_STYLECHANGED && wparam as i32 == GWL_STYLE,
            ReusePoint::ExtendedStyle => msg == WM_STYLECHANGED && wparam as i32 == GWL_EXSTYLE,
        }
    }
}

/// A window procedure of the application's, as a subclass, that [`reuse`]s its window's handle at
/// the message the [`ReusePoint`] `data` points to names, after passing it on, then removes itself.
unsafe extern "system" fn reuse_at(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    let at = unsafe { *(data as *const ReusePoint) };
    if at.reached(msg, wparam, lparam) {
        unsafe { RemoveWindowSubclass(hwnd, Some(reuse_at), id) };
        reuse(hwnd);
    }
    result
}

/// The calls recorded after the mark "reused" that act on `hwnd` ([`acts_on`]).
fn after_reuse(records: &[Record], hwnd: HWND) -> Vec<&Call> {
    let at = records.iter().position(|record| record.call == Call::Mark("reused"));
    let at = at.expect("gate: the handle reused");
    records[at..].iter().map(|record| &record.call).filter(|call| acts_on(call, hwnd)).collect()
}

/// **A handle reused during `set_fullscreen`'s calls after its flag change gets none of the later
/// ones**: W, shown, its handle made to name another window ([`reuse`]) inside the taskbar mark,
/// entering borderless fullscreen (a seam at the mark: on a desktop of the test's own the mark
/// sends the window no message); inside the bounds call, entering it; and inside the placement
/// restore, leaving it (a window procedure of the application's at W's first position message
/// that changes its size, [`reuse_at`]). From that point no call acts on the handle (no bounds
/// call, invalidation or state report), and the request's level call fails naming W. Plants: no
/// check after the taskbar mark (red: the bounds call made with the handle); no check after the
/// bounds call (red: the invalidation and the state report); no check after the placement restore
/// (red: the same).
#[test]
fn fullscreen_a_handle_reused_during_the_calls_after_the_flag_change_gets_none_after() {
    ts::run(|fx| {
        for case in ["the taskbar mark", "the bounds call", "the placement restore"] {
            let w = fx.window(ts::attributes(NONE).with_active(false));
            w.set_visible(true);
            let wh = w.hwnd();
            let leaving = case == "the placement restore";
            if leaving {
                w.set_fullscreen(Some(Fullscreen::Borderless(None)));
                ts::pump();
            }
            let at = ReusePoint::Sized;
            if case == "the taskbar mark" {
                trace::at_mark("taskbar mark", reuse);
            } else {
                let data = &at as *const ReusePoint as usize;
                unsafe { SetWindowSubclass(wh, Some(reuse_at), 1, data) };
            }

            trace::start();
            w.set_fullscreen((!leaving).then_some(Fullscreen::Borderless(None)));
            let records = trace::take();
            let after = after_reuse(&records, wh);
            assert!(after.is_empty(), "{case}: no call on the handle after it: {after:?}");
            let failed = [Outcome::Failed(Failure::Destroyed(id(wh)))];
            assert_eq!(outcomes(&records), failed, "{case}");
            ts::destroy(wh);
        }
    });
}

/// **A window destroyed during `set_fullscreen`'s taskbar mark gets none of the later calls**: W,
/// shown, destroyed inside the mark, entering borderless fullscreen (a seam at the mark, as above).
/// No call acts on its handle after the mark: no monitor is read through it, which winit's monitor
/// read would answer with a panic for a destroyed window, and no bounds call, invalidation or state
/// report is made; the level call fails naming W. Plant: no check after the taskbar mark (red:
/// winit's monitor read panics, "Invalid monitor handle").
#[test]
fn fullscreen_a_window_destroyed_at_its_taskbar_mark_gets_none_of_the_later_calls() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = w.hwnd();
        trace::at_mark("taskbar mark", ts::destroy);

        trace::start();
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        let records = trace::take();
        assert!(unsafe { IsWindow(wh) } == 0, "gate: W destroyed at its taskbar mark");
        let mark = Call::Native { what: "taskbar mark", hwnd: id(wh) };
        let at = records.iter().position(|record| record.call == mark).expect("gate: the mark");
        let after: Vec<&Call> =
            records[at + 1..].iter().map(|r| &r.call).filter(|c| acts_on(c, wh)).collect();
        assert!(after.is_empty(), "no call on the handle after the mark: {after:?}");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Destroyed(id(wh)))]);
    });
}

/// **A handle reused during a level request's flag change gets none of its later calls**: W, shown
/// and ordinary, set `AlwaysOnTop`, its handle made to name another window ([`reuse_at`]) inside
/// the level call's band call, inside winit's message that keeps the window's state while the flag
/// change writes its styles, and inside the `WM_STYLECHANGED` of its style and of its extended
/// style. From that point no call acts on the handle (no invalidation, close menu item, style
/// write or frame refresh), and the level call fails naming W. Plants: no check after the level
/// call (red: the close menu item); the invalidation after the level call made without its check
/// (red: the invalidation); no check after the message (red: the style write); none after the style
/// write (red: the extended style write); none after the extended style write (red: the frame
/// refresh).
#[test]
fn level_a_handle_reused_during_the_flag_change_gets_none_of_its_later_calls() {
    ts::run(|fx| {
        let points = [
            ReusePoint::Moved,
            ReusePoint::RetainState,
            ReusePoint::Style,
            ReusePoint::ExtendedStyle,
        ];
        for at in points {
            let w = fx.window(ts::attributes(NONE).with_active(false));
            w.set_visible(true);
            let wh = w.hwnd();
            let data = &at as *const ReusePoint as usize;
            unsafe { SetWindowSubclass(wh, Some(reuse_at), 1, data) };

            trace::start();
            w.set_window_level(WindowLevel::AlwaysOnTop);
            let records = trace::take();
            let after = after_reuse(&records, wh);
            assert!(after.is_empty(), "{at:?}: no call on the handle after it: {after:?}");
            let failed = [Outcome::Failed(Failure::Destroyed(id(wh)))];
            assert_eq!(outcomes(&records), failed, "{at:?}");
            ts::destroy(wh);
        }
    });
}

/// W, a winit window owned by O, a window the application made, entered into exclusive fullscreen,
/// which changes the display mode, then destroyed with O while its `Window` lives on.
fn exclusive_and_destroyed_with_its_owner(fx: &Fixture<'_>) -> Window {
    let o = ts::raw_window(NONE, 0);
    let w = window(fx, o, WindowLevel::Normal);
    trace::start();
    w.set_fullscreen(Some(exclusive(w.hwnd())));
    assert_eq!(display_changes(&trace::take()), [false], "gate: the display mode changed");
    let wh = w.hwnd();
    ts::destroy(o);
    assert!(unsafe { IsWindow(wh) } == 0, "gate: W destroyed with its owner");
    w
}

/// **A stale `Window` leaving exclusive fullscreen restores the display mode its request set**: W
/// in exclusive fullscreen, destroyed with its owner while its `Window` lives on.
/// `set_fullscreen(None)` on it restores the display mode once and makes no call on its handle; its
/// drop then restores nothing more. A second W, in exclusive fullscreen while its handle names
/// another window (the runner registers it again, [`reused_in_place`]): leaving restores the mode
/// and makes no call on the window that has the handle, which keeps its rectangle and styles. The
/// mode is read through the restore call's seam (`change_display_settings`), as the unit tests
/// never change a display's mode: the restore is that one call, `ChangeDisplaySettingsExW` with
/// neither device nor mode, which names no window and resets every display to its registry mode.
/// Plant: no restore on the path of a window whose handle no longer names it (red: no restore at
/// the leave).
#[test]
fn fullscreen_a_stale_window_leaving_exclusive_fullscreen_restores_the_mode() {
    ts::run(|fx| {
        let w = exclusive_and_destroyed_with_its_owner(fx);
        let wh = w.hwnd();
        trace::start();
        w.set_fullscreen(None);
        let records = trace::take();
        assert_eq!(display_changes(&records), [true], "the leave restores the mode");
        let on: Vec<&Call> = records.iter().map(|r| &r.call).filter(|c| acts_on(c, wh)).collect();
        assert!(on.is_empty(), "the leave makes no call on the handle: {on:?}");
        assert_eq!(w.fullscreen(), None, "the leave recorded");
        drop(w);
        ts::pump();
        assert!(display_changes(&trace::take()).is_empty(), "the drop restores nothing more");

        let w = fx.window(ts::attributes(NONE).with_active(false));
        w.set_visible(true);
        let wh = w.hwnd();
        w.set_fullscreen(Some(exclusive(wh)));
        ts::pump();
        reused_in_place(fx, &w);
        let before = looks(wh);
        trace::start();
        w.set_fullscreen(None);
        let records = trace::take();
        assert_eq!(display_changes(&records), [true], "a reused handle: the leave restores it");
        let on: Vec<&Call> = records.iter().map(|r| &r.call).filter(|c| acts_on(c, wh)).collect();
        assert!(on.is_empty(), "a reused handle: no call on it: {on:?}");
        assert_eq!(looks(wh), before, "a reused handle: the window that has it as it was");
        drop(w);
        ts::pump();
        ts::destroy(wh);
    });
}

/// **A stale `Window` dropped in exclusive fullscreen restores the display mode its request set**:
/// W in exclusive fullscreen, destroyed with its owner while its `Window` lives on, then the
/// `Window` dropped while it records exclusive fullscreen: the drop restores the mode once, read
/// through the restore call's seam as in the previous pin, and makes no call on the handle but the
/// destroy message, which carries W's lifetime. Plant: no restore on the path of a window whose
/// handle no longer names it, and none by the drop's own record (red: no restore at the drop).
#[test]
fn fullscreen_a_stale_window_dropped_in_exclusive_fullscreen_restores_the_mode() {
    ts::run(|fx| {
        let w = exclusive_and_destroyed_with_its_owner(fx);
        let wh = w.hwnd();
        trace::start();
        drop(w);
        ts::pump();
        let records = trace::take();
        assert_eq!(display_changes(&records), [true], "the drop restores the mode");
        let on: Vec<&Call> = records.iter().map(|r| &r.call).filter(|c| acts_on(c, wh)).collect();
        assert!(on.is_empty(), "the drop makes no call on the handle: {on:?}");
    });
}

/// **A `Window` dropped in exclusive fullscreen restores the display mode by its record**: W,
/// shown, in exclusive fullscreen, its `Window` dropped with the enumeration made to fail once,
/// which refuses the drop's leave: the mode is restored once, read through the restore call's seam,
/// and W is destroyed. Dropped with the enumeration working, the leave restores the mode, and the
/// drop's own restore finds nothing more to restore: once. Plant: the mode restored at the drop
/// only through its leave (red: no restore when the leave is refused).
#[test]
fn fullscreen_a_window_dropped_in_exclusive_fullscreen_restores_the_mode_by_its_record() {
    ts::run(|fx| {
        for refused in [true, false] {
            let case = if refused { "the leave refused" } else { "the leave applied" };
            let w = fx.window(ts::attributes(NONE).with_active(false));
            w.set_visible(true);
            let wh = w.hwnd();
            trace::start();
            w.set_fullscreen(Some(exclusive(wh)));
            ts::pump();
            assert_eq!(display_changes(&trace::take()), [false], "{case}: gate: the mode changed");

            if refused {
                trace::fail_when(fail_once(Call::EnumWindows));
            }
            drop(w);
            ts::pump();
            trace::heal();
            let records = trace::take();
            let leave = match refused {
                true => Outcome::Failed(Failure::Membership(id(wh))),
                false => Outcome::Applied,
            };
            assert_eq!(outcomes(&records), [leave], "{case}: gate");
            assert_eq!(display_changes(&records), [true], "{case}: the mode restored once");
            assert!(unsafe { IsWindow(wh) } == 0, "{case}: W destroyed");
        }
    });
}

/// **A handle reused at the same address reads as another window**: W, a winit window, shown,
/// always on bottom and owing that level, is registered again, as a window that reused its handle
/// and its `WindowData`'s address would be, while W's own `Window` keeps its lifetime: the handle,
/// the user data and the state it reaches are all W's, and only the lifetime tells the two apart.
/// Each level request on W (as in the pins above), changed `set_fullscreen` requests, and the drop
/// of W's `Window` make no call on the window: its geometry, styles, visibility and band stay, its
/// level stays owed, and after the drop's message is pumped it still exists. Plants: the lifetime
/// read through the handle's user data (red: the level calls run, and send the window to the
/// bottom); the lifetime not compared (red: the same); the destroy message without the lifetime
/// (red: the window destroyed by the drop).
#[test]
fn level_a_handle_reused_at_the_same_data_address_reads_as_another_window() {
    ts::run(|fx| {
        let w = owing_its_bottom_level(fx);
        let wh = w.hwnd();
        let before = looks(wh);
        let had = reused_in_place(fx, &w);
        let mut records = level_requests_on_a_stale_window(&w);
        records.extend(fullscreen_requests_on_a_stale_window(&w, wh));
        assert_nothing_on(&records, wh, "the window");
        assert_eq!(looks(wh), before, "the window as it was");
        assert!(w.state().bottom_owed, "its level still owed");
        assert_eq!(w.state().lifetime, had, "the `Window` keeps its lifetime");
        drop(w);
        ts::pump();
        assert!(unsafe { IsWindow(wh) } != 0, "not destroyed by the stale `Window`'s drop");
        ts::destroy(wh);
    });
}

/// **`Drop`'s destroy message on a reused handle is ignored**: W1 is destroyed with its owner
/// while its `Window` lives on, and its handle is made to name W2, another winit window, as a
/// reused handle would; then W1's `Window` is dropped. Its destroy message reaches W2's window
/// procedure, which ignores it: after the message is pumped W2 exists. Plant: the destroy message
/// without the lifetime (red: W2 destroyed).
#[test]
fn drop_a_destroy_message_on_a_reused_handle_is_ignored() {
    ts::run(|fx| {
        let mut w1 = destroyed_with_its_owner(fx);
        let w2 = window(fx, NONE, WindowLevel::Normal);
        w1.set_handle(w2.hwnd());
        drop(w1);
        ts::pump();
        assert!(unsafe { IsWindow(w2.hwnd()) } != 0, "W2 not destroyed by W1's drop");

        // The control: W2's own drop destroys it.
        let w2h = w2.hwnd();
        drop(w2);
        let gone = ts::pump_until(|| unsafe { IsWindow(w2h) } == 0, Duration::from_secs(5));
        assert!(gone, "gate: W2's own drop destroys it");
    });
}

/// A level call on a window during which a window procedure of the application's acts
/// ([`reuse_inside`]): the window `reused` names, and the nested call made on it.
struct Reuse<'a> {
    fx: &'a Fixture<'a>,
    reused: &'a Window,
    /// A window the reused window owns, whose placement above it is owed to the new window.
    owed: HWND,
}

/// A window procedure of the application's, as a subclass, that inside its window's first
/// `WM_WINDOWPOSCHANGED` records the destruction of the window at the handle of [`Reuse::reused`]
/// with its lifetime, as that window's `WM_NCDESTROY` does (its entries go with it), registers the
/// handle again, as the window that reuses it would be, gives the `Window` that new lifetime, owes
/// the placement of [`Reuse::owed`] above the new window, then makes an equal `Normal` request on
/// it, and removes itself.
unsafe extern "system" fn reuse_inside(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe { RemoveWindowSubclass(hwnd, Some(reuse_inside), id) };
        let reuse = unsafe { &*(data as *const Reuse<'_>) };
        let runner = &reuse.fx.event_loop.0;
        let n = reuse.reused;
        let old = n.state().lifetime;
        runner.bands.forget(n.hwnd(), old);
        let new = runner.register_again(n.id());
        n.state().lifetime = new;
        owe(reuse.fx, reuse.owed, n.hwnd());
        n.set_window_level(WindowLevel::Normal);
    }
    result
}

/// **A nested call on a window that reuses a handle an outer call recorded destroyed makes its
/// placement**: W, ordinary, is promoted by `AlwaysOnTop`. Inside W's band call a window procedure
/// of the application's records the destruction of the window at N's handle, as its
/// `WM_NCDESTROY` would, and the window that reuses the handle is N, a winit window registered with
/// a new lifetime; N owns P, a window the application made, below N, and (P, N) is owed. The
/// procedure makes an equal `Normal` request on N, nested in W's call: it starts with N alive and
/// knits P above N. Plant: the destruction records kept by handle (red: the nested call takes N for
/// the destroyed window, skips the knit, and fails naming N).
#[test]
fn level_a_nested_call_on_a_window_that_reuses_a_destroyed_handle_makes_its_placement() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let n = window(fx, NONE, WindowLevel::Normal);
        n.set_visible(true);
        let p = ts::raw_window(n.hwnd(), 0);
        ts::show(p);
        unsafe { SetWindowPos(p, n.hwnd(), 0, 0, 0, 0, NOZ) };
        assert!(ts::above(n.hwnd(), p), "gate: P below N");
        let reuse = Reuse { fx, reused: &n, owed: p };
        let data = &reuse as *const Reuse<'_> as usize;
        unsafe { SetWindowSubclass(w.hwnd(), Some(reuse_inside), 1, data) };

        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        let outcomes = outcomes(&trace::take());
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Applied], "the nested call, then W's");
        assert!(ts::knit_above(p, n.hwnd()), "P knit above N");
        assert!(table(fx).edges().is_empty() && ts::topmost(w.hwnd()));
    });
}

/// **A window destroyed between the halves of a knit's placement is not named again**: W owns P,
/// a window the application made, which owns the thread's default IME window, with (IME, P) owed.
/// Inside the first half of that placement (the IME window directly below P) a window procedure of
/// the application's on the IME window destroys P; the IME window survives it. The call makes no
/// second half naming P: it fails naming P, its current edges owed, and the next call on W knits
/// the IME window above its new owner. Plant: the knit's halves made without the check between
/// them (red: a call names P after its destruction, and the call fails at it).
#[test]
fn level_a_window_destroyed_between_the_halves_of_a_knit_is_not_named() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let p = ts::raw_window(w.hwnd(), 0);
        unsafe {
            ShowWindow(p, SW_SHOW);
            SetActiveWindow(p);
        }
        let ime = unsafe { ImmGetDefaultIMEWnd(p) };
        assert_eq!(ts::owner(ime), p, "gate: P owns the default IME window");
        // The IME window above P, so that its placement below P moves it.
        unsafe { SetWindowPos(ime, HWND_TOP, 0, 0, 0, 0, NOZ) };
        owe(fx, ime, p);
        let destruction = Destruction { reown: None, below: false, victim: p };
        let data = &destruction as *const Destruction as usize;
        unsafe { SetWindowSubclass(ime, Some(destroy_at_changed), 1, data) };
        let ph = id(p);
        trace::start();
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert!(unsafe { IsWindow(p) } == 0, "gate: P destroyed during the call");
        assert!(unsafe { IsWindow(ime) } != 0, "gate: the IME window survives it");
        let first_half = records.iter().position(|r| places(&r.call, id(ime), ph));
        assert!(first_half.is_some(), "gate: the first half made: {records:?}");
        let names_p = |r: &Record| matches!(r.call, Call::SetWindowPos { hwnd, .. } if hwnd == ph);
        assert!(!records.iter().any(names_p), "no call positions P: {records:?}");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Destroyed(ph))]);
        let owner = ts::owner(ime);
        assert_eq!(owed_of(fx, ime), [(id(ime), id(owner))], "its current edge owed");

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(ime, owner), "the IME window knit above its owner");
    });
}

/// **A command that activated nothing hands nothing over**: W, maximized, shown and inactive,
/// owns X, a window the application made, to which the test gives the thread's default IME
/// window; A, an unrelated window, is active throughout. `Normal` on W, recorded always on bottom
/// (kept owed in its family), with (X, W) owed: the flag change sends `SW_MAXIMIZE` to W, which
/// activates nothing; inside the knit's placement of X a window procedure on X gives the IME
/// window to A. The call activated no window, so the read-back compares the IME window's owner as
/// any member's: `Os` naming the IME window, the repair state set. Plant: an activation noted by
/// the command's kind (red: `Applied`, the IME window's new owner taken for Windows' hand-over).
#[test]
fn level_a_command_that_activated_nothing_hands_nothing_over() {
    ts::run(|fx| {
        let w = fx.window(ts::attributes(NONE).with_maximized(true));
        w.set_visible(true);
        let x = ts::raw_window(w.hwnd(), 0);
        ts::show(x);
        let a = active_window();
        let ime = unsafe { ImmGetDefaultIMEWnd(w.hwnd()) };
        unsafe { util::set_window_long(ime, GWLP_HWNDPARENT, x as isize) };
        assert!(unsafe { IsZoomed(w.hwnd()) } != 0, "gate: W maximized");
        assert_eq!(ts::owner(ime), x, "gate: X owns the IME window");
        w.set_window_level(WindowLevel::AlwaysOnBottom);
        trace::take();
        owe(fx, x, w.hwnd());
        let destruction = Destruction { reown: Some((ime, a)), below: false, victim: NONE };
        let data = &destruction as *const Destruction as usize;
        unsafe { SetWindowSubclass(x, Some(destroy_at_changed), 1, data) };

        trace::start();
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        let maximize = |r: &Record| matches!(r.call, Call::ShowWindow { hwnd, command }
            if hwnd == id(w.hwnd()) && command == SW_MAXIMIZE);
        assert!(records.iter().any(maximize), "gate: `SW_MAXIMIZE` sent: {records:?}");
        assert_eq!(unsafe { GetActiveWindow() }, a, "gate: A still active");
        assert_eq!(ts::owner(ime), a, "gate: the procedure gave the IME window to A");
        assert_eq!(outcomes(&records), [Outcome::Failed(Failure::Owner(id(ime)))]);
        assert!(w.state().owner_repair, "the repair state set");
    });
}

/// **A failed call sets its repair state, also after a call made inside it ended clean**: W owns
/// P, a window the application made, both ordinary. `AlwaysOnTop` on W: inside W's band call, the
/// call's first write, a window procedure on W makes the same request, which bands P, knits it and
/// ends clean, clearing the repair state; then the outer call's band call on P is made to fail. The
/// outer call fails with its repair state set. Plant: the repair state not set again at a failed
/// write (red: clear after the failed call).
#[test]
fn level_a_failed_call_sets_the_repair_state_after_a_nested_clean_call() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let p = ts::raw_window(w.hwnd(), 0);
        ts::show(p);
        let data = &w as *const Window as usize;
        unsafe { SetWindowSubclass(w.hwnd(), Some(request_inside), 1, data) };
        let ph = id(p);
        let bands_of_p = Cell::new(0);
        trace::start();
        trace::fail_when(move |call| {
            let banded = matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == ph && after == HWND_TOPMOST as isize);
            banded && {
                bands_of_p.set(bands_of_p.get() + 1);
                bands_of_p.get() == 2
            }
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        let outcomes = outcomes(&trace::take());
        assert_eq!(outcomes, [Outcome::Applied, Outcome::Failed(Failure::Band(ph))], "gate");
        assert!(w.state().owner_repair, "the failed call's repair state set");
    });
}

/// A window procedure of the application's, as a subclass, that makes an equal `AlwaysOnTop`
/// request on the window `data` points to inside its window's first `WM_WINDOWPOSCHANGED`, then
/// removes itself.
unsafe extern "system" fn request_inside(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_WINDOWPOSCHANGED {
        unsafe { RemoveWindowSubclass(hwnd, Some(request_inside), id) };
        let w = unsafe { &*(data as *const Window) };
        w.set_window_level(WindowLevel::AlwaysOnTop);
    }
    result
}

/// **An owed bottom level is applied at the end of any flag change**: an unowned always-on-bottom
/// window at the bottom, visible, is lifted by a call of the application's, which owes the level
/// again; a flag change that neither moves nor shows it (resizable off: the styles and the frame
/// refresh, with `SWP_NOZORDER`) ends with its bottom step, and the window is at the bottom again,
/// owing nothing. Plant: the step only at the end of a change that moved or showed the window (red:
/// still lifted, the level still owed).
#[test]
fn level_an_owed_bottom_level_is_applied_at_any_flag_change() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::AlwaysOnBottom);
        w.set_visible(true);
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        w.set_window_level(WindowLevel::AlwaysOnBottom);
        let names = [("W", w.hwnd()), ("X", x)];
        let gate = ts::labelled_order(&names);
        assert!(ts::at_bottom(w.hwnd()) && !w.state().bottom_owed, "gate: at the bottom: {gate}");
        unsafe { SetWindowPos(w.hwnd(), HWND_TOP, 0, 0, 0, 0, NOZ) };
        assert!(w.state().bottom_owed && ts::above(w.hwnd(), x), "gate: lifted, the level owed");

        trace::start();
        w.set_resizable(false);
        let records = trace::take();
        assert_eq!(bottom_calls(&records, w.hwnd()), 1, "the bottom step ran: {records:?}");
        let order = ts::labelled_order(&names);
        assert!(ts::at_bottom(w.hwnd()) && !w.state().bottom_owed, "at the bottom: {order}");
    });
}

// ---------------------------------------------------------------------------------------------
// The level path's calls, as the recording seam sees them
// ---------------------------------------------------------------------------------------------

/// The windows `root` owns on the calling thread's desktop, directly or through others, with
/// `root`: the only windows the level path may position.
pub(super) fn family_of(root: HWND) -> Vec<isize> {
    let order = ts::z_order();
    let mut family = vec![root];
    let mut i = 0;
    while i < family.len() {
        let owner = family[i];
        family.extend(order.iter().copied().filter(|&h| ts::owner(h) == owner));
        i += 1;
    }
    family.into_iter().map(id).collect()
}

/// Every check of the trace of one level call on `w`, whose owner is `owner`.
fn assert_level_trace(records: &[Record], w: HWND, owner: HWND) {
    // No `HWND_TOP` with `SWP_NOZORDER` clear, anywhere in the request: "To use SetWindowPos to
    // bring a window to the top, the process that owns the window must have SetForegroundWindow
    // permission". The frame refresh passes `hWndInsertAfter` 0, `HWND_TOP`'s value, with
    // `SWP_NOZORDER`, which ignores it.
    for record in records {
        if let Call::SetWindowPos { after, flags, .. } = record.call {
            let top = after == HWND_TOP as isize && flags & SWP_NOZORDER == 0;
            assert!(!top, "an HWND_TOP call: {record:?}");
        }
    }
    let family = family_of(w);
    let at = |pick: &dyn Fn(&Call) -> bool| records.iter().position(|r| pick(&r.call)).unwrap();
    // The level call's two parts: its bands and knit, and its end (the bottom level and the
    // read-back); the flag change's own calls come between them.
    let begin = at(&|call| *call == Call::Mark("reconcile"));
    let middle = at(&|call| *call == Call::Mark("reconcile end"));
    let finish = at(&|call| *call == Call::Mark("level end"));
    let end = at(&|call| matches!(call, Call::Outcome(_)));
    for record in records[begin..middle].iter().chain(&records[finish..end]) {
        match record.call {
            Call::GetWindow { command, .. } => assert_eq!(command, GW_OWNER, "{record:?}"),
            Call::ShowWindow { .. } => panic!("the level path shows nothing: {record:?}"),
            Call::SetWindowPos { hwnd, after, flags } => {
                assert!(family.contains(&hwnd), "{hwnd:x} outside the family {family:x?}");
                assert_ne!(hwnd, id(owner), "the owner is never named");
                assert_ne!(after, id(owner), "the owner is never named");
                assert_ne!(flags & SWP_NOACTIVATE, 0, "{record:?}");
                if after == HWND_BOTTOM as isize {
                    assert_eq!(hwnd, id(w), "only W goes to the bottom");
                    assert_eq!(flags, NOZ, "the bottom call moves W alone: {record:?}");
                } else {
                    assert_eq!(flags, NOZ, "a band or knit call: {record:?}");
                    let named = after == HWND_TOPMOST as isize
                        || after == HWND_NOTOPMOST as isize
                        || family.contains(&after);
                    assert!(named, "{after:x} outside the family {family:x?}");
                }
            },
            _ => {},
        }
    }
}

/// **The level path's trace**: no z-order read (only `GW_OWNER`), no window outside the family,
/// never the owner, `SWP_NOACTIVATE` on every call, [`NOZ`] on every band and knit call, no
/// `ShowWindow`, and no `SetWindowPos` with `HWND_TOP` and `SWP_NOZORDER` clear anywhere in the
/// request, the frame refresh's `HWND_TOP` value with `SWP_NOZORDER` in it. Plants: a z-order walk
/// added back; W placed in the level path (red: the owner named); the band call without
/// `SWP_NOACTIVATE`; an `HWND_TOP` call with `SWP_NOZORDER` clear in the flag change (red even
/// when it moves nothing).
#[test]
fn level_trace_names_only_the_family() {
    ts::run(|fx| {
        let o = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, o.hwnd(), WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = window(fx, p, WindowLevel::Normal);
        let x = ts::raw_window(NONE, 0);
        o.set_visible(true);
        w.set_visible(true);
        ts::show(p);
        q.set_visible(true);
        ts::show(x);
        trace::start();
        for level in [WindowLevel::AlwaysOnTop, WindowLevel::Normal, WindowLevel::AlwaysOnTop] {
            w.set_window_level(level);
            let records = trace::take();
            assert!(!order_calls(&records).is_empty(), "gate: {level:?} wrote");
            let refresh = positions(&records).iter().any(|&(h, after, flags)| {
                h == id(w.hwnd()) && after == HWND_TOP as isize && flags & SWP_NOZORDER != 0
            });
            assert!(refresh, "gate: {level:?}: the frame refresh's HWND_TOP value, SWP_NOZORDER");
            assert_level_trace(&records, w.hwnd(), o.hwnd());
        }
        assert_bands(&[("O", o.hwnd(), false), ("X", x, false), ("Q", q.hwnd(), true)]);
    });
}

/// **Every bottom call carries [`NOZ`]**: the creation's and the bottom step's at a level request
/// and at a show, so the window goes to the bottom alone. Plant: the bottom call without
/// `SWP_NOOWNERZORDER`.
#[test]
fn level_trace_every_bottom_call_moves_the_window_alone() {
    ts::run(|fx| {
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        trace::start();
        let w = fx.window(ts::attributes(NONE).with_window_level(WindowLevel::AlwaysOnBottom));
        w.set_visible(true);
        w.set_window_level(WindowLevel::Normal);
        w.set_window_level(WindowLevel::AlwaysOnBottom);
        let records = trace::take();
        let bottom: Vec<u32> = order_calls(&records)
            .into_iter()
            .filter(|&(_, after, _)| after == HWND_BOTTOM as isize)
            .map(|(_, _, flags)| flags)
            .collect();
        assert!(bottom.len() >= 2, "gate: the creation's call and the bottom step's: {bottom:x?}");
        assert!(bottom.iter().all(|&flags| flags == NOZ), "{bottom:x?}");
    });
}

/// **A `CHILD` window's level in the trace**: its creation, at each level, hidden and visible,
/// makes no `SetWindowPos` with an insert-after constant (a new child window stands at the bottom
/// of its siblings, and always on top comes from its creation style); a level request that changes
/// its masked level makes today's single call, `SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE |
/// SWP_NOACTIVATE`, and an equal request none. Plant: a call for a `CHILD` window's creation-time
/// level (red: `HWND_BOTTOM` or `HWND_TOPMOST` at its creation).
#[test]
fn level_trace_a_child_window_makes_today_s_single_call() {
    ts::run(|fx| {
        let parent = window(fx, NONE, WindowLevel::Normal);
        parent.set_visible(true);
        let handle = rwh_06::Win32WindowHandle::new(
            std::num::NonZeroIsize::new(parent.hwnd() as isize).unwrap(),
        );
        let raw = Some(rwh_06::RawWindowHandle::Win32(handle));
        let (normal, top, bottom) =
            (WindowLevel::Normal, WindowLevel::AlwaysOnTop, WindowLevel::AlwaysOnBottom);
        let after = |level| match level {
            WindowLevel::AlwaysOnTop => HWND_TOPMOST as isize,
            WindowLevel::AlwaysOnBottom => HWND_BOTTOM as isize,
            WindowLevel::Normal => HWND_NOTOPMOST as isize,
        };
        for level in [normal, top, bottom] {
            for visible in [false, true] {
                let case = format!("created {level:?}, visible {visible}");
                trace::start();
                let attributes = ts::attributes(NONE).with_window_level(level);
                let attributes = attributes.with_visible(visible);
                let child = fx.window(unsafe { attributes.with_parent_window(raw) });
                let records = trace::take();
                assert!(child.state().window_flags.contains(WindowFlags::CHILD), "gate: a child");
                assert!(order_calls(&records).is_empty(), "{case}: its creation: {records:?}");
                let mut current = level;
                for request in [normal, top, top, bottom, bottom, normal, normal] {
                    child.set_window_level(request);
                    let calls = order_calls(&trace::take());
                    let want = if request == current {
                        vec![]
                    } else {
                        vec![(id(child.hwnd()), after(request), SINGLE_CALL)]
                    };
                    assert_eq!(calls, want, "{case}: {current:?} to {request:?}");
                    current = request;
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------
// The level path with a paused thread's windows
// ---------------------------------------------------------------------------------------------

/// Asserts that a call returned under the bound within which nothing waits on another thread.
#[track_caller]
pub(super) fn assert_no_wait(what: &str, call: impl FnOnce()) {
    let took = ts::timed(call);
    assert!(took < ts::NO_WAIT, "{what} took {took:?}");
}

/// **A level change under a paused owner does not wait**: W's owner is of a paused thread:
/// `set_window_level` returns within 100 ms, with W shown and with W hidden (the kept hide runs
/// then). Plant: no `NOZ` (red: the group move waits).
#[test]
fn xthread_a_level_change_under_a_paused_owner_does_not_wait() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread (4)", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = ft.window(NONE, 0);
        ft.show(o);
        let w = window(fx, o, WindowLevel::Normal);
        w.set_visible(true);
        for shown in [true, false] {
            if !shown {
                w.set_visible(false);
            }
            let paused = ft.pause();
            for level in [WindowLevel::AlwaysOnTop, WindowLevel::Normal, WindowLevel::AlwaysOnTop] {
                assert_no_wait(&format!("{level:?}, shown {shown}"), || w.set_window_level(level));
            }
            drop(paused);
            assert!(ts::topmost(w.hwnd()) && !ts::topmost(o), "shown {shown}");
            w.set_window_level(WindowLevel::Normal);
        }
    });
}

/// What the race seam made between the family test and the bottom call: a shown and a hidden
/// window of a paused second thread that W owns, the shown one's band and place against an
/// unrelated witness window then, the pause, and when the seam ended.
struct Race {
    shown: HWND,
    hidden: HWND,
    /// W was above the witness then.
    w_above: bool,
    topmost: bool,
    above_witness: bool,
    _paused: ts::Paused,
    at: Instant,
}

/// Arms the race seam: at the next bottom call, the second thread makes W own a shown and a hidden
/// window, then is paused: the race with windows W comes to own after its family test.
fn arm_race(ft: &Rc<ForeignThread>, witness: HWND) -> Rc<RefCell<Option<Race>>> {
    let race = Rc::new(RefCell::new(None));
    let (ft, made) = (ft.clone(), race.clone());
    trace::at_mark("bottom call", move |w| {
        let shown = ft.window(w, 0);
        ft.show(shown);
        let hidden = ft.window(w, 0);
        let (topmost, above_witness) = (ts::topmost(shown), ts::above(shown, witness));
        let w_above = ts::above(w, witness);
        let _paused = ft.pause();
        let at = Instant::now();
        let race = Race { shown, hidden, w_above, topmost, above_witness, _paused, at };
        *made.borrow_mut() = Some(race);
    });
    race
}

/// Asserts what the bottom call did with the race seam's windows, and ends the pause.
#[track_caller]
fn assert_race(
    case: &str,
    w: HWND,
    race: &RefCell<Option<Race>>,
    witness: HWND,
    ft: &ForeignThread,
) {
    let race = race.borrow_mut().take().expect("the seam ran");
    let took = race.at.elapsed();
    assert!(took < ts::NO_WAIT, "{case}: the bottom call took {took:?}");
    assert_eq!(ts::owner(race.shown), w, "{case}: gate: W owns the window");
    assert!(race.w_above, "{case}: gate: W started above the witness");
    assert!(ts::at_bottom(w) && ts::above(witness, w), "{case}: W at the bottom, below it");
    assert!(ts::above(race.shown, w), "{case}: the owned window above W");
    assert_eq!(ts::topmost(race.shown), race.topmost, "{case}: its band unchanged");
    let above_witness = ts::above(race.shown, witness);
    assert_eq!(above_witness, race.above_witness, "{case}: its place against the witness");
    let (shown, hidden) = (race.shown, race.hidden);
    drop(race);
    ft.destroy(shown);
    ft.destroy(hidden);
}

/// **The bottom call moves W alone** (`SWP_NOOWNERZORDER`): W comes to own a shown and a hidden
/// window of a paused second thread between its family test and its bottom call, at creation and at
/// a level request, W starting above an unrelated witness window. Each call succeeds and returns
/// within 100 ms, W at the bottom below the witness, the owned window above it, with its band and
/// its place against the witness unchanged. Plant: the bottom call without `SWP_NOOWNERZORDER`
/// (red: it waits on the paused thread).
#[test]
fn xthread_a_bottom_call_does_not_wait_on_a_window_it_owns() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread bottom call", Duration::from_secs(20));
        let ft = Rc::new(ForeignThread::new(fx.desktop));
        let witness = ts::raw_window(NONE, 0);
        ts::show(witness);

        let race = arm_race(&ft, witness);
        let attributes = ts::attributes(NONE).with_window_level(WindowLevel::AlwaysOnBottom);
        let c7 = fx.window(attributes);
        assert!(!c7.state().bottom_owed, "creation: the call succeeded");
        assert_race("creation", c7.hwnd(), &race, witness, &ft);

        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let race = arm_race(&ft, witness);
        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnBottom);
        assert_eq!(outcome(), Outcome::Applied, "the level path: the call succeeded");
        assert_race("the level path", w.hwnd(), &race, witness, &ft);
    });
}

/// **A level change shows nothing and does not wait**: a level change on a visible W in a family
/// with a paused thread's window: no show, and no wait. Plant: `apply_diff`'s show at a level-only diff (red: a `ShowWindow`, and a wait).
#[test]
fn xthread_a_level_change_shows_nothing_and_does_not_wait() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread (5)", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        w.set_visible(true);
        let h = ft.window(w.hwnd(), 0);
        ft.show(h);
        trace::start();
        let paused = ft.pause();
        for level in [WindowLevel::AlwaysOnBottom, WindowLevel::AlwaysOnTop, WindowLevel::Normal] {
            assert_no_wait(&format!("{level:?}"), || w.set_window_level(level));
        }
        assert_eq!(shows(&trace::take()), 0, "no show at a level change");
        drop(paused);
    });
}

/// **A promotion of W over an independently topmost P that owns a foreign window**, by the level
/// path: declined, and W not above P. Plants: the foreign rule removed (red: W promoted above P); a
/// check of W alone.
#[test]
fn xthread_a_promotion_over_a_window_owning_a_foreign_window_is_declined() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread promotion", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), WS_EX_TOPMOST);
        let h = ft.window(p, WS_EX_TOPMOST);
        w.set_visible(true);
        ts::show(p);
        ft.show(h);
        let paused = ft.pause();
        trace::start();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::AlwaysOnTop));
        let records = trace::take();
        assert!(matches!(outcomes(&records)[..], [Outcome::DeclinedWhole(_)]), "{records:?}");
        assert!(order_calls(&records).is_empty());
        assert!(!ts::topmost(w.hwnd()) && ts::above(p, w.hwnd()), "W not above P");
        drop(paused);
    });
}

/// **A level promotion of W declined for a placement only**: x, owned by W, with its own topmost
/// level and a topmost foreign window. Nothing is written and the repair state stays clear; once
/// the foreign window closes, an equal request promotes W and knits x above it. It pins the
/// outcome: a call that does not demote W is declined whole when anything is declined, so the
/// declined placement alone declines it, and the knit closure's removal is red on
/// `a_declined_placement_declines_its_owners_placement` and the `None` pins
/// (`xthread_none_declines_a_promotion_over_a_topmost_member_s_foreign_window` among them).
#[test]
fn xthread_a_promotion_declined_for_a_placement_is_applied_once_unblocked() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread placement", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let x = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        let h = ft.window(x.hwnd(), WS_EX_TOPMOST);
        w.set_visible(true);
        x.set_visible(true);
        ft.show(h);
        let paused = ft.pause();
        trace::start();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::AlwaysOnTop));
        let records = trace::take();
        assert!(matches!(outcomes(&records)[..], [Outcome::DeclinedWhole(_)]), "{records:?}");
        assert!(order_calls(&records).is_empty(), "nothing written");
        assert!(!w.state().owner_repair);
        assert!(!ts::topmost(w.hwnd()));
        drop(paused);

        ft.destroy(h);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(w.hwnd()) && ts::knit_above(x.hwnd(), w.hwnd()));
    });
}

/// **A demotion with an owed pair declined**: W (to be on top) owns P^ (its own level), which owns
/// x (inheriting). W's promotion with x's placement made to fail leaves every pair of its family
/// owed, (x, P) unknit; only then does x open a topmost foreign window. W set normal: W demoted,
/// (P, W) across the bands and dropped, (x, P) declined and still owed; the call warns and clears
/// the repair state. Once the window closes an equal request knits (x, P), and a further call is a
/// no-op. Plants: a failed call's knits not owed (red: (x, P) never knit); owed work cleared by a
/// successful read-back (red: the same); a decline set without owed placements (red: x placed over
/// its foreign window).
#[test]
fn xthread_a_demotion_keeps_a_declined_owed_pair() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread owed pair", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        let x = ts::raw_window(p.hwnd(), 0);
        w.set_visible(true);
        p.set_visible(true);
        ts::show(x);
        let (xh, ph) = (id(x), id(p.hwnd()));
        trace::start();
        trace::fail_when(move |call| places(call, xh, ph));
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(xh, ph)), "gate");
        assert!(w.state().owner_repair, "a failed write keeps the repair state");
        assert_eq!(owed_of(fx, x), [(xh, ph)], "every pair owed");
        assert_eq!(owed_of(fx, p.hwnd()), [(ph, id(w.hwnd()))], "every pair owed");
        let h = ft.window(x, WS_EX_TOPMOST);
        ft.show(h);

        let paused = ft.pause();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::Normal));
        let records = trace::take();
        let declined = Declined { promotions: vec![], placements: vec![xh] };
        assert_eq!(outcomes(&records), [Outcome::Blocked(declined)]);
        assert!(!order_calls(&records).iter().any(|&(h, ..)| h == xh), "x never positioned");
        assert!(!w.state().owner_repair, "the read-back clears the repair state");
        assert_eq!(owed_of(fx, x), [(xh, ph)], "still owed");
        assert!(owed_of(fx, p.hwnd()).is_empty(), "across the bands: dropped");
        assert_bands(&[("W", w.hwnd(), false), ("P", p.hwnd(), true), ("x", x, true)]);
        drop(paused);

        ft.destroy(h);
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(x, p.hwnd()), "(x, P) knit");
        assert!(owed_of(fx, x).is_empty());
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Unchanged);
    });
}

/// **A failed call's knits survive a window leaving the family** (the level path's form): W owns P
/// (its own level) owns x; W's promotion fails at x's placement, so every pair is owed; x opens a
/// foreign window; P leaves W's family (its owner removed). Once the window closes, P's own call
/// knits x above P, though W's call left the pair. Plant: a failed call's undone knits kept on the
/// called window only (red: x never knit).
#[test]
fn xthread_a_failed_call_s_knits_survive_a_window_leaving_the_family() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread leaving", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        let x = ts::raw_window(p.hwnd(), 0);
        w.set_visible(true);
        p.set_visible(true);
        ts::show(x);
        let (xh, ph) = (id(x), id(p.hwnd()));
        trace::start();
        trace::fail_when(move |call| places(call, xh, ph));
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Place(xh, ph)), "gate");
        let h = ft.window(x, WS_EX_TOPMOST);
        ft.show(h);
        unown(p.hwnd());
        assert!(ts::owner(p.hwnd()).is_null(), "gate: P left W's family");
        ft.destroy(h);

        p.set_window_level(WindowLevel::AlwaysOnTop);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        assert!(order_calls(&records).contains(&(xh, ph, NOZ)), "{:?}", order_calls(&records));
        assert!(ts::knit_above(x, p.hwnd()));
        assert!(owed_of(fx, x).is_empty());
        assert!(owed_of(fx, p.hwnd()).is_empty(), "P's old edge dropped: its owner changed");
    });
}

/// **Calls that change nothing**: a level call declined whole, with owed edges present, leaves
/// the owed table as it was, adding and dropping nothing: W owns P and a window of another thread,
/// and the table holds (P, W), (P, A), whose recorded owner A is not P's owner now, which a call on
/// W that ran would drop, and (Q, W), whose window is outside W's family. Plant: owed work filtered
/// or stored by a call declined whole (red: (P, A) dropped).
#[test]
fn xthread_a_call_declined_whole_leaves_the_owed_table() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let a = ts::raw_window(NONE, 0);
        let q = ts::raw_window(NONE, 0);
        let h = ft.window(w.hwnd(), 0);
        owe(fx, p, w.hwnd());
        // P's edge above the owner it had before: in W's family, the edge goes at a call that runs.
        owe(fx, p, a);
        // An edge whose window is outside W's family: no call on W touches it.
        owe(fx, q, w.hwnd());
        let before = table(fx).edges();
        assert_eq!(before.len(), 3, "gate: three edges owed");
        trace::start();
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: declined whole");
        assert_eq!(table(fx).edges(), before);

        // The control: once the window of the other thread is gone, the same call runs, and drops
        // (P, A) with the edge it makes.
        ft.destroy(h);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied, "gate: the call runs");
        assert_eq!(table(fx).edges(), [(id(q), id(w.hwnd()))], "gate: (P, A) dropped by a call");
    });
}

/// **Blocked work stops a steady-band level call**: W owns P and Q; (P, W) is owed and blocked by
/// P's worker window; Q has its own on-top level and is still ordinary after a failed call. An
/// equal `Normal` on W, which leaves W's band as it is, writes nothing, Q stays ordinary, and the
/// call is declined whole. After the worker closes, the next equal request promotes Q and knits P.
/// Plant: only a promotion of W declined whole (red: Q promoted while P's worker is open).
#[test]
fn xthread_blocked_work_stops_a_steady_band_level_call() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread steady band", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let q = window(fx, w.hwnd(), WindowLevel::Normal);
        w.set_visible(true);
        ts::show(p);
        q.set_visible(true);
        let qh = id(q.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == qh && after == HWND_TOPMOST as isize)
        });
        q.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(qh)), "gate");
        assert!(!ts::topmost(q.hwnd()), "gate: Q ordinary with its own on-top level");
        owe(fx, p, w.hwnd());
        let h = ft.window(p, 0);
        ft.show(h);

        let paused = ft.pause();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::Normal));
        let records = trace::take();
        let declined = Declined { promotions: vec![], placements: vec![id(p)] };
        assert_eq!(outcomes(&records), [Outcome::DeclinedWhole(declined)]);
        assert!(order_calls(&records).is_empty(), "nothing written");
        assert!(!ts::topmost(q.hwnd()), "Q stays ordinary");
        assert_eq!(owed_of(fx, p), [(id(p), id(w.hwnd()))], "still owed");
        drop(paused);

        ft.destroy(h);
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(q.hwnd()), "Q promoted");
        assert!(ts::knit_above(p, w.hwnd()) && owed_of(fx, p).is_empty(), "P knit");
    });
}

/// **A stale decline is not stored** (the level path's form): W, ordinary, gets an equal request;
/// P, owned by it, has its own on-top level but is ordinary, and x, owned by P, is topmost on its
/// own with a topmost foreign window. The first round declines (x, P) and, closing under the knit,
/// P's promotion; the final round finds (x, P) across the bands. The call, which leaves W's band
/// as it is, is declined whole naming P's promotion, and owes nothing; once the window closes, an
/// equal request promotes P and knits x above it. Plant: the decline set taken from the first
/// round (red: x named, and an owed entry for x).
#[test]
fn xthread_a_stale_decline_is_not_stored() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        unsafe { SetWindowPos(p.hwnd(), HWND_NOTOPMOST, 0, 0, 0, 0, NOZ) };
        let x = ts::raw_window(p.hwnd(), WS_EX_TOPMOST);
        let h = ft.window(x, WS_EX_TOPMOST);
        assert_bands(&[("P", p.hwnd(), false), ("x", x, true)]);

        trace::start();
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        let declined = Declined { promotions: vec![id(p.hwnd())], placements: vec![] };
        assert_eq!(outcomes(&records), [Outcome::DeclinedWhole(declined)]);
        assert!(order_calls(&records).is_empty());
        assert!(owed_of(fx, x).is_empty(), "nothing owed");

        ft.destroy(h);
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        assert!(ts::topmost(p.hwnd()) && ts::knit_above(x, p.hwnd()));
    });
}

/// **A demotion of W with a member's promotion blocked**: a level promotion of W fails on x's
/// band (x has its own on-top level), leaving x ordinary under a topmost W with the repair state
/// set; x opens a foreign window; W set normal: W demoted, x left ordinary, the call warns; once
/// the window closes an equal request promotes x. Plant: declining a demotion (red: W kept
/// topmost).
#[test]
fn xthread_a_demotion_with_a_blocked_member_promotion() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread blocked member", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let x = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        w.set_visible(true);
        x.set_visible(true);
        // x ordinary with its own on-top level.
        unsafe { SetWindowPos(x.hwnd(), HWND_NOTOPMOST, 0, 0, 0, 0, NOZ) };
        assert!(!ts::topmost(x.hwnd()), "gate: x ordinary");
        let xh = id(x.hwnd());
        trace::start();
        trace::fail_when(move |call| {
            matches!(*call, Call::SetWindowPos { hwnd, after, .. }
                if hwnd == xh && after == HWND_TOPMOST as isize)
        });
        w.set_window_level(WindowLevel::AlwaysOnTop);
        trace::heal();
        assert_eq!(outcome(), Outcome::Failed(Failure::Band(xh)), "gate");
        assert!(ts::topmost(w.hwnd()) && !ts::topmost(x.hwnd()));
        let h = ft.window(x.hwnd(), 0);
        ft.show(h);

        let paused = ft.pause();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::Normal));
        let records = trace::take();
        assert!(matches!(outcomes(&records)[..], [Outcome::Blocked(_)]), "{records:?}");
        assert_bands(&[("W", w.hwnd(), false), ("x", x.hwnd(), false)]);
        assert!(!w.state().owner_repair);
        drop(paused);

        ft.destroy(h);
        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("x", x.hwnd(), true)]);
        assert!(owed_of(fx, x.hwnd()).is_empty(), "across the bands: dropped");
    });
}

/// **An owed entry of an edge below the called window**: (x, P) owed; P promoted by its own level
/// call, which knits (x, P) and drops the entry; W's next equal request sends no `SetWindowPos`.
/// Plant: a made placement not dropped (red: W knits it again).
#[test]
fn xthread_an_owed_entry_is_dropped_when_made() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = window(fx, w.hwnd(), WindowLevel::Normal);
        let x = ts::raw_window(p.hwnd(), 0);
        w.set_visible(true);
        p.set_visible(true);
        ts::show(x);
        owe(fx, x, p.hwnd());

        trace::start();
        p.set_window_level(WindowLevel::AlwaysOnTop);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::knit_above(x, p.hwnd()));
        assert!(owed_of(fx, x).is_empty(), "dropped when made");

        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Unchanged]);
        assert!(positions(&records).is_empty(), "{:?}", positions(&records));
    });
}

/// **An owed placement whose windows fall into different bands**: (P, W) owed; P gets its own
/// topmost level over an ordinary W while its foreign window is open (declined), then the window
/// closes; W's next call promotes P and drops the entry, and a further call is a no-op. Plant:
/// owed work kept across the bands (red: the entry stays).
#[test]
fn xthread_an_owed_placement_across_the_bands_is_dropped() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = window(fx, w.hwnd(), WindowLevel::Normal);
        let h = ft.window(p.hwnd(), 0);
        w.set_visible(true);
        p.set_visible(true);
        owe(fx, p.hwnd(), w.hwnd());

        trace::start();
        p.set_window_level(WindowLevel::AlwaysOnTop);
        assert!(matches!(outcome(), Outcome::DeclinedWhole(_)), "gate: P's level declined");
        assert_eq!(owed_of(fx, p.hwnd()).len(), 1, "a call declined whole drops nothing");
        ft.destroy(h);

        w.set_window_level(WindowLevel::Normal);
        assert_eq!(outcome(), Outcome::Applied);
        assert!(ts::topmost(p.hwnd()), "P promoted by its own level");
        assert!(owed_of(fx, p.hwnd()).is_empty(), "the entry dropped");
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Unchanged]);
        assert!(positions(&records).is_empty());
    });
}

/// **An owed edge whose window is the called window is out of that call's reach**: W's own
/// placement above its owner O, owed, neither keeps W's call from being a no-op nor blocks it; a
/// call on O makes it. Plant: the called window's own edge counted as owed work (red: W's call
/// writes, or places W).
#[test]
fn level_an_owed_edge_of_the_called_window_is_made_by_its_owner_s_call() {
    ts::run(|fx| {
        let o = window(fx, NONE, WindowLevel::Normal);
        let w = window(fx, o.hwnd(), WindowLevel::Normal);
        o.set_visible(true);
        w.set_visible(true);
        owe(fx, w.hwnd(), o.hwnd());

        trace::start();
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Unchanged], "a no-op");
        assert!(positions(&records).is_empty(), "{:?}", positions(&records));
        assert_eq!(owed_of(fx, w.hwnd()), [(id(w.hwnd()), id(o.hwnd()))], "still owed");

        o.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        assert!(order_calls(&records).contains(&(id(w.hwnd()), id(o.hwnd()), NOZ)));
        assert!(ts::knit_above(w.hwnd(), o.hwnd()) && owed_of(fx, w.hwnd()).is_empty());
    });
}

/// **An entry goes when its recorded owner is destroyed**, though its window lives on under
/// another owner: by the subclass of an owner winit did not create, and at the `WM_NCDESTROY` of a
/// winit owner. Plant: entries dropped only by the destruction of their window (red: the edge
/// outlives its recorded owner).
#[test]
fn level_an_entry_goes_when_its_recorded_owner_is_destroyed() {
    ts::run(|fx| {
        let w = window(fx, NONE, WindowLevel::Normal);
        // x owed above `recorded`, then re-owned to W, so it outlives its recorded owner.
        let owed_then_reowned = |recorded: HWND| {
            let x = ts::raw_window(recorded, 0);
            owe(fx, x, recorded);
            unsafe { util::set_window_long(x, GWLP_HWNDPARENT, w.hwnd() as isize) };
            assert_eq!(ts::owner(x), w.hwnd(), "gate: re-owned");
            assert_eq!(owed_of(fx, x), [(id(x), id(recorded))], "gate: owed");
            x
        };

        let raw_owner = ts::raw_window(w.hwnd(), 0);
        let x = owed_then_reowned(raw_owner);
        ts::destroy(raw_owner);
        assert!(unsafe { IsWindow(x) } != 0, "raw: x lives");
        assert!(owed_of(fx, x).is_empty(), "raw: dropped by its recorded owner's subclass");

        let winit_owner = window(fx, w.hwnd(), WindowLevel::Normal);
        let recorded = winit_owner.hwnd();
        let x = owed_then_reowned(recorded);
        drop(winit_owner);
        let gone = ts::pump_until(|| unsafe { IsWindow(recorded) } == 0, Duration::from_secs(5));
        assert!(gone, "gate: the winit owner destroyed");
        assert!(unsafe { IsWindow(x) } != 0, "winit: x lives");
        assert!(owed_of(fx, x).is_empty(), "winit: dropped at its recorded owner's WM_NCDESTROY");
    });
}

/// **An owed placement of a window that is destroyed**: P, with its own topmost level and a
/// foreign window, owes its placement to W; P's destruction drops the entry, and W's calls neither
/// decline nor knit anything for it. Plant: owed work kept for a window that is gone.
#[test]
fn xthread_an_owed_placement_of_a_destroyed_window_is_dropped() {
    ts::run(|fx| {
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), WS_EX_TOPMOST);
        let _h = ft.window(p, WS_EX_TOPMOST);
        w.set_visible(true);
        ts::show(p);
        owe(fx, p, w.hwnd());

        ts::destroy(p);
        assert!(owed_of(fx, p).is_empty(), "dropped at P's destruction");
        trace::start();
        w.set_window_level(WindowLevel::Normal);
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Unchanged], "nothing declined");
        assert!(positions(&records).is_empty());
    });
}

/// **The demotion W^ → P^ → H^**, by the level path: nothing declined, W and P demoted with P
/// above W, and H above P. H's band afterwards is recorded: a window topmost only through P keeps
/// its band, since the demotion does not reach it. Plant: declining a demotion's placement.
#[test]
fn xthread_a_demotion_over_a_foreign_window_is_not_declined() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread demotion", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let p = ts::raw_window(w.hwnd(), 0);
        let h = ft.window(p, 0);
        w.set_visible(true);
        ts::show(p);
        ft.show(h);
        assert_bands(&[("W", w.hwnd(), true), ("P", p, true), ("H", h, true)]);

        let paused = ft.pause();
        trace::start();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::Normal));
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("P", p, false)]);
        assert!(ts::knit_above(p, w.hwnd()) && ts::above(h, p), "H above P above W");
        assert_eq!((ts::owner(h), ts::owner(p)), (p, w.hwnd()), "edges");
        let h_band = ts::topmost(h);
        let _ = writeln!(std::io::stderr(), "H topmost after its owner's demotion: {h_band}");
        drop(paused);
    });
}

/// **The demotion W^ (its own level) → Q^ (its own level) → P^ (inheriting) → H^ (foreign)**, W
/// set normal: W ordinary, nothing declined, and H stays above P.
#[test]
fn xthread_a_demotion_stops_at_an_own_level() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread own level", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let q = window(fx, w.hwnd(), WindowLevel::AlwaysOnTop);
        let p = ts::raw_window(q.hwnd(), 0);
        let h = ft.window(p, 0);
        w.set_visible(true);
        q.set_visible(true);
        ts::show(p);
        ft.show(h);
        let paused = ft.pause();
        trace::start();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::Normal));
        assert_eq!(outcome(), Outcome::Applied);
        assert_bands(&[("W", w.hwnd(), false), ("Q", q.hwnd(), true), ("P", p, true)]);
        assert!(ts::above(h, p), "H above P");
        drop(paused);
    });
}

/// **While a decline is pending, repeated level calls move no visible owned window**, even one
/// raised above unrelated windows; each is declined. Plant: a pending state that knits again at
/// every call (red: P moved under X).
#[test]
fn xthread_repeated_declined_calls_move_nothing() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread pending", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::Normal);
        let p = ts::raw_window(w.hwnd(), 0);
        let h = ft.window(w.hwnd(), 0);
        w.set_visible(true);
        ts::show(p);
        ft.show(h);
        let x = ts::raw_window(NONE, 0);
        ts::show(x);
        unsafe { SetWindowPos(p, HWND_TOP, 0, 0, 0, 0, NOZ) };
        assert!(ts::above(p, x), "gate: P raised above X");
        let paused = ft.pause();
        trace::start();
        for _ in 0..3 {
            assert_no_wait("the level call", || w.set_window_level(WindowLevel::AlwaysOnTop));
        }
        let records = trace::take();
        assert!(outcomes(&records).iter().all(|o| matches!(o, Outcome::DeclinedWhole(_))));
        assert!(order_calls(&records).is_empty());
        assert!(ts::above(p, x), "P not moved");
        drop(paused);
    });
}

/// **A window of the loop's thread owned by a foreign window that W owns is not in W's family**,
/// and the foreign window is never positioned. Plant: the family taken across a foreign window
/// (red: L demoted).
#[test]
fn xthread_the_family_stops_at_a_foreign_window() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread stop", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let w = window(fx, NONE, WindowLevel::AlwaysOnTop);
        let h = ft.window(w.hwnd(), 0);
        let l = ts::raw_window(h, 0);
        w.set_visible(true);
        ft.show(h);
        ts::show(l);
        assert!(ts::topmost(h) && ts::topmost(l), "gate: inherited");
        let paused = ft.pause();
        trace::start();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::Normal));
        let records = trace::take();
        assert_eq!(outcomes(&records), [Outcome::Applied]);
        let named = order_calls(&records)
            .iter()
            .any(|&(hwnd, after, _)| [hwnd, after].iter().any(|&n| n == id(h) || n == id(l)));
        assert!(!named, "{:?}", order_calls(&records));
        assert!(!ts::topmost(w.hwnd()) && ts::topmost(l), "L outside W's family");
        drop(paused);
    });
}

/// **A fullscreen W that is not active gets a level change in borderless fullscreen**: it is not
/// activated, and the call does not wait on its owner's paused thread. Plant: the refresh without
/// `SWP_NOACTIVATE` at every diff (red: W active).
#[test]
fn xthread_a_level_change_in_fullscreen_does_not_activate() {
    ts::run(|fx| {
        let _watchdog = ts::Watchdog::new("xthread fullscreen", Duration::from_secs(20));
        let ft = ForeignThread::new(fx.desktop);
        let o = ft.window(NONE, 0);
        ft.show(o);
        let w = window(fx, o, WindowLevel::Normal);
        w.set_visible(true);
        w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        let xa = active_window();
        let paused = ft.pause();
        assert_no_wait("the level call", || w.set_window_level(WindowLevel::AlwaysOnTop));
        assert_eq!(unsafe { GetActiveWindow() }, xa, "W not activated");
        assert!(ts::topmost(w.hwnd()));
        drop(paused);
    });
}
