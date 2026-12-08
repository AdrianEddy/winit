//! A window's owner changed in place, `set_owner_window`.
//!
//! The owner is written with `SetWindowLongPtrW(GWLP_HWNDPARENT)` ("GWLP_HWNDPARENT is used to
//! change the owner of a top-level window, not the parent of a child window"). The write moves
//! nothing in the z-order and changes no band, so the call puts the window and the windows of its
//! thread it owns in their bands and places them, with the level call's primitives: each call
//! positions one window ([`band`](super::band), [`place`](super::place)), names only the window,
//! those windows and the new owner, and never reads the z-order.
//!
//! In order, once the refusals and the reads have passed: the window is taken from its old owner
//! first (the detach), so that no demotion can propagate to it ("When a topmost window is made
//! non-topmost, its owners and its owned windows are also made non-topmost windows"); its family is
//! put in its bands; the window is placed directly above the new owner when they share a band (its
//! placement), which moves the new owner one place down; its owned windows are knit above it; and
//! the new owner is written (the attach). The taskbar style follows the owner (the taskbar step),
//! and the read-back checks every owner and band. A call that finds the owner already set never
//! places the window, unless it finishes an owner change a failed call left: that owed edge is
//! *marked*.

use std::ptr;

use tracing::warn;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{GA_PARENT, GA_ROOT, WS_EX_APPWINDOW};
use winit_core::error::{NotSupportedError, RequestError};
use winit_core::window::WindowId;

#[cfg(test)]
use super::trace;
use super::{
    Ask, BandTable, EventLoopRunner, Failure, Lifetime, Outcome, Pending, Placed, Seat, Stage, band,
    lifetime_of, place, read_back, read_band, registered, steps, sys,
};
use crate::window_state::{WindowFlags, WindowState};

/// The longest owner chain read for the cycle refusal: "There is a theoretical limit of 65,536
/// user handles per session".
const CHAIN_LIMIT: usize = 65_536;

/// Makes `owner`'s top-level window the owner of `w`, or leaves `w` without one (`None`), in
/// place. The caller has checked that the call runs on the event loop's thread. A `w` that no
/// longer names the window of `lifetime` (it was destroyed, and its handle reused) fails the call
/// before anything is read through it or written.
pub(crate) fn set_owner(
    w: HWND,
    lifetime: Lifetime,
    owner: Option<HWND>,
) -> Result<(), RequestError> {
    let Some((runner, state)) = registered(w, lifetime) else {
        return Err(os(Failure::NotThisWindow(w as isize)));
    };
    // The table, and the subclasses it keeps, end with the event loop.
    if runner.bands.dropped.get() {
        return Err(not_supported("the event loop is dropped"));
    }
    // A child or anchored window keeps its owner.
    let flags = state.lock().unwrap().window_flags;
    flags.owner_settable().map_err(RequestError::NotSupported)?;
    // The owner's top-level window, refused when it cannot own `w`.
    let r = match owner {
        Some(owner) => root_owner(w, owner)?,
        None => ptr::null_mut(),
    };

    #[cfg(test)]
    trace::mark("reseat");
    runner.bands.begin_call();
    let outcome = match steps(w, &runner, &state, Ask::Owner(r), None) {
        // A read before any write failed: nothing changed.
        Err(failure) => Outcome::Failed(failure),
        // Refused over declined work: nothing changed.
        Ok(Stage::Ended(outcome)) => outcome,
        Ok(Stage::Pending(pending)) => {
            let style = taskbar_step(w, &state, !pending.family.lost(&runner.bands, 0));
            finish(w, &state, &runner, *pending, style)
        },
    };
    runner.bands.end_call();
    #[cfg(test)]
    trace::outcome(outcome.clone());
    match outcome {
        Outcome::Unchanged | Outcome::Applied => Ok(()),
        Outcome::DeclinedWhole(declined) => {
            warn!("owner of {:x} not set: {declined}", w as isize);
            Err(not_supported("the owner change is declined over a window of another thread"))
        },
        Outcome::Blocked(declined) => {
            warn!("owner of {:x}: {declined}", w as isize);
            Err(not_supported("work in the family is declined over a window of another thread"))
        },
        Outcome::Failed(failure) => Err(os(failure)),
    }
}

fn not_supported(reason: &'static str) -> RequestError {
    RequestError::NotSupported(NotSupportedError::new(reason))
}

fn os(failure: Failure) -> RequestError {
    RequestError::Os(os_error!(failure))
}

