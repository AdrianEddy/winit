//! A window family's bands at a level change.
//!
//! Owning a window is three facts, each set by calls that touch one window at a time: the *edge*
//! (who owns the window, `GW_OWNER`), its *band* (topmost or not) and its *place* (directly above
//! its owner, when both are in one band). Windows documents the band: "A non-topmost window can
//! own a topmost window, but the reverse cannot occur. Any window (for example, a dialog box)
//! owned by a topmost window is itself made a topmost window, to ensure that all owned windows
//! stay above their owner" (`SetWindowPos`, Remarks).
//!
//! `HWND_TOPMOST` and `HWND_NOTOPMOST` alone rely on Windows' family logic, which positions a
//! window's owner and owned windows as one group: a level change then demotes an owner, leaves
//! owned windows below their owner, and waits on any thread that owns a window of the group. Here
//! every call positions one window, with `SWP_NOOWNERZORDER` ("Does not change the owner window's
//! position in the Z order"), and the family is knit back explicitly:
//! - [`band`] puts a window in a band and reads its `WS_EX_TOPMOST` back ("A topmost window has the
//!   WS_EX_TOPMOST style");
//! - [`place`] puts a window directly above another window of its band.
//!
//! The calls name only the window, the windows of its thread it owns (directly or through them) and
//! its owner, which a level call only reads and an owner change ([`reseat`]) places the window
//! above. They never read the z-order, never activate, show or hide a window, and never position a
//! window of another thread: a promotion or placement that could leave such a window below its
//! owner, or ordinary under a topmost owner, is declined and kept owed (the foreign rule,
//! [`plan`]).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::{fmt, ptr};

use tracing::warn;
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, SetLastError, WPARAM};
use windows_sys::Win32::Graphics::Gdi::InvalidateRgn;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GET_ANCESTOR_FLAGS, GW_OWNER, GWL_EXSTYLE, GWL_USERDATA, GWLP_HWNDPARENT,
    GetAncestor, GetDesktopWindow, GetWindow, GetWindowThreadProcessId, HWND_BOTTOM, HWND_NOTOPMOST,
    HWND_TOPMOST, IsWindow, IsWindowVisible, SET_WINDOW_POS_FLAGS, SHOW_WINDOW_CMD,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SetWindowPos,
    ShowWindow, WM_NCDESTROY, WS_EX_TOPMOST,
};
use windows_sys::core::BOOL;
use winit_core::window::WindowId;

use crate::event_loop::{self, EventLoopRunner, WindowData};
use crate::util;
use crate::window_state::{WindowFlags, WindowState};

pub(crate) mod reseat;

/// The flags of every band and placement call: the window keeps its position and size, is not
/// activated, and moves alone, without its owner and owned windows.
pub(crate) const NOZ: SET_WINDOW_POS_FLAGS =
    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;

/// The flags of the bottom call ("Places the window at the bottom of the Z order"): [`NOZ`]. The
/// window goes to the bottom alone; without `SWP_NOOWNERZORDER` the call would move the windows it
/// owns with it, and wait on the threads of those windows. Nothing can be below the bottom, so
/// every window it owns stays above it.
const BOTTOM: SET_WINDOW_POS_FLAGS = NOZ;

/// The flags of the single level call of a child window, and of every window once the event loop
/// is dropped: today's call, with no read-back.
pub(crate) const SINGLE_CALL: SET_WINDOW_POS_FLAGS =
    SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;

/// The band of a window of another thread that a window of the family owns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForeignBand {
    Ordinary,
    Topmost,
    /// Its band could not be read: it counts as in every band, so the rule declines conservatively.
    Unknown,
}

impl ForeignBand {
    fn is(self, topmost: bool) -> bool {
        match self {
            ForeignBand::Ordinary => !topmost,
            ForeignBand::Topmost => topmost,
            ForeignBand::Unknown => true,
        }
    }
}

/// A family as the single-window reads before any write give it. Index 0 is the window called,
/// W; the others are the windows of W's thread that W owns, directly or through such windows,
/// parents first ("S").
#[derive(Clone, Debug, Default)]
pub(crate) struct Model {
    /// The index of each window's owner in the family (unused for W).
    pub owner: Vec<usize>,
    /// Whether each window is topmost.
    pub band: Vec<bool>,
    /// Each window's own level is always on top.
    pub own_top: Vec<bool>,
    /// The bands of the windows of other threads each window owns.
    pub foreign: Vec<Vec<ForeignBand>>,
    /// W's owner's band, without an owner `None`.
    pub owner_top: Option<bool>,
    /// Each window's placement above its owner is an owed edge: declined earlier, or left by a
    /// call that failed. For W, its placement above the owner the call names, left owed by a
    /// failed owner change to that owner: only a call naming that owner reaches it, by its
    /// placement of W, so a level call never sets it.
    pub owed: Vec<bool>,
    /// The call changes W's owner, and places W above its new owner when they share a band.
    pub owner_change: bool,
}

/// What a call does to a family: the targets, the effective targets, and the work the foreign rule
/// declines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Each window's band without the foreign rule.
    pub target: Vec<bool>,
    /// Each window's band once the declined work is left out.
    pub effective: Vec<bool>,
    /// The windows whose promotion is declined.
    pub declined_promotions: Vec<usize>,
    /// The windows whose placement above their owner is declined (0: W above the owner the call
    /// names).
    pub declined_places: Vec<usize>,
    /// The windows placed above their owner, parents first (never W).
    pub places: Vec<usize>,
    /// W is placed above the owner the call names.
    pub place_w: bool,
}

impl Plan {
    /// Whether the call declines any work.
    pub fn declines(&self) -> bool {
        !self.declined_promotions.is_empty() || !self.declined_places.is_empty()
    }
}