/// The top-level window `R` of `owner` ("If hwndParent identifies a child window, the system
/// assigns ownership to the top-level parent window"), refused before any change when it cannot own
/// `w`: a message-only window, which "is not visible, has no z-order, cannot be enumerated", and
/// whose parent is not the desktop window, nor is the desktop window's own (it has neither a root
/// nor a parent); a window of another thread, since "creating a cross-thread parent/child or
/// owner/owned window relationship implicitly attaches the input queues", and positioning it could
/// wait on that thread; and `w` itself, or a window `w` owns, directly or through its owners.
fn root_owner(w: HWND, owner: HWND) -> Result<HWND, RequestError> {
    if !sys::is_window(owner) {
        return Err(os(Failure::NotAWindow(owner as isize)));
    }
    let root = sys::ancestor(owner, GA_ROOT);
    if root.is_null() || sys::ancestor(root, GA_PARENT) != sys::desktop_window() {
        let reason = "a message-only window, or the desktop window, cannot own a window";
        return Err(not_supported(reason));
    }
    let thread = sys::thread(root);
    if thread == 0 {
        return Err(os(Failure::NoThread(root as isize)));
    }
    if thread != unsafe { GetCurrentThreadId() } {
        return Err(not_supported("an owner of another thread is not supported"));
    }
    let cycle = || not_supported("a window cannot be owned by itself or by a window it owns");
    let mut above = root;
    for _ in 0..CHAIN_LIMIT {
        if above == w {
            return Err(cycle());
        }
        above = sys::owner(above);
        if above.is_null() {
            return Ok(root);
        }
    }
    Err(cycle())
}

/// The top-level window R of the owner a window is created with, or why it cannot own one: an owner
/// that is not a window, a message-only window and the desktop window. An owner of another thread
/// is allowed at creation; the two threads' input queues are then attached.
pub(crate) fn creation_root(owner: HWND) -> Result<HWND, &'static str> {
    if !sys::is_window(owner) {
        return Err("the owner window is not a window");
    }
    let root = sys::ancestor(owner, GA_ROOT);
    if root.is_null() || sys::ancestor(root, GA_PARENT) != sys::desktop_window() {
        return Err("a message-only window, or the desktop window, cannot own a window");
    }
    Ok(root)
}

/// A window `w` just created owned by `r`, still hidden. Its owner must read `r`, and its band the
/// one its own level (`own_top`) or `r` gives it; a band off it is put right and read again. Then,
/// when `r` is of the loop's thread, in `w`'s band and hidden, `w` is placed directly above it.
/// Windows places a new window by the creating thread's own windows, not by its owner: above a
/// shown owner of the thread, which is one of them, and placing it there too would put it below
/// older windows; possibly below a hidden one. An owner of another thread is never placed, which
/// would position a window of another thread: `w` can stand below it, shown or hidden, until it is
/// activated. A failed read or call is the creation's failure.
///
/// The checks are a call of the band table's, which tracks `w` and `r` by their lifetimes: `w`'s,
/// `w_lifetime`, the one the runner registered it with; and `r`'s when `w` is to be placed above
/// it, a winit window's as the runner registered it, and a window's winit did not create as it
/// gets it with the subclass, installed before the first write. A window procedure can destroy
/// either during a call (`r` with `w`, which it owns): no later call names a window destroyed, and
/// the creation fails naming it.
pub(crate) fn seat_at_creation(
    runner: &EventLoopRunner,
    (w, w_lifetime): (HWND, Lifetime),
    r: HWND,
    own_top: bool,
) -> Result<(), Failure> {
    #[cfg(test)]
    trace::mark_window("creation seat", w);
    runner.bands.begin_call();
    let seated = seat_owned(runner, (w, w_lifetime), r, own_top);
    runner.bands.end_call();
    seated
}

fn seat_owned(
    runner: &EventLoopRunner,
    (w, w_lifetime): (HWND, Lifetime),
    r: HWND,
    own_top: bool,
) -> Result<(), Failure> {
    let table = &runner.bands;
    if sys::owner(w) != r {
        return Err(Failure::Attach(w as isize, r as isize));
    }
    let r_top = read_band(r)?;
    let target = own_top || r_top;
    let ours = sys::thread(r) == unsafe { GetCurrentThreadId() };
    let placing = r_top == target && ours && !sys::is_visible(r);
    if placing && !runner.is_registered(WindowId::from_raw(r as usize)) {
        table.install(&[r]).map_err(|hwnd| Failure::Subclass(hwnd as isize))?;
    }
    let r_lifetime = if placing { lifetime_of(runner, r) } else { Lifetime::default() };
    let lost = || match (table.destroyed(w, w_lifetime), table.destroyed(r, r_lifetime)) {
        (true, _) => Some(w),
        (_, true) => Some(r),
        _ => None,
    };
    let fail =
        |failure: Failure| Err(lost().map_or(failure, |gone| Failure::Destroyed(gone as isize)));
    if read_band(w)? != target && !band(w, target) {
        return fail(Failure::Band(w as isize));
    }
    // The band call's messages can destroy either window: the placement names neither then.
    if let Some(gone) = lost() {
        return Err(Failure::Destroyed(gone as isize));
    }
    if placing && place(w, r, || lost().is_none()) != Placed::Done {
        return fail(Failure::Place(w as isize, r as isize));
    }
    match lost() {
        Some(gone) => Err(Failure::Destroyed(gone as isize)),
        None => Ok(()),
    }
}