/// The targets, the effective targets and the decline set of a family.
///
/// A window that owns a window of another thread (a foreign window, owner `x`, foreign `H`) is
/// never promoted alone: `H` would keep its band, an ordinary `H` under a topmost `x` (the state
/// the documents say "cannot occur"). Nor is it positioned above its owner when `H` is in its
/// band: `x` would move alone, and could rise above `H`. A demotion is safe ("A non-topmost window
/// can own a topmost window"), and so is moving one place down, as the second window of a
/// placement. The declined promotions are closed upward (a declined promotion keeps the windows
/// above it from being promoted over it), and a declined placement keeps its owner from being
/// placed away from it in its round, and from being promoted in the next. Only the declined
/// promotions carry from one round to the next: each round works out its needed pairs and its
/// declined placements anew.
pub(crate) fn plan(m: &Model) -> Plan {
    let n = m.band.len();
    let owner = |i: usize| m.owner[i];
    let hazard = |i: usize, topmost: bool| m.foreign[i].iter().any(|band| band.is(topmost));

    // Targets: a window's own level, or its owner's band.
    let mut target = vec![false; n];
    if n > 0 {
        target[0] = m.own_top[0] || m.owner_top == Some(true);
    }
    for i in 1..n {
        target[i] = m.own_top[i] || target[owner(i)];
    }

    // Promotions, and the declined ones: those of windows that own a foreign window.
    let promotion: Vec<bool> = (0..n).map(|i| !m.band[i] && target[i]).collect();
    let mut declined: Vec<bool> =
        (0..n).map(|i| promotion[i] && !m.foreign[i].is_empty()).collect();

    let mut effective = vec![false; n];
    let mut needed = vec![false; n];
    let mut same_band = vec![false; n];
    let mut foreign_declined = vec![false; n];
    let mut placed = vec![false; n];
    // The placements the round's knit closure declined (0: W above its new owner).
    let mut closure = vec![false; n];
    let mut need_w;
    let mut foreign_declined_w;
    loop {
        // Upward closure: a declined promotion leaves no window ordinary under an owner this call
        // promotes.
        loop {
            let mut grew = false;
            for i in 1..n {
                let y = owner(i);
                if declined[i] && promotion[y] && !declined[y] {
                    declined[y] = true;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }

        // Effective targets, parents first.
        if n > 0 {
            effective[0] = if declined[0] { m.band[0] } else { target[0] };
        }
        for i in 1..n {
            effective[i] =
                if declined[i] { m.band[i] } else { m.own_top[i] || effective[owner(i)] };
        }
        let banded = |i: usize| effective[i] != m.band[i];

        // The round's pairs, worked out anew until it declines no new placement. A demoted owner
        // may stay placed above a declined window (below).
        closure.fill(false);
        loop {
            // W above the owner the call names first: on an owner change, or to finish one that
            // failed (an owed edge of W), when they share a band.
            need_w = n > 0 && (m.owner_change || m.owed[0]) && m.owner_top == Some(effective[0]);
            foreign_declined_w = need_w && hazard(0, effective[0]);
            if n > 0 {
                placed[0] = need_w && !foreign_declined_w && !closure[0];
            }

            // The needed pairs, parents first, and the placements the foreign rule declines.
            for i in 1..n {
                let y = owner(i);
                needed[i] = banded(i) || banded(y) || placed[y] || m.owed[i];
                same_band[i] = effective[i] == effective[y];
                let at_risk = needed[i] && same_band[i] && hazard(i, effective[i]);
                // A window demoted in this call, its owner perhaps too, lands "above all
                // non-topmost windows", parents first, so above its owner: a placement needed for
                // nothing else is left out, not declined.
                let skipped = at_risk && banded(i) && !effective[i] && !placed[y] && !m.owed[i];
                foreign_declined[i] = at_risk && !skipped;
                placed[i] =
                    needed[i] && same_band[i] && !skipped && !foreign_declined[i] && !closure[i];
            }

            // A declined placement of a window above its owner leaves the owner where it is: the
            // owner's own placement is declined for the rest of the round, unless this call demotes
            // it, since a demoted owner lands above its own owner and placing it could only move it
            // down.
            let mut grew = false;
            for x in 1..n {
                let y = owner(x);
                let demoted = banded(y) && !effective[y];
                if declined_place(x, &needed, &same_band, &foreign_declined, &closure)
                    && placed[y]
                    && !demoted
                {
                    closure[y] = true;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }

        // ... and keeps the owner from being promoted away from it: it joins the declined
        // promotions, for the next round.
        let mut grew = false;
        for x in 1..n {
            let y = owner(x);
            if declined_place(x, &needed, &same_band, &foreign_declined, &closure)
                && banded(y)
                && effective[y]
                && !declined[y]
            {
                declined[y] = true;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }

    // The decline set of the final round.
    let declined_promotions = (0..n).filter(|&i| declined[i]).collect();
    let mut declined_places = Vec::new();
    if need_w && (foreign_declined_w || closure[0]) {
        declined_places.push(0);
    }
    let last_round =
        |i: &usize| declined_place(*i, &needed, &same_band, &foreign_declined, &closure);
    declined_places.extend((1..n).filter(last_round));
    let places = (1..n).filter(|&i| placed[i]).collect();
    Plan {
        target,
        effective,
        declined_promotions,
        declined_places,
        places,
        place_w: n > 0 && placed[0],
    }
}

/// Whether the round declines the placement of window `i` above its owner: a needed pair in one
/// band, declined by the foreign rule or by the knit's closure.
fn declined_place(
    i: usize,
    needed: &[bool],
    same_band: &[bool],
    foreign_declined: &[bool],
    closure: &[bool],
) -> bool {
    needed[i] && same_band[i] && (foreign_declined[i] || closure[i])
}

/// Puts `x` in a band, alone (`HWND_TOPMOST` or `HWND_NOTOPMOST`, with [`NOZ`]), and reads its
/// `WS_EX_TOPMOST` back.
pub(crate) fn band(x: HWND, topmost: bool) -> bool {
    let after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
    sys::set_window_pos(x, after, NOZ)
        && sys::ex_style(x).is_some_and(|style| (style & WS_EX_TOPMOST != 0) == topmost)
}

/// What [`place`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placed {
    /// Both calls succeeded.
    Done,
    /// A call failed.
    Failed,
    /// The first call succeeded, and a window was gone after it: the second was not made.
    Gone,
}

/// Puts `x` directly above `u`, which is in its band: `x` directly below `u` ("A handle to the
/// window to precede the positioned window in the Z order"), then `u` directly below `x`. `x`
/// stands where `u` stood, and `u` is one place lower. In one band neither call can change a band.
/// The calls are made one by one, and `alive` is asked between them: a window procedure can destroy
/// `x`, `u` or a window above them during the first, and then the second, which would name them
/// again, is not made.
pub(crate) fn place(x: HWND, u: HWND, alive: impl FnOnce() -> bool) -> Placed {
    if !sys::set_window_pos(x, u, NOZ) {
        Placed::Failed
    } else if !alive() {
        Placed::Gone
    } else if !sys::set_window_pos(u, x, NOZ) {
        Placed::Failed
    } else {
        Placed::Done
    }
}

/// Every top-level window of the calling thread's desktop, with its owner and thread, in the order
/// `EnumWindows` gives: one pass, which "is more reliable than calling the GetWindow function in a
/// loop". Its order is used only for the order of a window's owned windows among themselves.
pub(crate) struct TopLevel {
    windows: Vec<TopWindow>,
}

#[derive(Clone, Copy)]
struct TopWindow {
    hwnd: HWND,
    owner: HWND,
    thread: u32,
}

impl TopLevel {
    /// The pass, or `None` if `EnumWindows` failed: then the windows it listed are not all the
    /// windows there are, and a family read from them could leave out a window of another thread
    /// that a call must not strand. A call makes no write on it.
    pub(crate) fn read() -> Option<TopLevel> {
        let windows = sys::top_level_windows()?
            .into_iter()
            .map(|hwnd| TopWindow { hwnd, owner: sys::owner(hwnd), thread: sys::thread(hwnd) })
            .collect();
        Some(TopLevel { windows })
    }

    fn owned_by(&self, owner: HWND) -> impl Iterator<Item = &TopWindow> {
        self.windows.iter().filter(move |window| window.owner == owner)
    }
}

/// Whether `w` stands alone, as a bottom level asks: it has no owner and owns no window, the
/// thread's default IME window aside. The one test of both the creation's bottom level and the
/// run-time one.
pub(crate) fn family_test(w: HWND, top: &TopLevel) -> bool {
    // Whether the thread's input method windows count as windows `w` owns. "The operating system
    // creates a default IME window for every thread", owned by one of the thread's windows, and
    // the input method's other windows are owned by it. They count if a bottom call made while the
    // window owns the default IME window, during an active composition, breaks the composition or
    // waits on another thread; a measurement of that decides. Until then they do not count.
    const IME_WINDOWS_COUNT: bool = false;

    if !sys::owner(w).is_null() {
        return false;
    }
    let mut owned = top.owned_by(w);
    let Some(only) = owned.next() else { return true };
    if IME_WINDOWS_COUNT || owned.next().is_some() || only.hwnd != sys::default_ime_window(w) {
        return false;
    }
    // The default IME window is excluded only when every window under it is of `w`'s thread: a
    // bottom call moves a window's owned windows with it, and could wait on another thread.
    let thread = sys::thread(w);
    let mut under = vec![only.hwnd];
    let mut i = 0;
    while i < under.len() {
        for window in top.owned_by(under[i]) {
            if window.thread != thread {
                return false;
            }
            if !under.contains(&window.hwnd) {
                under.push(window.hwnd);
            }
        }
        i += 1;
    }
    true
}

/// A window's state, if winit's registry (the runner's windows) lists it. Only then is its
/// `GWL_USERDATA` read.
fn winit_state(runner: &EventLoopRunner, hwnd: HWND) -> Option<Arc<Mutex<WindowState>>> {
    if !runner.is_registered(WindowId::from_raw(hwnd as usize)) {
        return None;
    }
    let data = unsafe { util::get_window_long(hwnd, GWL_USERDATA) } as *const WindowData;
    (!data.is_null()).then(|| unsafe { (*data).window_state.clone() })
}

/// A window's lifetime: a token the event loop's runner issues when it starts to track a window
/// (at the registration of a window winit made, inside its `WM_NCCREATE`, and when the band table
/// first watches a window winit did not create), and never issues again while the event loop
/// lives. A window can be destroyed while its `Window` lives on (with its owner: "The system
/// automatically destroys an owned window when its owner is destroyed"), and its handle can then
/// name another window ("because window handles are recycled the handle could even point to a
/// different window", `IsWindow`), whose user data may not be winit's at all, or a `WindowData` at
/// the address the destroyed one had. So:
/// - a call made with a window's handle establishes that the handle still names the window by
///   comparing the lifetime the runner holds for the handle with the window's own, before anything
///   is read through the handle or written to it;
/// - a destruction seen while a call is in progress is recorded with the lifetime of the window
///   destroyed, so that a newer window that reuses the handle is never taken for it.
///
/// The default is no lifetime: the runner never issues it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Lifetime(u64);

impl Lifetime {
    /// The lifetime as a message's parameters: the low half in `WPARAM`, the high half in
    /// `LPARAM`, which hold 32 bits each on a 32-bit target.
    pub(crate) fn to_message(self) -> (WPARAM, LPARAM) {
        (self.0 as u32 as WPARAM, (self.0 >> 32) as LPARAM)
    }

    /// The lifetime a message's parameters carry ([`Lifetime::to_message`]).
    pub(crate) fn from_message(wparam: WPARAM, lparam: LPARAM) -> Lifetime {
        Lifetime(u64::from(wparam as u32) | ((lparam as u64) << 32))
    }
}

/// The lifetime the runner holds now for `hwnd`: a registered winit window's, or a watched window's
/// that winit did not create; none for any other window.
fn lifetime_of(runner: &EventLoopRunner, hwnd: HWND) -> Lifetime {
    runner
        .lifetime(WindowId::from_raw(hwnd as usize))
        .or_else(|| runner.bands.watched_lifetime(hwnd))
        .unwrap_or_default()
}

/// `w`'s runner and state, once `w` is established as the window of `lifetime`: the event loop's
/// registry holds that lifetime for the handle. Only then is the handle's `GWL_USERDATA` read,
/// which is that window's `WindowData` (0 from its `WM_NCDESTROY` on). A window inside its
/// `WM_NCCREATE`, after its `WM_NCDESTROY`, or whose handle names another window now, has none. On
/// the event loop's thread only.
fn registered(
    w: HWND,
    lifetime: Lifetime,
) -> Option<(Rc<EventLoopRunner>, Arc<Mutex<WindowState>>)> {
    let runner = event_loop::thread_runner()?;
    if runner.lifetime(WindowId::from_raw(w as usize)) != Some(lifetime) {
        return None;
    }
    let data = unsafe { util::get_window_long(w, GWL_USERDATA) } as *const WindowData;
    (!data.is_null()).then(|| (runner, unsafe { (*data).window_state.clone() }))
}

/// Whether `w` is the window of `lifetime` ([`registered`]): a level request whose handle names
/// another window now records its level and writes nothing.
pub(crate) fn is_this_window(w: HWND, lifetime: Lifetime) -> bool {
    registered(w, lifetime).is_some()
}

/// Whether the event loop of the calling thread has been dropped. Its windows can outlive it, and
/// a call can still arrive on its thread; a level request then makes the single level call of a
/// child window, and none for a top-level window, with no table, no subclass and no read-back.
pub(crate) fn loop_dropped() -> bool {
    event_loop::thread_runner().is_some_and(|runner| runner.bands.dropped.get())
}

/// The windows above `x` on its owner chain within the loop's thread: the windows whose families
/// hold `x`. Single-window reads.
fn owner_chain(x: HWND) -> Vec<isize> {
    let thread = unsafe { GetCurrentThreadId() };
    let mut chain = Vec::new();
    let mut owner = sys::owner(x);
    while !owner.is_null() && !chain.contains(&(owner as isize)) && sys::thread(owner) == thread {
        chain.push(owner as isize);
        owner = sys::owner(owner);
    }
    chain
}

/// The id of the subclass that drops a window's entries at its destruction.
const FORGET_SUBCLASS: usize = 0x6261_6e64;

/// The entries a thread's level calls keep across calls, which the runner holds, one table per
/// thread:
/// - the owed placements, each on its edge: a window, and the owner it had when its placement above
///   that owner became owed. Every call reads the entries of the windows of its own family,
///   whichever window it was made on, so a pair stays owed when a window between the called window
///   and the pair leaves the family;
/// - the classifications, each under its window, one winit did not create: that window's own level
///   as a writing call worked it out, which every call whose family holds the window takes,
///   whichever window it is made on. One goes at the clean end of a call that used it, once no
///   window on its window's owner chain has its repair state set, since that window's failed call
///   can have left the bits that make a live reading ambiguous.
///
/// The table lives as long as the event loop, not a run of it: owed work survives from one
/// `run_app_on_demand` run to the next.
///
/// "Because window handles are recycled the handle could even point to a different window"
/// (`IsWindow`), so an entry is dropped when a window it names is destroyed, before its handle can
/// be reused: a winit window drops them in its `WM_NCDESTROY` handler, and a window winit did not
/// create carries a subclass, while an entry names it, that drops them at its `WM_NCDESTROY`. A
/// window destroyed while a call is in progress is also marked for that call, by its lifetime,
/// which writes no more to it or to the windows below it in its family, and gives them no entry; a
/// window that reuses its handle meanwhile has a lifetime of its own, and is not taken for it.
#[derive(Debug, Default)]
pub(crate) struct BandTable {
    entries: RefCell<Entries>,
    /// The level calls in progress.
    calls: Cell<u32>,
    /// The windows destroyed while a call is in progress, each with its lifetime.
    destroyed: RefCell<Vec<(isize, Lifetime)>>,
    /// The last lifetime issued ([`BandTable::new_lifetime`]).
    lifetimes: Cell<u64>,
    /// The event loop was dropped: the table is gone for the level path ([`loop_dropped`]).
    dropped: Cell<bool>,
}

/// An owed edge: a window, and the owner it had when its placement above that owner became owed.
type Edge = (isize, isize);

/// The entries a call reads, copied before its first USER32 call ([`BandTable::snapshot`]).
struct Snapshot {
    edges: Vec<Edge>,
    marked: Vec<Edge>,
    /// Each classified window, and its own level.
    classified: Vec<(isize, bool)>,
}

/// A claim on a classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    /// A winit window whose failed call used the classification and whose repair is still
    /// outstanding.
    Live(isize),
    /// A claim whose window was destroyed, or finished its repair without the classified window:
    /// it names no window, and stands until the classified window's family is next repaired from
    /// the stored value.
    Orphaned,
}

impl Classified {
    /// Adds `claim`, unless the classification has it: calls on one window share one claim.
    fn claim(&mut self, claim: Claim) {
        if !self.claims.contains(&claim) {
            self.claims.push(claim);
        }
    }

    /// Turns `window`'s live claim orphaned.
    fn orphan(&mut self, window: isize) {
        if let Some(at) = self.claims.iter().position(|&claim| claim == Claim::Live(window)) {
            self.claims.remove(at);
            self.claim(Claim::Orphaned);
        }
    }
}

/// A classification: a window winit did not create, its own level as a writing call worked it
/// out, and its claims.
#[derive(Debug)]
struct Classified {
    window: isize,
    own_top: bool,
    /// What keeps it while no call holds it.
    claims: Vec<Claim>,
    /// The calls in progress that use it, from their no-op gate to their end: a call made
    /// re-entrantly during one cannot end it.
    holds: u32,
}

#[derive(Debug, Default)]
struct Entries {
    edges: Vec<Edge>,
    /// The owed edges that are marked: a called window's own edge, left by a failed owner change
    /// on that window, which only a call naming that owner finishes. A level call never marks one.
    marked: Vec<Edge>,
    /// The classifications.
    classified: Vec<Classified>,
    /// The windows winit did not create that carry the subclass, each with the lifetime issued
    /// when it got it.
    watched: Vec<(isize, Lifetime)>,
}

impl Entries {
    fn names(&self, hwnd: isize) -> bool {
        self.edges.iter().any(|&(x, owner)| x == hwnd || owner == hwnd)
            || self.classified.iter().any(|entry| entry.window == hwnd)
    }

    /// Drops the marks of edges no longer owed.
    fn sync_marks(&mut self) {
        let edges = &self.edges;
        self.marked.retain(|edge| edges.contains(edge));
    }

    fn is_watched(&self, hwnd: HWND) -> bool {
        self.watched.iter().any(|&(watched, _)| watched == hwnd as isize)
    }

    /// Takes the watched windows no entry names any more.
    fn take_unnamed(&mut self) -> Vec<isize> {
        let (unnamed, named): (Vec<_>, Vec<_>) =
            self.watched.iter().partition(|&&(hwnd, _)| !self.names(hwnd));
        self.watched = named;
        unnamed.into_iter().map(|(hwnd, _)| hwnd).collect()
    }
}

impl BandTable {
    /// A lifetime the runner never issued before ([`Lifetime`]).
    pub(crate) fn new_lifetime(&self) -> Lifetime {
        let lifetime = self.lifetimes.get() + 1;
        self.lifetimes.set(lifetime);
        Lifetime(lifetime)
    }

    /// The lifetime issued when `hwnd`, a window winit did not create, got the subclass, while it
    /// carries it.
    fn watched_lifetime(&self, hwnd: HWND) -> Option<Lifetime> {
        let entries = self.entries.borrow();
        let watched = entries.watched.iter().find(|&&(watched, _)| watched == hwnd as isize);
        watched.map(|&(_, lifetime)| lifetime)
    }

    fn owed(&self, x: HWND, owner: HWND) -> bool {
        self.entries.borrow().edges.contains(&(x as isize, owner as isize))
    }

    /// A copy of the entries a call reads: the owed edges, those of them that are marked, and the
    /// classifications. A call copies them before any USER32 call, so an entry dropped during the
    /// call, at a window's destruction, is simply not found afterwards.
    fn snapshot(&self) -> Snapshot {
        let entries = self.entries.borrow();
        let classified = entries.classified.iter().map(|entry| (entry.window, entry.own_top));
        Snapshot {
            edges: entries.edges.clone(),
            marked: entries.marked.clone(),
            classified: classified.collect(),
        }
    }

    /// The owed edges, for the tests.
    #[cfg(test)]
    pub(crate) fn edges(&self) -> Vec<Edge> {
        self.entries.borrow().edges.clone()
    }

    /// Whether the owed edge of `x` above `owner` is marked, if it is owed, for the tests.
    #[cfg(test)]
    pub(crate) fn marked(&self, x: HWND, owner: HWND) -> Option<bool> {
        let edge = (x as isize, owner as isize);
        let entries = self.entries.borrow();
        entries.edges.contains(&edge).then(|| entries.marked.contains(&edge))
    }

    /// The windows that carry the subclass, for the tests.
    #[cfg(test)]
    pub(crate) fn watched(&self) -> Vec<isize> {
        self.entries.borrow().watched.iter().map(|&(hwnd, _)| hwnd).collect()
    }

    /// The classification of `window`, for the tests.
    #[cfg(test)]
    pub(crate) fn own_top(&self, window: HWND) -> Option<bool> {
        let entries = self.entries.borrow();
        let entry = entries.classified.iter().find(|entry| entry.window == window as isize);
        entry.map(|entry| entry.own_top)
    }

    /// The live claims on the classification of `window`, for the tests.
    #[cfg(test)]
    pub(crate) fn claims(&self, window: HWND) -> Option<Vec<isize>> {
        let entries = self.entries.borrow();
        let entry = entries.classified.iter().find(|entry| entry.window == window as isize)?;
        let live = |claim: &Claim| match *claim {
            Claim::Live(window) => Some(window),
            Claim::Orphaned => None,
        };
        Some(entry.claims.iter().filter_map(live).collect())
    }

    /// Whether the classification of `window` has an orphaned claim, for the tests.
    #[cfg(test)]
    pub(crate) fn orphaned(&self, window: HWND) -> Option<bool> {
        let entries = self.entries.borrow();
        let entry = entries.classified.iter().find(|entry| entry.window == window as isize)?;
        Some(entry.claims.contains(&Claim::Orphaned))
    }

    fn begin_call(&self) {
        self.calls.set(self.calls.get() + 1);
    }

    fn end_call(&self) {
        self.calls.set(self.calls.get().saturating_sub(1));
        if self.calls.get() == 0 {
            self.destroyed.borrow_mut().clear();
        }
        self.release();
    }

    /// Whether the window of `lifetime`, whose handle is `hwnd`, was destroyed during the calls in
    /// progress. A window that reuses the handle has another lifetime; no window has the default.
    fn destroyed(&self, hwnd: HWND, lifetime: Lifetime) -> bool {
        self.destroyed.borrow().contains(&(hwnd as isize, lifetime))
    }

    /// Gives every window of `windows` the subclass, before a call's first write. If one fails,
    /// the subclasses this installed are removed again, and that window is returned.
    fn install(&self, windows: &[HWND]) -> Result<(), HWND> {
        let mut installed = Vec::new();
        for &hwnd in windows {
            if self.entries.borrow().is_watched(hwnd) {
                continue;
            }
            if !self.watch(hwnd) {
                let mut entries = self.entries.borrow_mut();
                entries.watched.retain(|&(watched, _)| !installed.contains(&watched));
                drop(entries);
                for &window in &installed {
                    unwatch(window as HWND);
                }
                return Err(hwnd);
            }
            installed.push(hwnd as isize);
        }
        Ok(())
    }

    /// Owes the placement of `x` above `owner`, `marked` or not; an edge owed already keeps its
    /// mark, and a marked owing marks it. A window winit did not create (`watch`) carries the
    /// subclass first; a window that cannot (it died meanwhile, or is of another thread) is given
    /// no entry. Returns whether the edge is owed.
    pub(crate) fn owe(&self, x: (HWND, bool), owner: (HWND, bool), marked: bool) -> bool {
        let edge = (x.0 as isize, owner.0 as isize);
        if !self.owed(x.0, owner.0) {
            let watched = [x, owner].iter().all(|&(hwnd, watch)| !watch || self.watch(hwnd));
            if !watched {
                self.release();
                return false;
            }
            self.entries.borrow_mut().edges.push(edge);
        }
        let mut entries = self.entries.borrow_mut();
        if marked && !entries.marked.contains(&edge) {
            entries.marked.push(edge);
        }
        drop(entries);
        self.release();
        true
    }

    fn drop_edge(&self, x: HWND, owner: HWND) {
        let edge = (x as isize, owner as isize);
        let mut entries = self.entries.borrow_mut();
        entries.edges.retain(|&entry| entry != edge);
        entries.sync_marks();
        drop(entries);
        self.release();
    }

    /// Keeps the owed edges for which `keep` holds.
    fn retain_edges(&self, mut keep: impl FnMut(HWND, HWND) -> bool) {
        let mut entries = self.entries.borrow_mut();
        entries.edges.retain(|&(x, owner)| keep(x as HWND, owner as HWND));
        entries.sync_marks();
        drop(entries);
        self.release();
    }

    /// Keeps the classification of each window of `classification` that has none: a classification
    /// kept already is not written over. Returns the windows it stored.
    fn classify(&self, classification: &[(HWND, bool)]) -> Vec<HWND> {
        let mut stored = Vec::new();
        for &(window, own_top) in classification {
            let window_id = window as isize;
            let kept = self.entries.borrow().classified.iter().any(|e| e.window == window_id);
            if !kept && self.watch(window) {
                let entry = Classified { window: window_id, own_top, claims: Vec::new(), holds: 0 };
                self.entries.borrow_mut().classified.push(entry);
                stored.push(window);
            }
        }
        self.release();
        stored
    }

    /// Holds the classifications of `used`, which a call uses from its no-op gate to its end.
    fn hold(&self, used: &[HWND]) {
        let used: Vec<isize> = used.iter().map(|&hwnd| hwnd as isize).collect();
        let mut entries = self.entries.borrow_mut();
        for entry in entries.classified.iter_mut().filter(|entry| used.contains(&entry.window)) {
            entry.holds += 1;
        }
    }

    /// Settles the classifications at the end of a call on `caller` that used those of `used`
    /// and declined the promotions of the windows of `declined`.
    /// - On the classification of a window whose promotion it declined, a call that ends clean adds
    ///   no claim and releases none of the others' claims: it changed nothing of that window, and
    ///   the claims a failure left stay for the call that applies the promotion once the foreign
    ///   window has gone. Its own live claim there turns orphaned: its repair is done, and the next
    ///   clean call that uses the classification without declining releases it. A declining call
    ///   that ends with its repair state set claims it as any failed call.
    /// - On the others it used, a call that ends with its repair state set claims them (orphaned if
    ///   its window was destroyed during it). A call that ends clean releases its own claim, the
    ///   orphaned claims, and the live claims of windows whose families no longer hold the
    ///   classified window, read up its owner chain within the loop's thread.
    /// - On a classification it did not use, a call that ends clean turns its own live claim
    ///   orphaned: its repair is done, and the claim stands until the window's new family is
    ///   repaired from the stored value.
    ///
    /// Then the call's holds go ([`BandTable::release_holds`]).
    fn settle_claims(
        &self,
        (caller, lifetime): (HWND, Lifetime),
        used: &[HWND],
        declined: &[HWND],
        clean: bool,
    ) {
        let claim = match self.destroyed(caller, lifetime) {
            true => Claim::Orphaned,
            false => Claim::Live(caller as isize),
        };
        let caller = caller as isize;
        // The families that still hold each window, read before the table is borrowed.
        let chains: Vec<(isize, Vec<isize>)> = match clean {
            true => used.iter().map(|&x| (x as isize, owner_chain(x))).collect(),
            false => Vec::new(),
        };
        let ids = |windows: &[HWND]| windows.iter().map(|&hwnd| hwnd as isize).collect::<Vec<_>>();
        let (uses, declines) = (ids(used), ids(declined));
        let mut entries = self.entries.borrow_mut();
        for entry in &mut entries.classified {
            if declines.contains(&entry.window) {
                match clean {
                    true => entry.orphan(caller),
                    false => entry.claim(claim),
                }
                continue;
            }
            if !uses.contains(&entry.window) {
                if clean {
                    entry.orphan(caller);
                }
            } else if clean {
                let chain = chains.iter().find(|chain| chain.0 == entry.window).map(|c| &c.1);
                let covers = |window: isize| chain.is_some_and(|chain| chain.contains(&window));
                let kept =
                    |claim: &Claim| matches!(*claim, Claim::Live(w) if w != caller && covers(w));
                entry.claims.retain(kept);
            } else {
                entry.claim(claim);
            }
        }
        drop(entries);
        self.release_holds(used);
    }

    /// The holds of a call on the classifications of `used` go at its end, and a classification it
    /// leaves with no claim and no hold goes. A call whose only write was a failed detach settles
    /// with this alone: nothing moved, so it adds no claim, and the classifications it stored go.
    fn release_holds(&self, used: &[HWND]) {
        let used: Vec<isize> = used.iter().map(|&hwnd| hwnd as isize).collect();
        let mut entries = self.entries.borrow_mut();
        for entry in entries.classified.iter_mut().filter(|entry| used.contains(&entry.window)) {
            entry.holds = entry.holds.saturating_sub(1);
        }
        let gone = |entry: &Classified| {
            used.contains(&entry.window) && entry.claims.is_empty() && entry.holds == 0
        };
        entries.classified.retain(|entry| !gone(entry));
        drop(entries);
        self.release();
    }

    /// Drops every entry and removes every subclass, as the event loop is dropped, so the
    /// subclasses' reference to the table never outlives it. Windows can outlive the event loop:
    /// from then on a level request makes the single level call ([`loop_dropped`]), and no subclass
    /// is installed.
    pub(crate) fn end(&self) {
        self.dropped.set(true);
        let watched = {
            let mut entries = self.entries.borrow_mut();
            entries.edges.clear();
            entries.marked.clear();
            entries.classified.clear();
            std::mem::take(&mut entries.watched)
        };
        for (hwnd, _) in watched {
            unwatch(hwnd as HWND);
        }
    }

    /// Drops every entry that names `hwnd`, which is being destroyed with its lifetime `lifetime`:
    /// as the window of an owed edge or its recorded owner, or as a classified window; its claims
    /// are orphaned. A call in progress is told too, by the lifetime.
    pub(crate) fn forget(&self, hwnd: HWND, lifetime: Lifetime) {
        let hwnd = hwnd as isize;
        if self.calls.get() > 0 && lifetime != Lifetime::default() {
            self.destroyed.borrow_mut().push((hwnd, lifetime));
        }
        let mut entries = self.entries.borrow_mut();
        entries.edges.retain(|&(x, owner)| x != hwnd && owner != hwnd);
        entries.sync_marks();
        entries.classified.retain(|entry| entry.window != hwnd);
        // Its claims are orphaned, without its handle, which can be reused: the next clean call
        // that uses each classification releases them.
        for entry in &mut entries.classified {
            entry.orphan(hwnd);
        }
        // Its own subclass, if it has one, is removed by its procedure.
        entries.watched.retain(|&(watched, _)| watched != hwnd);
        drop(entries);
        self.release();
    }

    /// [`BandTable::forget`] for `hwnd`, a window winit did not create that carries the subclass,
    /// at its destruction: with the lifetime it got with the subclass.
    fn forget_watched(&self, hwnd: HWND) {
        self.forget(hwnd, self.watched_lifetime(hwnd).unwrap_or_default());
    }

    /// Gives `hwnd`, a window winit did not create, the subclass that drops its entries at its
    /// destruction, and a lifetime. Its reference to the table holds while it lives: the table
    /// removes every subclass when the event loop is dropped ([`BandTable::end`]).
    fn watch(&self, hwnd: HWND) -> bool {
        if self.dropped.get() {
            return false;
        }
        if self.entries.borrow().is_watched(hwnd) {
            return true;
        }
        let set = sys::set_window_subclass(hwnd, self as *const BandTable as usize);
        if set {
            let lifetime = self.new_lifetime();
            self.entries.borrow_mut().watched.push((hwnd as isize, lifetime));
        }
        set
    }

    /// Removes the subclass of every watched window no entry names any more, once no call is in
    /// progress: a call keeps the subclasses it installed until it ends.
    fn release(&self) {
        if self.calls.get() > 0 {
            return;
        }
        let unnamed = self.entries.borrow_mut().take_unnamed();
        for hwnd in unnamed {
            unwatch(hwnd as HWND);
        }
    }
}

fn unwatch(hwnd: HWND) {
    unsafe { RemoveWindowSubclass(hwnd, Some(forget_at_destroy), FORGET_SUBCLASS) };
}

/// The subclass of a window winit did not create while an entry names it: it passes every message
/// on, and at the window's destruction drops its entries, then removes itself.
unsafe extern "system" fn forget_at_destroy(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    table: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        unsafe { (*(table as *const BandTable)).forget_watched(hwnd) };
        unsafe { RemoveWindowSubclass(hwnd, Some(forget_at_destroy), id) };
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Whether `hwnd` carries the subclass, for the tests.
#[cfg(test)]
pub(crate) fn is_watched(hwnd: HWND) -> bool {
    let mut table = 0;
    let subclassed = unsafe {
        comctl32_get_window_subclass(hwnd, Some(forget_at_destroy), FORGET_SUBCLASS, &mut table)
    };
    subclassed != 0
}

// comctl32's `GetWindowSubclass`, for the tests alone. comctl32 5.82, which a process without a
// Common Controls 6 manifest loads (the test binaries carry none), exports it by ordinal alone
// (411), unlike the three functions the table uses. The Rust name differs from the function's:
// under its own name the linker can resolve the import to a by-name import of that symbol from
// another import library, which such a process cannot load.
#[cfg(test)]
#[link(name = "comctl32", kind = "raw-dylib")]
unsafe extern "system" {
    #[link_ordinal(411)]
    fn comctl32_get_window_subclass(
        hwnd: HWND,
        subclass: windows_sys::Win32::UI::Shell::SUBCLASSPROC,
        id: usize,
        ref_data: *mut usize,
    ) -> BOOL;
}

/// The work a call declined, by window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Declined {
    pub promotions: Vec<isize>,
    pub placements: Vec<isize>,
}

impl Declined {
    fn is_empty(&self) -> bool {
        self.promotions.is_empty() && self.placements.is_empty()
    }
}

impl fmt::Display for Declined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "declined over a window of another thread: promotions of {:x?}, placements of {:x?} \
             above their owners",
            self.promotions, self.placements
        )
    }
}

/// The step at which a call failed, and its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// A window of the family, or its owner, could not be read before any write.
    Read(isize),
    /// The top-level windows could not be listed (`EnumWindows` failed), so the window's family is
    /// unknown: nothing was written.
    Membership(isize),
    /// A band call failed, or the window's bit read wrong after it.
    Band(isize),
    /// The bottom call failed.
    Bottom(isize),
    /// A placement call failed.
    Place(isize, isize),
    /// After the writes, a window read off its effective target, or could not be read.
    ReadBack(isize),
    /// After the writes, a window's owner was not the one the call read or worked out for it: a
    /// window procedure re-owned it during the call.
    Owner(isize),
    /// A window winit did not create could not get the subclass that drops its entries at its
    /// destruction, before any write.
    Subclass(isize),
    /// A window of the family was destroyed during the call: it and the windows below it in the
    /// family were left out of the call's remaining writes. Or the owner an owner change names was
    /// destroyed during the call: no later write named it.
    Destroyed(isize),
    /// The owner given is not a window.
    NotAWindow(isize),
    /// The window's handle no longer names the window: it was destroyed, and the handle names
    /// another window now, or none.
    NotThisWindow(isize),
    /// The thread of the owner given could not be read.
    NoThread(isize),
    /// The owner change's detach did not take: the window still has its owner.
    Detach(isize),
    /// The owner change's attach did not take: the window, and the owner it was given.
    Attach(isize, isize),
    /// Writing the window's taskbar style (`WS_EX_APPWINDOW`) failed.
    Style(isize),
    /// After the call, the window's taskbar style does not follow its owner: a window procedure
    /// kept the old one.
    Taskbar(isize),
}

impl std::error::Error for Failure {}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::NotAWindow(hwnd) => write!(f, "{hwnd:x} is not a window"),
            Failure::NotThisWindow(hwnd) => write!(f, "{hwnd:x} no longer names this window"),
            Failure::NoThread(hwnd) => write!(f, "the thread of {hwnd:x} could not be read"),
            Failure::Detach(hwnd) => write!(f, "removing the owner of {hwnd:x} failed"),
            Failure::Attach(x, owner) => write!(f, "making {owner:x} the owner of {x:x} failed"),
            Failure::Style(hwnd) => write!(f, "writing the taskbar style of {hwnd:x} failed"),
            Failure::Taskbar(hwnd) => {
                write!(f, "the taskbar style of {hwnd:x} does not follow its owner")
            },
            Failure::Read(hwnd) => write!(f, "reading the band of {hwnd:x} failed"),
            Failure::Membership(hwnd) => {
                write!(f, "listing the top-level windows failed: the family of {hwnd:x} is unknown")
            },
            Failure::Band(hwnd) => write!(f, "putting {hwnd:x} in its band failed"),
            Failure::Bottom(hwnd) => write!(f, "placing {hwnd:x} at the bottom failed"),
            Failure::Place(x, u) => write!(f, "placing {x:x} above {u:x} failed"),
            Failure::ReadBack(hwnd) => write!(f, "{hwnd:x} is off its band after the call"),
            Failure::Owner(hwnd) => write!(f, "the owner of {hwnd:x} changed during the call"),
            Failure::Subclass(hwnd) => write!(f, "subclassing {hwnd:x} failed"),
            Failure::Destroyed(hwnd) => write!(f, "{hwnd:x} was destroyed during the call"),
        }
    }
}