/// The taskbar bit, `WS_EX_APPWINDOW`, that `flags` ask for: an owned window has none.
fn wanted_taskbar_bit(flags: WindowFlags) -> u32 {
    flags.to_window_styles().1 & WS_EX_APPWINDOW
}

/// Whether `w`'s taskbar bit is off what its flags ask for, with an owner (`owned`) or without
/// one. A failed read counts as off: the taskbar step then reports it.
pub(super) fn taskbar_off(w: HWND, mut flags: WindowFlags, owned: bool) -> bool {
    flags.set_owned(owned);
    sys::ex_style(w).is_none_or(|style| style & WS_EX_APPWINDOW != wanted_taskbar_bit(flags))
}

/// The taskbar step's writes.
#[derive(Clone, Copy, Debug, Default)]
struct Style {
    /// A style write was made, successful or not: the read-back runs after it.
    wrote: bool,
    /// The style could not be read, or its write failed.
    failed: bool,
}

/// The taskbar step, at every call that is not refused, after a failure too: the cached owned flag
/// from `w`'s owner as it reads now, and the native taskbar bit when it differs from what that
/// owner asks for, read-modify-write of that bit only. The flag matters even when the native bit
/// agrees: a later flag change writes the whole extended style from the flags. "If you want to
/// dynamically change a window's style to one that does not support visible taskbar buttons, you
/// must hide the window first": the call does not, so a caller that minds the button sets the owner
/// while the window is hidden. It runs before the read-back: the write sends the window
/// `WM_STYLECHANGING` and `WM_STYLECHANGED`, where a window procedure could re-own it. A window
/// destroyed during the call (`alive` false) gets none.
fn taskbar_step(w: HWND, state: &std::sync::Mutex<WindowState>, alive: bool) -> Style {
    if !alive {
        return Style::default();
    }
    let owned = !sys::owner(w).is_null();
    let flags = {
        let mut state = state.lock().unwrap();
        state.window_flags.set_owned(owned);
        state.window_flags
    };
    let Some(style) = sys::ex_style(w) else {
        return Style { wrote: false, failed: true };
    };
    let wanted = wanted_taskbar_bit(flags);
    if style & WS_EX_APPWINDOW == wanted {
        return Style::default();
    }
    let written = sys::set_ex_style(w, (style & !WS_EX_APPWINDOW) | wanted);
    Style { wrote: true, failed: !written }
}

/// W's placement: `w` directly above `r` ([`place`]): no write names `w` or `r` once `lost` finds
/// either destroyed. Once both calls are made, `w`'s owner is read: still `r`, the edge is made,
/// and a mark on it is spent; otherwise a window procedure re-owned `w` during the step, and a mark
/// carries to the owner the call's end reads.
pub(super) fn place_w(
    w: HWND,
    r: HWND,
    lost: impl FnOnce() -> bool,
    table: &BandTable,
    seat: &mut Seat,
) -> Option<Failure> {
    match place(w, r, || !lost()) {
        Placed::Failed => return Some(Failure::Place(w as isize, r as isize)),
        Placed::Gone => return None,
        Placed::Done => {},
    }
    seat.placed = true;
    seat.owner_after_place = sys::owner(w);
    if seat.owner_after_place == r {
        table.drop_edge(w, r);
    }
    None
}

/// Whether a failed call leaves `w`'s own edge, above the owner the call's end reads
/// (`owner_now`), marked: it stands for an owner change a failed call left unfinished, which only
/// a call naming that owner finishes, by its placement of `w`.
/// - An owner change to `r` marks it when it did not finish its own change (its placement of `w`,
///   when needed, or the attach did not complete) and changed something of `w`'s: its detach took,
///   it made a band call on `w`, or `w`'s owner now is not the one it found. One that finished its
///   change owes the edge unmarked, whatever failed after.
/// - A call that entered with the edge marked keeps the mark until it makes the edge: spent when
///   the placement of `w` completed with `w` still owned by `r`; otherwise it carries to the owner
///   read now.
/// - An owner change to none never marks: it places no `w`.
fn w_marked(r: HWND, seat: &Seat, owner_now: HWND) -> bool {
    if r.is_null() {
        false
    } else if seat.change {
        let finished = (!seat.place_needed || seat.placed) && seat.attached;
        let changed = seat.detached || seat.banded || owner_now != seat.found;
        !finished && changed
    } else {
        seat.marked && !(seat.placed && seat.owner_after_place == r)
    }
}