/// What a level call, or an owner change, did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Nothing was off: only reads.
    Unchanged,
    /// The family is at its targets.
    Applied,
    /// The family is at its effective targets; the declined placements are owed.
    Blocked(Declined),
    /// Work in the family is declined, and the call is refused whole: nothing was written. A
    /// level call that does not demote the window, and an owner change to an owner.
    DeclinedWhole(Declined),
    /// A step failed.
    Failed(Failure),
}

/// What a call asks of the window's owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
    /// A level call: the window's owner is only read, and never named in a write.
    Level,
    /// An owner change ([`reseat`]): the window's owner becomes `R`, the top-level window
    /// of the owner given, or none (null).
    Owner(HWND),
}

/// A window of the family.
struct Member {
    hwnd: HWND,
    /// The index of its owner in the family (unused for W).
    owner: usize,
    /// A winit window's state.
    winit: Option<Arc<Mutex<WindowState>>>,
    /// The foreign windows it owns.
    foreign: Vec<HWND>,
}

/// W and the windows of `thread` it owns, directly or through such windows, parents first, and the
/// windows of other threads each of them owns. The family stops at the first window of another
/// thread.
fn family(w: HWND, top: &TopLevel, thread: u32) -> Vec<Member> {
    let mut members = vec![Member { hwnd: w, owner: 0, winit: None, foreign: Vec::new() }];
    let mut i = 0;
    while i < members.len() {
        let owner = members[i].hwnd;
        for window in top.owned_by(owner) {
            if window.thread != thread {
                members[i].foreign.push(window.hwnd);
            } else if members.iter().all(|member| member.hwnd != window.hwnd) {
                let member =
                    Member { hwnd: window.hwnd, owner: i, winit: None, foreign: Vec::new() };
                members.push(member);
            }
        }
        i += 1;
    }
    members
}

fn read_band(hwnd: HWND) -> Result<bool, Failure> {
    sys::ex_style(hwnd).map(|style| style & WS_EX_TOPMOST != 0).ok_or(Failure::Read(hwnd as isize))
}

/// A foreign window's band; `None` once it is gone.
fn foreign_band(hwnd: HWND) -> Option<ForeignBand> {
    match sys::ex_style(hwnd) {
        Some(style) if style & WS_EX_TOPMOST != 0 => Some(ForeignBand::Topmost),
        Some(_) => Some(ForeignBand::Ordinary),
        None => sys::is_window(hwnd).then_some(ForeignBand::Unknown),
    }
}

/// A level call between its steps at the level's place in the flag change ([`begin_level`]) and its
/// bottom step and read-back at the end of the change ([`finish_level`]).
pub(crate) struct LevelCall {
    w: HWND,
    state: Arc<Mutex<WindowState>>,
    runner: Rc<EventLoopRunner>,
    stage: Stage,
    /// The flag change made an activation after the call's writes.
    activated: bool,
}