/// The read-back and the call's end. The read-back compares every owner and band; then the call
/// settles its classifications' claims, and, if it failed, owes the current edges of its family.
/// - A failed owner, band or placement write fails the call, keeping the repair state whatever the
///   read-back finds. A call whose only such write was a failed detach moved nothing: it owes
///   nothing and claims nothing, and its read-back compares against what it read before the
///   detach.
/// - A member destroyed during the call, or the owner the call names, fails it.
/// - A failed taskbar step, or a taskbar bit a window procedure kept, fails the call but neither
///   sets nor keeps the repair state.
fn finish(
    w: HWND,
    state: &std::sync::Mutex<WindowState>,
    runner: &EventLoopRunner,
    p: Pending,
    style: Style,
) -> Outcome {
    let table = &runner.bands;
    let r = p.owner;
    let w_gone = p.family.lost(table, 0);
    // `w`'s owner as the end reads it. The cached owned flag follows it, with no native write, so
    // that a later flag change writes the taskbar bit that owner asks for.
    let owner_now = if w_gone { ptr::null_mut() } else { sys::owner(w) };
    let flags = {
        let mut state = state.lock().unwrap();
        if !w_gone {
            state.window_flags.set_owned(!owner_now.is_null());
        }
        state.window_flags
    };
    // `w`'s entries above an owner it no longer has go.
    table.retain_edges(|x, recorded| x != w || recorded == owner_now);
    let marked = w_marked(r, &p.seat, owner_now);
    // A member destroyed during the call, or the owner the call names.
    let r_lost = !r.is_null() && table.destroyed(r, p.owner_lifetime);
    let lost = p.family.destroyed(table).or(r_lost.then_some(r));
    let fail = |failure: Failure| -> Outcome {
        state.lock().unwrap().owner_repair = true;
        let mut used = p.used.clone();
        used.extend(p.family.classify(table, &p.own_top));
        p.family.owe_current_edges(runner, false, marked);
        table.settle_claims(p.family.w(), &used, &p.declined_windows, false);
        Outcome::Failed(failure)
    };

    if p.seat.detach_failed {
        if let Some(lost) = lost {
            return fail(Failure::Destroyed(lost as isize));
        }
        // Nothing moved: compared against `w`'s owner and the bands as the call read them. The
        // repair state stays set, as after any failed owner write: it is set again, since a call
        // made re-entrantly during this one can have ended clean and cleared it.
        return match read_back(w, &p, table, p.seat.found, &p.band) {
            Err(mismatch) => fail(mismatch),
            Ok(()) => {
                state.lock().unwrap().owner_repair = true;
                table.release_holds(&p.used);
                Outcome::Failed(Failure::Detach(w as isize))
            },
        };
    }
    if let Some(failure) = p.failed {
        return fail(failure);
    }
    if let Some(lost) = lost {
        return fail(Failure::Destroyed(lost as isize));
    }
    let clean = || {
        for &(x, owner) in &p.across {
            table.drop_edge(x, owner);
        }
        table.settle_claims(p.family.w(), &p.used, &p.declined_windows, true);
    };
    let style_failure = style.failed.then_some(Failure::Style(w as isize));
    if !p.active && !style.wrote {
        // The no-op gate's path: nothing was written.
        clean();
        return match style_failure {
            Some(failure) => Outcome::Failed(failure),
            None if p.declined.is_empty() => Outcome::Unchanged,
            None => Outcome::Blocked(p.declined),
        };
    }
    if let Err(mismatch) = read_back(w, &p, table, r, &p.effective) {
        return fail(mismatch);
    }
    state.lock().unwrap().owner_repair = false;
    clean();
    // A window procedure can keep the old taskbar bit through `WM_STYLECHANGING`.
    let kept = style.wrote && !style.failed && taskbar_off(w, flags, !owner_now.is_null());
    match style_failure.or(kept.then_some(Failure::Taskbar(w as isize))) {
        Some(failure) => Outcome::Failed(failure),
        None if p.declined.is_empty() => Outcome::Applied,
        None => Outcome::Blocked(p.declined),
    }
}

#[cfg(test)]
mod tests;