/// Makes `command`, a call of the flag change of `level` that can activate a window after the level
/// call's writes (the frame refresh of a window entering fullscreen, `set_fullscreen`'s bounds call
/// and placement restore, `SW_MAXIMIZE`, `SW_RESTORE`), and notes an activation when it made one:
/// when `command` reports the call made and the thread's active window changed across it. Windows
/// gives the default IME window to the window it activates ([`Family::handed_over`]); a command
/// that activated nothing, as `SW_MAXIMIZE` on a window maximized already, hands nothing over.
pub(crate) fn activating(level: &mut Option<LevelCall>, command: impl FnOnce() -> bool) {
    let Some(level) = level else {
        command();
        return;
    };
    let before = sys::active_window();
    let made = command();
    if made && sys::active_window() != before {
        level.activated = true;
    }
}

enum Stage {
    /// The call is over: declined whole, or failed.
    Ended(Outcome),
    /// The bottom step and the read-back are left.
    Pending(Box<Pending>),
}

/// A call's family as its steps read it: W first, parents first.
struct Family {
    members: Vec<HWND>,
    /// The index of each member's owner (unused for W).
    owners: Vec<usize>,
    /// Which members winit did not create.
    not_winit: Vec<bool>,
    /// Each member's lifetime, by which its destruction during the call is told: W's own, a winit
    /// window's as the runner registered it, and a window winit did not create once it carries the
    /// subclass ([`Family::track`]); none before, while no destruction of it can be seen.
    lifetimes: Vec<Lifetime>,
}

impl Family {
    /// Takes the lifetimes the members that had none have now: those of the windows winit did not
    /// create that got the subclass, before the call's first write.
    fn track(&mut self, runner: &EventLoopRunner) {
        for (i, lifetime) in self.lifetimes.iter_mut().enumerate() {
            if *lifetime == Lifetime::default() {
                *lifetime = lifetime_of(runner, self.members[i]);
            }
        }
    }

    /// Whether member `i` itself was destroyed during the call.
    fn lost(&self, table: &BandTable, i: usize) -> bool {
        table.destroyed(self.members[i], self.lifetimes[i])
    }

    /// Whether member `i` is out of the call: it, or a member above it, was destroyed during the
    /// call. Windows destroys a window's owned windows with it, but for the thread's default IME
    /// window, which survives and is given to another window of the thread, so the call's targets
    /// and pairs for it no longer hold.
    fn gone(&self, table: &BandTable, mut i: usize) -> bool {
        loop {
            if self.lost(table, i) {
                return true;
            }
            if i == 0 {
                return false;
            }
            i = self.owners[i];
        }
    }

    /// The member Windows moved: the thread's default IME window, told by its destination. Windows
    /// gives it to the window it activates and re-bands it with its new owner, and the windows
    /// under it keep it as their owner and follow its band. In a call whose flag change made an
    /// activation after its writes (`activated`), when its owner changed during the call to the
    /// thread's active window, the read-back does not compare its owner, and no edge is owed for
    /// it: Windows put it above its new owner. Its band is compared against the band its new owner
    /// gives it ([`Family::handed_over_band`]). The windows under it keep it as their owner, but
    /// not its band: a topmost window it owns stays topmost when the hand-over demotes it. Their
    /// owners are compared and they owe their edges as any member's, and their bands, as Windows
    /// leaves them, are not compared in that call; the next call that holds them works them out
    /// afresh. Any other change of its owner is compared as any member's.
    fn handed_over(&self, activated: bool) -> Option<usize> {
        if !activated {
            return None;
        }
        let ime = sys::default_ime_window(self.members[0]);
        let k = self.members.iter().position(|&member| member == ime)?;
        let (owner, active) = (sys::owner(ime), sys::active_window());
        let moved =
            k > 0 && owner != self.members[self.owners[k]] && !active.is_null() && owner == active;
        moved.then_some(k)
    }

    /// The band the read-back compares the default IME window, member `k`, against after Windows
    /// handed it over: the band its new owner gives it, with its own level `own_top`. A new owner
    /// in the family gives its target band, any other the band it has.
    fn handed_over_band(&self, k: usize, own_top: &[bool], effective: &[bool]) -> bool {
        let owner = sys::owner(self.members[k]);
        let given = match self.members.iter().position(|&member| member == owner) {
            Some(j) => effective[j],
            None => sys::ex_style(owner).is_some_and(|style| style & WS_EX_TOPMOST != 0),
        };
        own_top[k] || given
    }

    /// Whether member `i` is member `k` or a window below it in the family.
    fn under(&self, mut i: usize, k: usize) -> bool {
        loop {
            if i == k {
                return true;
            }
            if i == 0 {
                return false;
            }
            i = self.owners[i];
        }
    }

    /// The first member destroyed during the call, the root of the members it took out of it.
    fn destroyed(&self, table: &BandTable) -> Option<HWND> {
        (0..self.members.len()).find(|&i| self.lost(table, i)).map(|i| self.members[i])
    }

    /// W, with its lifetime.
    fn w(&self) -> (HWND, Lifetime) {
        (self.members[0], self.lifetimes[0])
    }

    /// The members winit did not create that are still in the call.
    fn not_winit(&self, table: &BandTable) -> Vec<HWND> {
        let kept = |&i: &usize| self.not_winit[i] && !self.gone(table, i);
        (0..self.members.len()).filter(kept).map(|i| self.members[i]).collect()
    }

    /// Owes the placement of member `i` above its owner, unmarked.
    fn owe(&self, table: &BandTable, i: usize) {
        let (x, u) = ((self.members[i], self.not_winit[i]), self.owners[i]);
        table.owe(x, (self.members[u], self.not_winit[u]), false);
    }

    /// Owes the current edges of a failed call (a failed write, a read-back that found an owner or
    /// a band wrong, or a member destroyed during the call): the placement of every member still
    /// alive at the call's end, W included, above the owner it has then. A window procedure can
    /// have re-owned a member or broken any knit during the call; the edge read at the end is the
    /// one owed, not the pair the call planned. A destroyed member owes nothing, nor does the
    /// default IME window Windows handed over during the call ([`Family::handed_over`]). Only W's
    /// own edge can be marked (`w_marked`), by an owner change that left it unfinished; every other
    /// edge is owed unmarked, and an existing mark stays.
    fn owe_current_edges(&self, runner: &EventLoopRunner, activated: bool, w_marked: bool) {
        let handed_over = self.handed_over(activated);
        for (i, &x) in self.members.iter().enumerate() {
            if !self.lost(&runner.bands, i) && handed_over != Some(i) {
                owe_current_edge(runner, x, self.not_winit[i], i == 0 && w_marked);
            }
        }
    }

    /// Stores the own levels `own_top` gives the members winit did not create that are still in
    /// the call, for those that have no classification yet: the windows it stored.
    fn classify(&self, table: &BandTable, own_top: &[bool]) -> Vec<HWND> {
        let kept = |&i: &usize| self.not_winit[i] && !self.gone(table, i);
        let classification: Vec<(HWND, bool)> =
            (0..self.members.len()).filter(kept).map(|i| (self.members[i], own_top[i])).collect();
        table.classify(&classification)
    }
}

struct Pending {
    family: Family,
    /// Each member's own level, as the call took it.
    own_top: Vec<bool>,
    /// Each member's band, as the call read it before any write.
    band: Vec<bool>,
    effective: Vec<bool>,
    /// W's owner after the call: the owner it has, in a level call; the owner an owner change
    /// names, or none.
    owner: HWND,
    /// The lifetime of the owner an owner change names, by which its destruction during the call
    /// is told; none in a level call, which only reads the owner.
    owner_lifetime: Lifetime,
    /// That owner's band, as the call read it before any write.
    owner_top: Option<bool>,
    /// An owner change's progress.
    seat: Seat,
    eligible: bool,
    /// The call is not a no-op: it set the repair state, which its read-back clears.
    active: bool,
    /// The classifications the call used: those stored before it that gave its members' own
    /// levels, and those it stored.
    used: Vec<HWND>,
    /// The windows winit did not create whose promotion the call declined.
    declined_windows: Vec<HWND>,
    /// A write failed: the call ends at its read-back, keeping the repair state.
    failed: Option<Failure>,
    /// The flag change made an activation after the call's writes
    /// ([`activating`]).
    activated: bool,
    /// The owed edges of the family whose windows are in different effective bands: dropped if the
    /// call ends clean.
    across: Vec<(HWND, HWND)>,
    declined: Declined,
}

/// An owner change's progress through its writes, which its end reads: whether it finished its
/// own owner change, and so whether a failure leaves W's own edge marked ([`reseat`]). A level
/// call changes no owner and leaves it at its default.
#[derive(Debug)]
struct Seat {
    /// W's owner as the call found it.
    found: HWND,
    /// The call changes W's owner.
    change: bool,
    /// The call entered with W's edge above the owner it names owed and marked: an owner change a
    /// failed call left unfinished.
    marked: bool,
    /// The detach took: `GW_OWNER` read back none.
    detached: bool,
    /// The call's only owner, band or placement write was a failed detach: nothing moved.
    detach_failed: bool,
    /// The bands included a band call on W.
    banded: bool,
    /// W's placement above the owner the call names was needed.
    place_needed: bool,
    /// W's placement completed, both its calls.
    placed: bool,
    /// W's owner read right after its placement completed.
    owner_after_place: HWND,
    /// The attach took: `GW_OWNER` read back the owner the call names.
    attached: bool,
}

impl Default for Seat {
    fn default() -> Seat {
        Seat {
            found: ptr::null_mut(),
            change: false,
            marked: false,
            detached: false,
            detach_failed: false,
            banded: false,
            place_needed: false,
            placed: false,
            owner_after_place: ptr::null_mut(),
            attached: false,
        }
    }
}

/// The level call's steps at the level's place in the flag change: the family and its reads, the
/// decline set, the repair state, the bands and the knit. It writes no owner and never places `w`;
/// `w`'s owner is only read. Runs on the event loop's thread, with no window state locked. A
/// window that is not registered yet, or no longer, or whose handle names another window now
/// (`lifetime`, [`registered`]), gets nothing. `top` is the top-level windows as the request read
/// them ahead of its flag change ([`read_ahead`]), used only when the call's own read fails.
pub(crate) fn begin_level(
    w: HWND,
    lifetime: Lifetime,
    top: Option<TopLevel>,
) -> Option<LevelCall> {
    #[cfg(test)]
    trace::mark("reconcile");
    let (runner, state) = registered(w, lifetime)?;
    runner.bands.begin_call();
    let stage = steps(w, &runner, &state, Ask::Level, top)
        .unwrap_or_else(|f| Stage::Ended(Outcome::Failed(f)));
    #[cfg(test)]
    trace::mark("reconcile end");
    Some(LevelCall { w, state, runner, stage, activated: false })
}

/// The top-level windows, read by a level request ahead of its flag change: a changed
/// `set_fullscreen` changes the display mode and records its markers before its level call, so a
/// family it cannot read refuses it before either. `None` when its level call reads no family: a
/// child window's single call, and none once the event loop is dropped. `Err` when the pass failed.
pub(crate) fn read_ahead(w: HWND, flags: WindowFlags) -> Result<Option<TopLevel>, Failure> {
    if flags.contains(WindowFlags::CHILD) || loop_dropped() {
        return Ok(None);
    }
    TopLevel::read().map(Some).ok_or(Failure::Membership(w as isize))
}

impl LevelCall {
    /// The call could not list the top-level windows, so the window's family is unknown: it wrote
    /// nothing, and the level request it belongs to ends here, before the rest of its flag change
    /// (no show command, style write or frame refresh after it), which [`finish_level`] then ends.
    /// A request that read the family ahead ([`read_ahead`]) never gets here.
    pub(crate) fn family_unknown(&self) -> bool {
        matches!(self.stage, Stage::Ended(Outcome::Failed(Failure::Membership(_))))
    }
}

/// The level call's end, the last calls of the flag change: the bottom level, then the read-back,
/// which clears the repair state. A call that could not read the window's family sets the repair
/// state again here: a call made re-entrantly during the flag change can have ended clean and
/// cleared it.
pub(crate) fn finish_level(call: LevelCall) {
    #[cfg(test)]
    trace::mark("level end");
    let LevelCall { w, state, runner, stage, activated } = call;
    let outcome = match stage {
        Stage::Ended(outcome) => outcome,
        Stage::Pending(mut pending) => {
            pending.activated = activated;
            finish(w, &state, &runner, *pending)
        },
    };
    if matches!(outcome, Outcome::Failed(Failure::Membership(_))) {
        state.lock().unwrap().owner_repair = true;
    }
    runner.bands.end_call();
    match &outcome {
        Outcome::Unchanged | Outcome::Applied => {},
        Outcome::Blocked(declined) => warn!("window level of {:x}: {declined}", w as isize),
        Outcome::DeclinedWhole(declined) => {
            warn!("window level of {:x} not applied yet: {declined}", w as isize)
        },
        Outcome::Failed(failure) => warn!("window level of {:x}: {failure}", w as isize),
    }
    #[cfg(test)]
    trace::outcome(outcome);
}

/// A call's steps up to its writes: the family and its reads, the decline set, the no-op gate and
/// the repair state, then the writes. A level call (`Ask::Level`) writes no owner and never places
/// `w`, whose owner it only reads. An owner change (`Ask::Owner`) also detaches `w` from its owner
/// before the bands, places `w` above the owner it names after them, and attaches it after the
/// knit. A failed write ends the call's writes. The call reads the top-level windows at its place;
/// `top`, the request's read ahead ([`read_ahead`]), stands in for them only when that pass fails.
fn steps(
    w: HWND,
    runner: &EventLoopRunner,
    state: &Arc<Mutex<WindowState>>,
    ask: Ask,
    top: Option<TopLevel>,
) -> Result<Stage, Failure> {
    let table = &runner.bands;
    // The window's flags, its lifetime and the table's entries, copied before any USER32 call.
    let (flags, repair, bottom_owed, lifetime) = {
        let state = state.lock().unwrap();
        (state.window_flags, state.owner_repair, state.bottom_owed, state.lifetime)
    };
    let snapshot = table.snapshot();
    let owed = |x: HWND, owner: HWND| snapshot.edges.contains(&(x as isize, owner as isize));
    let marked = |x: HWND, owner: HWND| snapshot.marked.contains(&(x as isize, owner as isize));
    let classified = &snapshot.classified;
    let classified_own_top = |x: HWND| classified.iter().find(|e| e.0 == x as isize).map(|e| e.1);

    // The family, from one pass over the top-level windows, with `w`'s owner only read: the pass
    // made here, so that a window destroyed or re-owned since a request read them ahead is not
    // taken for a member, and the request's read ahead only when this one fails. With neither,
    // the family is unknown: the call makes no write, and fails with its repair state set, owing
    // nothing new and keeping what was owed, so that the next call is not a no-op.
    let Some(top) = TopLevel::read().or(top) else {
        state.lock().unwrap().owner_repair = true;
        return Err(Failure::Membership(w as isize));
    };
    let found = sys::owner(w);
    // The owner `w` has after the call, and whether the call changes it.
    let (owner, change) = match ask {
        Ask::Level => (found, false),
        Ask::Owner(r) => (r, found != r),
    };
    // `w`'s own edge above the owner the call names, owed and marked: an owner change a failed call
    // left unfinished, which only a call naming that owner finishes, by its placement of `w`. Out
    // of a level call's reach, and of an unmarked edge's.
    let w_marked = ask == Ask::Owner(owner) && !owner.is_null() && !change && marked(w, owner);
    let thread = unsafe { GetCurrentThreadId() };
    let mut members = family(w, &top, thread);
    let n = members.len();
    members[0].winit = Some(state.clone());
    for member in &mut members[1..] {
        member.winit = winit_state(runner, member.hwnd);
    }
    let owner_of = |i: usize| members[members[i].owner].hwnd;

    // Single-window reads, before any write.
    let mut model = Model {
        owner: members.iter().map(|member| member.owner).collect(),
        band: Vec::with_capacity(n),
        own_top: Vec::with_capacity(n),
        foreign: members
            .iter()
            .map(|member| member.foreign.iter().filter_map(|&h| foreign_band(h)).collect())
            .collect(),
        owner_top: if owner.is_null() { None } else { Some(read_band(owner)?) },
        owed: (0..n)
            .map(|i| if i == 0 { w_marked } else { owed(members[i].hwnd, owner_of(i)) })
            .collect(),
        owner_change: change,
    };
    for member in &members {
        model.band.push(read_band(member.hwnd)?);
    }
    model.own_top.push(flags.mask().contains(WindowFlags::ALWAYS_ON_TOP));
    let mut stored = Vec::new();
    for i in 1..n {
        let own_top = match &members[i].winit {
            Some(winit) => {
                let flags = winit.lock().unwrap().window_flags;
                flags.mask().contains(WindowFlags::ALWAYS_ON_TOP)
            },
            // A window winit did not create: as a stored classification gives it, else topmost
            // over an ordinary owner. An independent topmost request under a topmost owner looks
            // the same as inheritance.
            None => match classified_own_top(members[i].hwnd) {
                Some(own_top) => {
                    stored.push(i);
                    own_top
                },
                None => model.band[i] && !model.band[members[i].owner],
            },
        };
        model.own_top.push(own_top);
    }

    let plan = plan(&model);
    let declined = Declined {
        promotions: plan.declined_promotions.iter().map(|&i| members[i].hwnd as isize).collect(),
        placements: plan.declined_places.iter().map(|&i| members[i].hwnd as isize).collect(),
    };
    // A call refused whole writes nothing, owes nothing and drops nothing. A level call runs over
    // declined work only when it demotes `w`: one that promotes `w`, or leaves its band as it is,
    // is refused. An owner change to an owner is refused; one to none removes the owner and skips
    // the declined work.
    let refused = match ask {
        Ask::Level => !(model.band[0] && !plan.target[0]) && plan.declines(),
        Ask::Owner(r) => !r.is_null() && plan.declines(),
    };
    if refused {
        return Ok(Stage::Ended(Outcome::DeclinedWhole(declined)));
    }

    // The owed edges of this family: an entry whose window has another owner now is dropped; one
    // whose window is in another band than its owner is dropped if the call ends clean. `w`'s own
    // is in reach only of a call naming its owner.
    let effective = &plan.effective;
    let mut across = Vec::new();
    table.retain_edges(|x, recorded| match members.iter().position(|m| m.hwnd == x) {
        Some(0) => {
            if recorded == found
                && ask == Ask::Owner(recorded)
                && model.owner_top != Some(effective[0])
            {
                across.push((x, recorded));
            }
            recorded == found
        },
        Some(i) => {
            if recorded == owner_of(i) && effective[i] != effective[members[i].owner] {
                across.push((x, recorded));
            }
            recorded == owner_of(i)
        },
        None => true,
    });

    // The bottom level is a level call's alone: an owner change never sends `HWND_BOTTOM`.
    let level = ask == Ask::Level;
    let top_masked = flags.mask().contains(WindowFlags::ALWAYS_ON_TOP);
    let alone = level && family_test(w, &top);
    let eligible = !top_masked && alone;
    let bottom_recorded = (flags.mask() & WindowFlags::LEVEL) == WindowFlags::ALWAYS_ON_BOTTOM;
    if level && (bottom_owed || bottom_recorded) && !top_masked && !alone {
        warn!("window level of {:x}: always on bottom is not applied in a family", w as isize);
    }
    let mut family = Family {
        members: members.iter().map(|member| member.hwnd).collect(),
        owners: model.owner.clone(),
        not_winit: members.iter().map(|member| member.winit.is_none()).collect(),
        lifetimes: members
            .iter()
            .enumerate()
            .map(|(i, member)| if i == 0 { lifetime } else { lifetime_of(runner, member.hwnd) })
            .collect(),
    };
    let banded: Vec<usize> = (0..n).filter(|&i| effective[i] != model.band[i]).collect();

    // The no-op gate. A no-op writes nothing; an owner change's no-op still makes its taskbar step,
    // which writes when the window's taskbar style is off its owner. Any call that writes installs
    // the subclasses its entries could need (an owner change's `R` among them, which is tracked to
    // the call's end), and stores its classifications, before its first write; one that is not a
    // no-op also sets the repair state and owes its declined placements.
    let active = change
        || !banded.is_empty()
        || repair
        || !plan.places.is_empty()
        || plan.place_w
        || (bottom_owed && eligible);
    let style_write = !level && !active && reseat::taskbar_off(w, flags, !found.is_null());
    let mut stored_now = Vec::new();
    if active || style_write {
        let mut watched = family.not_winit(table);
        if !level && !owner.is_null() && !runner.is_registered(WindowId::from_raw(owner as usize))
        {
            watched.push(owner);
        }
        table.install(&watched).map_err(|hwnd| Failure::Subclass(hwnd as isize))?;
        family.track(runner);
        if active {
            state.lock().unwrap().owner_repair = true;
        }
        stored_now = family.classify(table, &model.own_top);
        if active {
            for &i in plan.declined_places.iter().filter(|&&i| i > 0) {
                family.owe(table, i);
            }
        }
    }
    // The owner an owner change names, tracked by its lifetime from here: a winit window's, or the
    // one a window winit did not create got with its subclass.
    let owner_lifetime = if level { Lifetime::default() } else { lifetime_of(runner, owner) };
    let owner_lost = || table.destroyed(owner, owner_lifetime);
    // The classifications the call uses, held from here to its end.
    let mut used: Vec<HWND> = stored.iter().map(|&i| family.members[i]).collect();
    used.extend(stored_now);
    table.hold(&used);
    let declined_windows: Vec<HWND> = plan
        .declined_promotions
        .iter()
        .filter(|&&i| family.not_winit[i])
        .map(|&i| family.members[i])
        .collect();

    // The writes. A member out of the call gets no more writes, and no write names an owner
    // destroyed during it. A failed write ends the writes; the call then fails at its read-back,
    // with the repair state set and its current edges owed.
    let mut seat = Seat { found, change, marked: w_marked, ..Seat::default() };
    seat.place_needed = plan.place_w;
    let mut failed = None;
    // The detach: an owner change first takes `w` from its owner, so that no band call's
    // propagation can reach it. Judged by reading `GW_OWNER` back.
    if change && !found.is_null() {
        sys::set_owner(w, ptr::null_mut());
        if sys::owner(w).is_null() {
            seat.detached = true;
        } else {
            seat.detach_failed = true;
            failed = Some(Failure::Detach(w as isize));
        }
    }
    // The bands, parents first.
    for &i in banded.iter().filter(|_| failed.is_none()) {
        if family.gone(table, i) {
            continue;
        }
        seat.banded |= i == 0;
        if !band(family.members[i], effective[i]) {
            failed = Some(Failure::Band(family.members[i] as isize));
            break;
        }
    }
    // W's placement: `w` directly above the owner the call names, on an owner change or to finish
    // one.
    if failed.is_none() && plan.place_w && !family.gone(table, 0) && !owner_lost() {
        let lost = || family.lost(table, 0) || owner_lost();
        failed = reseat::place_w(w, owner, lost, table, &mut seat);
    }
    // The knit: each window placed above its owner, parents first. A window procedure can destroy
    // the window, its owner or a window above them during the placement's first call, and then no
    // write names them.
    for &i in plan.places.iter().filter(|_| failed.is_none()) {
        if family.gone(table, i) {
            continue;
        }
        let (x, u) = (family.members[i], family.members[family.owners[i]]);
        match place(x, u, || !family.gone(table, i)) {
            Placed::Done => table.drop_edge(x, u),
            Placed::Gone => {},
            Placed::Failed => {
                failed = Some(Failure::Place(x as isize, u as isize));
                break;
            },
        }
    }
    // The attach, judged by reading `GW_OWNER` back.
    if failed.is_none()
        && change
        && !owner.is_null()
        && !family.gone(table, 0)
        && !owner_lost()
    {
        sys::set_owner(w, owner);
        if sys::owner(w) == owner {
            seat.attached = true;
        } else {
            failed = Some(Failure::Attach(w as isize, owner as isize));
        }
    }

    Ok(Stage::Pending(Box::new(Pending {
        family,
        own_top: model.own_top,
        band: model.band,
        effective: plan.effective,
        owner,
        owner_lifetime,
        owner_top: model.owner_top,
        seat,
        eligible,
        active,
        used,
        declined_windows,
        failed,
        activated: false,
        across,
        declined,
    })))
}

fn finish(w: HWND, state: &Mutex<WindowState>, runner: &EventLoopRunner, p: Pending) -> Outcome {
    let table = &runner.bands;
    // A failed write: the call's end reads W's owner, for W's own edge; the repair state stays set
    // whatever a read-back would find. It is set again: a call made re-entrantly during this one,
    // by a window procedure, can have ended clean and cleared it.
    if let Some(failure) = p.failed {
        state.lock().unwrap().owner_repair = true;
        p.family.owe_current_edges(runner, p.activated, false);
        table.settle_claims(p.family.w(), &p.used, &p.declined_windows, false);
        return Outcome::Failed(failure);
    }

    // The bottom level, owed and eligible: the last call of the change. It touches only `w`, and
    // its failure is carried by the owed level.
    let ran_bottom = p.eligible && !p.family.lost(table, 0) && state.lock().unwrap().bottom_owed;
    let bottom_failed = ran_bottom && !bottom_call(w, state);

    // A member destroyed during the call: the call has made its other writes, and fails naming it,
    // with the repair state set and the current edges owed.
    if let Some(destroyed) = p.family.destroyed(table) {
        state.lock().unwrap().owner_repair = true;
        p.family.owe_current_edges(runner, p.activated, false);
        table.settle_claims(p.family.w(), &p.used, &p.declined_windows, false);
        return Outcome::Failed(Failure::Destroyed(destroyed as isize));
    }
    // A call that ends clean drops the owed edges across the bands and settles its claims.
    let clean = || {
        for &(x, owner) in &p.across {
            table.drop_edge(x, owner);
        }
        table.settle_claims(p.family.w(), &p.used, &p.declined_windows, true);
    };
    if !p.active && !ran_bottom {
        // The no-op gate's path: the call wrote nothing, and its repair state was never set.
        clean();
        return if p.declined.is_empty() {
            Outcome::Unchanged
        } else {
            Outcome::Blocked(p.declined)
        };
    }

    // The read-back, which also catches a window procedure that re-owned or re-banded a window
    // during the call: every member's owner and band. A mismatch sets the repair state, stores the
    // classifications and owes the current edges; a match clears it. A failed bottom call does not
    // keep it: the bottom level stays owed.
    if let Err(failure) = read_back(w, &p, table, p.owner, &p.effective) {
        state.lock().unwrap().owner_repair = true;
        let mut used = p.used;
        used.extend(p.family.classify(table, &p.own_top));
        p.family.owe_current_edges(runner, p.activated, false);
        table.settle_claims(p.family.w(), &used, &p.declined_windows, false);
        return Outcome::Failed(failure);
    }
    state.lock().unwrap().owner_repair = false;
    clean();
    if bottom_failed {
        Outcome::Failed(Failure::Bottom(w as isize))
    } else if p.declined.is_empty() {
        Outcome::Applied
    } else {
        Outcome::Blocked(p.declined)
    }
}

/// The read-back: `w`'s owner against `owner`, every other member's owner against the one the call
/// worked out for it, every member's band against `targets` (the default IME window
/// Windows handed over aside), and the band of the owner the call names against the one it read.
fn read_back(
    w: HWND,
    p: &Pending,
    table: &BandTable,
    owner: HWND,
    targets: &[bool],
) -> Result<(), Failure> {
    if sys::owner(w) != owner {
        return Err(Failure::Owner(w as isize));
    }
    // The default IME window Windows handed over during the call: its owner is not compared, and
    // its band is compared against the band its new owner gives it. The windows under it keep the
    // bands Windows leaves them, and only their owners are compared.
    let handed_over = p.family.handed_over(p.activated);
    let compared = |i: usize| !p.family.gone(table, i) && handed_over != Some(i);
    let under = |i: usize| handed_over.is_some_and(|k| i != k && p.family.under(i, k));
    let target = |i: usize| match handed_over {
        Some(k) if i == k => p.family.handed_over_band(k, &p.own_top, &p.effective),
        _ => targets[i],
    };
    // Every other member's owner against the one the call worked out: a window procedure can have
    // re-owned it during the call.
    for i in 1..p.family.members.len() {
        let (x, owner) = (p.family.members[i], p.family.members[p.family.owners[i]]);
        if compared(i) && sys::owner(x) != owner {
            return Err(Failure::Owner(x as isize));
        }
    }
    let off = |hwnd: HWND, topmost: bool| {
        sys::ex_style(hwnd).is_none_or(|style| (style & WS_EX_TOPMOST != 0) != topmost)
    };
    for (i, &hwnd) in p.family.members.iter().enumerate() {
        if !p.family.gone(table, i) && !under(i) && off(hwnd, target(i)) {
            return Err(Failure::ReadBack(hwnd as isize));
        }
    }
    if let Some(owner_top) = p.owner_top
        && off(p.owner, owner_top)
    {
        return Err(Failure::ReadBack(p.owner as isize));
    }
    Ok(())
}

/// Owes `x`'s placement above the owner it has now, `marked` or not, where that owner's destruction
/// can be tracked. No entry is made when `x` has no owner, or its owner is of another thread: no
/// call of this design places a window above such an owner, and it cannot be subclassed, so none
/// is tried. An owner winit did not create gets the subclass first; if it cannot, no entry is
/// stored, and that is logged. The owner is the window that has the handle now: a window that
/// reuses the handle of a window destroyed during the call has a lifetime of its own.
fn owe_current_edge(runner: &EventLoopRunner, x: HWND, x_not_winit: bool, marked: bool) {
    let owner = sys::owner(x);
    let thread = unsafe { GetCurrentThreadId() };
    if owner.is_null()
        || runner.bands.destroyed(owner, lifetime_of(runner, owner))
        || sys::thread(owner) != thread
    {
        return;
    }
    let not_winit = !runner.is_registered(WindowId::from_raw(owner as usize));
    if !runner.bands.owe((x, x_not_winit), (owner, not_winit), marked) {
        let (x, owner) = (x as isize, owner as isize);
        warn!("window level: the placement of {x:x} above {owner:x} is not kept");
    }
}

/// The bottom call, `HWND_BOTTOM` with [`BOTTOM`]. It consumes the owed level before the call. It
/// owes it again if the call fails while the window's recorded level is still always on bottom, or
/// if the window's position messages during the call were not the call's own ([`BottomCall`]). A
/// level a request records during the call stays owed.
fn bottom_call(w: HWND, state: &Mutex<WindowState>) -> bool {
    #[cfg(test)]
    trace::mark_window("bottom call", w);
    {
        let mut state = state.lock().unwrap();
        state.bottom_owed = false;
        state.bottom_call.start();
    }
    let placed = sys::set_window_pos(w, HWND_BOTTOM, BOTTOM);
    let mut state = state.lock().unwrap();
    let recorded = state.window_flags.contains(WindowFlags::ALWAYS_ON_BOTTOM);
    let own = state.bottom_call.end();
    if (!own || !placed) && recorded {
        state.bottom_owed = true;
    }
    placed
}

/// The bottom level at the end of a flag change that is not a level request, whenever it is owed:
/// owed by this change's own moves, by an earlier move outside winit's own calls, or kept while the
/// window was in a family that has dissolved since. Once the event loop is dropped, no bottom step
/// runs.
pub(crate) fn bottom_after_change(w: HWND, lifetime: Lifetime) {
    let Some((runner, state)) = registered(w, lifetime) else { return };
    if runner.bands.dropped.get() {
        return;
    }
    let (flags, owed) = {
        let state = state.lock().unwrap();
        (state.window_flags, state.bottom_owed)
    };
    if owed {
        bottom_step(w, &state, flags);
    }
}

/// The bottom level of a top-level window created always on bottom, once `CreateWindowExW` has
/// returned: never inside `WM_NCCREATE`, where the first flag change would otherwise send it. A
/// `CHILD` window owes none, and gets no call: "If the created window is a child window, its
/// default position is at the bottom of the Z-order".
pub(crate) fn bottom_at_creation(w: HWND, state: &Mutex<WindowState>) {
    let (flags, owed) = {
        let state = state.lock().unwrap();
        (state.window_flags, state.bottom_owed)
    };
    if owed {
        bottom_step(w, state, flags);
    }
}

/// The bottom call for a window eligible for it, alone, with no window always on top in its masked
/// flags; the level stays owed otherwise, and when the family cannot be read. After the call the
/// window's band is read: "If the hWnd parameter identifies a topmost window, the window loses its
/// topmost status", so a topmost bit then is another window procedure's or thread's doing, and is
/// logged.
fn bottom_step(w: HWND, state: &Mutex<WindowState>, flags: WindowFlags) {
    let id = w as isize;
    let alone = !flags.mask().contains(WindowFlags::ALWAYS_ON_TOP)
        && match TopLevel::read() {
            Some(top) => family_test(w, &top),
            None => {
                warn!("window level of {id:x}: {}", Failure::Membership(id));
                return;
            },
        };
    if !alone {
        warn!("window level of {id:x}: always on bottom is not applied in a family");
        return;
    }
    if !bottom_call(w, state) {
        warn!("window level of {id:x}: {}", Failure::Bottom(id));
        return;
    }
    if sys::ex_style(w).is_some_and(|style| style & WS_EX_TOPMOST != 0) {
        #[cfg(test)]
        trace::mark_window("topmost after the bottom call", w);
        warn!("window level of {id:x}: topmost after its bottom call");
    }
}

/// The USER32 calls of the level path and of the window's flag changes, in one place, so that the
/// unit tests can record them and make them fail.
pub(crate) mod sys {
    #[cfg(test)]
    use super::trace::{Call, call};
    use super::*;

    pub(crate) fn set_window_pos(hwnd: HWND, after: HWND, flags: SET_WINDOW_POS_FLAGS) -> bool {
        #[cfg(test)]
        if call(Call::SetWindowPos { hwnd: hwnd as isize, after: after as isize, flags }) {
            return false;
        }
        unsafe { SetWindowPos(hwnd, after, 0, 0, 0, 0, flags) != 0 }
    }

    pub(crate) fn show_window(hwnd: HWND, command: SHOW_WINDOW_CMD) {
        #[cfg(test)]
        if call(Call::ShowWindow { hwnd: hwnd as isize, command }) {
            return;
        }
        unsafe { ShowWindow(hwnd, command) };
    }

    /// Invalidates `hwnd`'s whole client area, as a level change and `set_fullscreen`'s bounds call
    /// and placement restore do.
    pub(crate) fn invalidate(hwnd: HWND) {
        #[cfg(test)]
        call(Call::Invalidate(hwnd as isize));
        unsafe { InvalidateRgn(hwnd, ptr::null_mut(), false.into()) };
    }

    /// The extended style, or `None` if the read failed (a style can be 0).
    pub(crate) fn ex_style(hwnd: HWND) -> Option<u32> {
        #[cfg(test)]
        if call(Call::ReadExStyle(hwnd as isize)) {
            return None;
        }
        unsafe {
            SetLastError(0);
            let style = util::get_window_long(hwnd, GWL_EXSTYLE);
            (style != 0 || GetLastError() == 0).then_some(style as u32)
        }
    }

    pub(crate) fn owner(hwnd: HWND) -> HWND {
        #[cfg(test)]
        if call(Call::GetWindow { hwnd: hwnd as isize, command: GW_OWNER }) {
            return ptr::null_mut();
        }
        unsafe { GetWindow(hwnd, GW_OWNER) }
    }

    /// Writes `hwnd`'s owner, `SetWindowLongPtrW(GWLP_HWNDPARENT)`: "Sets a new owner for a
    /// top-level window". Its return and last error are not read: the write is judged by reading
    /// `GW_OWNER` back, since a write that took effect can leave an earlier error in place.
    pub(crate) fn set_owner(hwnd: HWND, owner: HWND) {
        #[cfg(test)]
        {
            trace::mark_window("owner write", hwnd);
            if call(Call::SetOwner { hwnd: hwnd as isize, owner: owner as isize }) {
                return;
            }
        }
        unsafe { util::set_window_long(hwnd, GWLP_HWNDPARENT, owner as isize) };
    }

    /// Writes `hwnd`'s extended style. Whether it succeeded: the previous style can be 0.
    pub(crate) fn set_ex_style(hwnd: HWND, style: u32) -> bool {
        #[cfg(test)]
        if call(Call::SetExStyle { hwnd: hwnd as isize, style }) {
            return false;
        }
        unsafe {
            SetLastError(0);
            let previous = util::set_window_long(hwnd, GWL_EXSTYLE, style as isize);
            previous != 0 || GetLastError() == 0
        }
    }

    /// `GetAncestor`: the root window (`GA_ROOT`) or the parent (`GA_PARENT`).
    pub(crate) fn ancestor(hwnd: HWND, flags: GET_ANCESTOR_FLAGS) -> HWND {
        #[cfg(test)]
        if call(Call::Ancestor { hwnd: hwnd as isize, flags }) {
            return ptr::null_mut();
        }
        unsafe { GetAncestor(hwnd, flags) }
    }

    pub(crate) fn desktop_window() -> HWND {
        unsafe { GetDesktopWindow() }
    }

    /// The window's thread, 0 if the read failed.
    pub(crate) fn thread(hwnd: HWND) -> u32 {
        #[cfg(test)]
        if call(Call::ReadThread(hwnd as isize)) {
            return 0;
        }
        unsafe { GetWindowThreadProcessId(hwnd, ptr::null_mut()) }
    }

    pub(crate) fn is_window(hwnd: HWND) -> bool {
        #[cfg(test)]
        if call(Call::IsWindow(hwnd as isize)) {
            return false;
        }
        unsafe { IsWindow(hwnd) != 0 }
    }

    /// `IsWindowVisible`: "If the specified window, its parent window, its parent's parent window,
    /// and so forth, have the WS_VISIBLE style, the return value is nonzero".
    pub(crate) fn is_visible(hwnd: HWND) -> bool {
        #[cfg(test)]
        if call(Call::IsVisible(hwnd as isize)) {
            return false;
        }
        unsafe { IsWindowVisible(hwnd) != 0 }
    }

    /// The top-level windows, or `None` if `EnumWindows` failed. The callback never stops the
    /// enumeration, so a zero return is only a failure.
    pub(crate) fn top_level_windows() -> Option<Vec<HWND>> {
        unsafe extern "system" fn push(hwnd: HWND, windows: LPARAM) -> BOOL {
            unsafe { (*(windows as *mut Vec<HWND>)).push(hwnd) };
            true.into()
        }

        #[cfg(test)]
        if call(Call::EnumWindows) {
            return None;
        }
        let mut windows = Vec::new();
        let listed = unsafe { EnumWindows(Some(push), &mut windows as *mut Vec<HWND> as LPARAM) };
        (listed != 0).then_some(windows)
    }

    pub(crate) fn default_ime_window(hwnd: HWND) -> HWND {
        #[cfg(test)]
        if call(Call::DefaultImeWindow(hwnd as isize)) {
            return ptr::null_mut();
        }
        unsafe { ImmGetDefaultIMEWnd(hwnd) }
    }

    /// The calling thread's active window.
    pub(crate) fn active_window() -> HWND {
        unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow() }
    }

    /// Gives `hwnd` the subclass that drops its entries at its destruction ([`forget_at_destroy`]),
    /// with the table as its reference data.
    pub(crate) fn set_window_subclass(hwnd: HWND, table: usize) -> bool {
        #[cfg(test)]
        if call(Call::SetWindowSubclass(hwnd as isize)) {
            return false;
        }
        unsafe { SetWindowSubclass(hwnd, Some(forget_at_destroy), FORGET_SUBCLASS, table) != 0 }
    }
}

/// The unit tests' record of the calls made through [`sys`], and of the display mode changes, with
/// a way to make a call fail. Each test runs in a process of its own.
#[cfg(test)]
pub(crate) mod trace {
    use std::cell::RefCell;
    use std::ptr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GET_ANCESTOR_FLAGS, GET_WINDOW_CMD, SET_WINDOW_POS_FLAGS, SHOW_WINDOW_CMD,
    };

    use super::Outcome;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum Call {
        SetWindowPos {
            hwnd: isize,
            after: isize,
            flags: SET_WINDOW_POS_FLAGS,
        },
        ShowWindow {
            hwnd: isize,
            command: SHOW_WINDOW_CMD,
        },
        ReadExStyle(isize),
        GetWindow {
            hwnd: isize,
            command: GET_WINDOW_CMD,
        },
        ReadThread(isize),
        IsWindow(isize),
        IsVisible(isize),
        EnumWindows,
        DefaultImeWindow(isize),
        SetWindowSubclass(isize),
        /// `SetWindowLongPtrW(GWLP_HWNDPARENT)`: an owner write.
        SetOwner {
            hwnd: isize,
            owner: isize,
        },
        /// `SetWindowLongPtrW(GWL_EXSTYLE)`: the taskbar step's style write.
        SetExStyle {
            hwnd: isize,
            style: u32,
        },
        Ancestor {
            hwnd: isize,
            flags: GET_ANCESTOR_FLAGS,
        },
        /// `ITaskbarList::AddTab` (`add`) or `DeleteTab`, as `set_skip_taskbar` decides it.
        TaskbarTab {
            hwnd: isize,
            add: bool,
        },
        /// `DestroyWindow` of a window whose creation was rolled back.
        DestroyWindow(isize),
        /// The `DESTROY_MSG_ID` a `Window`'s drop posts.
        PostDestroy(isize),
        /// `ChangeDisplaySettingsExW`, never made in the unit tests: to a mode, or back.
        ChangeDisplaySettings {
            reset: bool,
        },
        /// `InvalidateRgn` of a window's whole client area ([`super::sys::invalidate`]).
        Invalidate(isize),
        /// A point in the code: the level call's steps, `WM_NCCREATE`, `CreateWindowExW`'s return.
        Mark(&'static str),
        Outcome(Outcome),
        /// A call that the tests only record, with the window it names: a flag change's two style
        /// writes and close menu item, `set_fullscreen`'s taskbar mark, bounds call, placement
        /// restore and state report, and the size and position a new window's configuration
        /// requests.
        Native {
            what: &'static str,
            hwnd: isize,
        },
    }

    #[derive(Clone, Debug)]
    pub(crate) struct Record {
        pub thread: u32,
        pub call: Call,
        /// The call was made to fail, and not made.
        pub failed: bool,
    }

    type Fault = Box<dyn FnMut(&Call) -> bool + Send>;

    static RECORDING: AtomicBool = AtomicBool::new(false);
    static RECORDS: Mutex<Vec<Record>> = Mutex::new(Vec::new());
    static FAULT: Mutex<Option<Fault>> = Mutex::new(None);

    /// Records `call`, and returns whether it is to fail.
    pub(crate) fn call(call: Call) -> bool {
        let failed = FAULT.lock().unwrap().as_mut().is_some_and(|fault| fault(&call));
        if RECORDING.load(Ordering::SeqCst) {
            let thread = unsafe { GetCurrentThreadId() };
            RECORDS.lock().unwrap().push(Record { thread, call, failed });
        }
        failed
    }

    pub(crate) fn mark(name: &'static str) {
        mark_window(name, ptr::null_mut());
    }

    /// Records a call the tests only record ([`Call::Native`]), just before it is made, then runs
    /// the hook [`at_mark`] set for it by its name on this thread, if any, with its window.
    pub(crate) fn native(what: &'static str, hwnd: HWND) {
        call(Call::Native { what, hwnd: hwnd as isize });
        run_hook(what, hwnd);
    }

    /// Records the mark, then runs the hook [`at_mark`] set for it on this thread, if any, with
    /// the window the code under test is working on.
    pub(crate) fn mark_window(name: &'static str, hwnd: HWND) {
        call(Call::Mark(name));
        run_hook(name, hwnd);
    }

    fn run_hook(name: &'static str, hwnd: HWND) {
        let hook = HOOKS.with_borrow_mut(|hooks| {
            hooks.iter().position(|hook| hook.0 == name).map(|i| hooks.remove(i).1)
        });
        if let Some(hook) = hook {
            hook(hwnd);
        }
    }

    /// A hook [`at_mark`] set: the mark's name, and what runs there.
    type Hook = (&'static str, Box<dyn FnOnce(HWND)>);

    thread_local! {
        static HOOKS: RefCell<Vec<Hook>> = const { RefCell::new(Vec::new()) };
    }

    /// Runs `hook` once, at the next mark, or call the tests only record ([`native`]), named `name`
    /// on the calling thread: a seam between two steps of the code under test.
    pub(crate) fn at_mark(name: &'static str, hook: impl FnOnce(HWND) + 'static) {
        HOOKS.with_borrow_mut(|hooks| hooks.push((name, Box::new(hook))));
    }

    type PostHook = Box<dyn FnOnce() + Send>;

    static BEFORE_POST: Mutex<Option<PostHook>> = Mutex::new(None);

    /// Runs `hook` once, on whichever thread next reaches the seam between a request's read of the
    /// event loop's dropped flag and its post.
    pub(crate) fn at_post(hook: impl FnOnce() + Send + 'static) {
        *BEFORE_POST.lock().unwrap() = Some(Box::new(hook));
    }

    /// The seam between a request's read of the dropped flag and its post.
    pub(crate) fn before_post() {
        let hook = BEFORE_POST.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    static DROPPED_REQUESTS: AtomicUsize = AtomicUsize::new(0);

    /// Captured by an equal level request queued for the event loop: counts the requests dropped,
    /// run or not.
    pub(crate) struct RequestToken;

    impl Drop for RequestToken {
        fn drop(&mut self) {
            DROPPED_REQUESTS.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// How many equal level requests were dropped.
    pub(crate) fn dropped_requests() -> usize {
        DROPPED_REQUESTS.load(Ordering::SeqCst)
    }

    pub(crate) fn outcome(outcome: Outcome) {
        call(Call::Outcome(outcome));
    }

    /// Starts recording, from an empty record.
    pub(crate) fn start() {
        RECORDS.lock().unwrap().clear();
        RECORDING.store(true, Ordering::SeqCst);
    }

    /// The calls recorded since [`start`], or since the last `take`.
    pub(crate) fn take() -> Vec<Record> {
        std::mem::take(&mut *RECORDS.lock().unwrap())
    }

    /// Makes every call for which `fault` returns true fail, until [`heal`].
    pub(crate) fn fail_when(fault: impl FnMut(&Call) -> bool + Send + 'static) {
        *FAULT.lock().unwrap() = Some(Box::new(fault));
    }

    pub(crate) fn heal() {
        *FAULT.lock().unwrap() = None;
    }
}

#[cfg(test)]
mod tests;
