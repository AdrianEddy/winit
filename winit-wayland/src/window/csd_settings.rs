//! The desktop settings that client-side decorations are drawn with.
//!
//! Reading them starts helper processes and waits for them (`sctk_adwaita::DesktopSettings::read`),
//! so they are read on a thread of their own: once when the event loop is created, or for the first
//! frame where the compositor can decorate windows itself and may leave the loop without one; and
//! again when the application asks
//! ([`crate::ActiveEventLoopExtWayland::reload_decoration_settings`]), when a window is created or
//! its theme is reset in [`DecorationSettingsRefresh::OnWindowCreation`], and a few times, with a
//! back-off, while a setting could not be read. Every window's frame is made from the current
//! reading, and is given each newer one; the event loop's thread never reads, and waits for the
//! first reading once at most, briefly.

use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{io, thread};

use sctk_adwaita::DesktopSettings;

use crate::DecorationSettingsRefresh;

/// How long the first frame waits for the first reading before it is drawn with the defaults (and
/// given the reading once it comes). It is the settings portal's own reply budget.
pub(crate) const FIRST_FRAME_WAIT: Duration = Duration::from_millis(100);

/// The pauses before the reads that retry settings that could not be read. After the last one only
/// what asks for a reading retries, and starts them again: a desktop that cannot answer is not
/// asked for as long as the loop runs.
pub(crate) const RETRY_BACKOFF: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(16),
];

/// What a read reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ReadKind {
    /// The settings a reading owes, the others kept.
    Owed,
    /// Every setting.
    Full,
}

/// What the settings tell the event loop's thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Notice {
    /// A reading was published (or a read failed and left a retry owed): give the frames the
    /// current reading, and arm or disarm the retry.
    Changed,
}

/// Reads one reading, in production `DesktopSettings::read` or `read_owed`.
pub(crate) type Reader =
    Box<dyn Fn(ReadKind, Option<&DesktopSettings>) -> DesktopSettings + Send + Sync>;
/// Runs a read, in production on a thread of its own.
pub(crate) type Spawner = Box<dyn Fn(Box<dyn FnOnce() + Send>) -> io::Result<()> + Send + Sync>;
/// Wakes the event loop's thread with a notice, and tells whether the event loop is still there. It
/// is called with the state locked.
pub(crate) type Notifier = Box<dyn Fn(Notice) -> bool + Send + Sync>;

/// The decoration settings shared by the event loop and every window.
pub(crate) struct DecorationSettings {
    state: Mutex<State>,
    ready: Condvar,
    read: Reader,
    spawn: Spawner,
    notify: Notifier,
}

#[derive(Debug)]
struct State {
    /// The latest reading and its generation; `None` until the first read ends.
    current: Option<(u64, DesktopSettings)>,
    /// A read is running.
    in_flight: bool,
    /// A read was asked for while one ran: it follows that one.
    reread: Option<ReadKind>,
    /// The generation the next read takes.
    next_generation: u64,
    /// The first visible frame has come. It alone waits for the first reading.
    first_frame_came: bool,
    /// The frame being made is the first, and came before the first reading, which is its own.
    first_reading_is_the_frames: bool,
    /// A retry is owed, and what it reads: every setting after a read that failed (it marked
    /// nothing owed), the owed ones after a reading that left some unread.
    debt: Option<ReadKind>,
    /// The event loop has a retry scheduled.
    retry_scheduled: bool,
    /// The back-off step of the next retry.
    backoff_step: usize,
    refresh: DecorationSettingsRefresh,
    /// The frames that waited for the first reading.
    #[cfg(test)]
    startup_waits: usize,
}

/// What the event loop does with its retry timer after a notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    /// Arm it to fire after this pause.
    Arm(Duration),
    /// Nothing is owed any more: remove it.
    Cancel,
    /// Leave it as it is.
    Keep,
}

impl std::fmt::Debug for DecorationSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecorationSettings").field("state", &self.state).finish_non_exhaustive()
    }
}

impl DecorationSettings {
    /// The settings for an event loop that reads with sctk-adwaita on threads of its own.
    pub(crate) fn new(notify: Notifier) -> Arc<Self> {
        Self::with_parts(
            Box::new(|kind, current| match (kind, current) {
                (ReadKind::Owed, Some(current)) => current.read_owed(),
                _ => DesktopSettings::read(),
            }),
            Box::new(|read| {
                thread::Builder::new()
                    .name("winit-decoration-settings".into())
                    .spawn(read)
                    .map(drop)
            }),
            notify,
        )
    }

    pub(crate) fn with_parts(read: Reader, spawn: Spawner, notify: Notifier) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                current: None,
                in_flight: false,
                reread: None,
                next_generation: 1,
                first_frame_came: false,
                first_reading_is_the_frames: false,
                debt: None,
                retry_scheduled: false,
                backoff_step: 0,
                refresh: DecorationSettingsRefresh::default(),
                #[cfg(test)]
                startup_waits: 0,
            }),
            ready: Condvar::new(),
            read,
            spawn,
            notify,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start a read of `kind`, or have it follow the read that runs. It was asked for: if it
    /// fails, the retries start again, and the next one takes the place of the one scheduled.
    pub(crate) fn request(self: &Arc<Self>, kind: ReadKind) {
        {
            let mut state = self.lock();
            state.backoff_step = 0;
            state.retry_scheduled = false;
        }
        self.follow(kind);
    }

    fn follow(self: &Arc<Self>, kind: ReadKind) {
        let mut state = self.lock();
        if state.in_flight {
            state.reread = state.reread.max(Some(kind));
            return;
        }
        self.start(state, kind);
    }

    /// Start a read of `kind`, or of every setting if a failed read owes them, on the reader's
    /// thread. `state` holds no read.
    fn start(self: &Arc<Self>, mut state: MutexGuard<'_, State>, kind: ReadKind) {
        // An `Owed` read asked for before a read failed reads only what a reading marks owed, and a
        // failed read marks nothing: it would pay the failure's debt without reading anything.
        let kind = state.debt.map_or(kind, |debt| kind.max(debt));
        state.in_flight = true;
        let generation = state.next_generation;
        state.next_generation += 1;
        let base = state.current.as_ref().map(|(_, settings)| settings.clone());
        drop(state);

        let this = Arc::clone(self);
        let run = Box::new(move || this.run(kind, generation, base));
        if let Err(err) = (self.spawn)(run) {
            tracing::warn!("could not start reading the decoration settings: {err}");
            self.complete(generation, None);
        }
    }

    /// Read on the reader's thread, then complete the read.
    fn run(self: &Arc<Self>, kind: ReadKind, generation: u64, base: Option<DesktopSettings>) {
        let read = panic::catch_unwind(AssertUnwindSafe(|| {
            let reading = (self.read)(kind, base.as_ref());
            match (kind, &base) {
                // A full read is laid over the previous reading, so that what it could not read
                // keeps its value.
                (ReadKind::Full, Some(base)) => base.merged(&reading),
                _ => reading,
            }
        }));
        if read.is_err() {
            tracing::warn!("reading the decoration settings panicked");
        }
        self.complete(generation, read.ok());
    }

    /// End the read of `generation`, which gave `reading` (`None`: it did not run or panicked).
    /// Every read ends here, so a read asked for meanwhile always follows, and a failure always
    /// leaves a retry owed.
    fn complete(self: &Arc<Self>, generation: u64, reading: Option<DesktopSettings>) {
        let mut state = self.lock();
        match reading {
            Some(reading) => {
                if state.current.as_ref().is_none_or(|(current, _)| generation > *current) {
                    state.debt = reading.needs_retry().then_some(ReadKind::Owed);
                    if state.debt.is_none() {
                        state.backoff_step = 0;
                    }
                    state.current = Some((generation, reading));
                }
            },
            None => {
                if state.current.is_none() {
                    state.current = Some((generation, DesktopSettings::default()));
                }
                state.debt = Some(ReadKind::Full);
            },
        }
        state.in_flight = false;
        self.ready.notify_all();
        // Without the event loop nobody draws what is read, even if a window of it is still held.
        let heard = (self.notify)(Notice::Changed);
        let next = state.reread.take().filter(|_| heard);
        if let Some(kind) = next {
            self.start(state, kind);
        }
    }

    /// The reading a new frame is made from, and its generation (0 for the defaults). The first
    /// frame starts the first read if nothing has yet, and waits for it, up to
    /// [`FIRST_FRAME_WAIT`]; no frame waits after that.
    pub(crate) fn for_frame(self: &Arc<Self>) -> (u64, DesktopSettings) {
        let mut state = self.begin_frame();
        if state.first_reading_is_the_frames && state.current.is_none() {
            #[cfg(test)]
            {
                state.startup_waits += 1;
            }
            let started = Instant::now();
            let deadline = started + FIRST_FRAME_WAIT;
            while state.current.is_none() && state.in_flight {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                state =
                    self.ready.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
            }
            tracing::debug!(
                waited_us = started.elapsed().as_micros() as u64,
                answered = state.current.is_some(),
                "first decoration frame waited for the settings"
            );
        }
        state.current.clone().unwrap_or_else(|| (0, DesktopSettings::default()))
    }

    /// A frame is about to be visible: whether the first reading, if it is still to come, is its
    /// own, as it is the first one's, which has it started if nothing has yet.
    fn begin_frame(self: &Arc<Self>) -> MutexGuard<'_, State> {
        let mut state = self.lock();
        let first = !std::mem::replace(&mut state.first_frame_came, true);
        state.first_reading_is_the_frames = first && state.current.is_none();
        if state.first_reading_is_the_frames && !state.in_flight {
            self.start(state, ReadKind::Full);
            state = self.lock();
        }
        state
    }

    /// The latest reading and its generation (0 for the defaults), without waiting.
    pub(crate) fn current(&self) -> (u64, DesktopSettings) {
        self.lock().current.clone().unwrap_or_else(|| (0, DesktopSettings::default()))
    }

    /// The latest reading, with its generation, if it is newer than generation `shown`, the one a
    /// frame shows. Every update of a frame asks this under the frame's window lock and records
    /// the generation it takes in the same step, so a frame never goes back to an older reading.
    pub(crate) fn newer_than(&self, shown: u64) -> Option<(u64, DesktopSettings)> {
        let state = self.lock();
        let (generation, reading) = state.current.as_ref()?;
        is_newer(shown, *generation).then(|| (*generation, reading.clone()))
    }

    /// A window's frame was made: read again if the refresh mode says so and the frame didn't come
    /// before the first reading, or if a retry is owed that is neither scheduled nor running.
    pub(crate) fn frame_created(self: &Arc<Self>) {
        let kind = {
            let mut state = self.lock();
            let read_for_it = std::mem::take(&mut state.first_reading_is_the_frames);
            match state.refresh {
                DecorationSettingsRefresh::OnWindowCreation if read_for_it => None,
                DecorationSettingsRefresh::OnWindowCreation => Some(ReadKind::Full),
                DecorationSettingsRefresh::OnRequest
                    if !state.retry_scheduled && !state.in_flight =>
                {
                    state.debt
                },
                DecorationSettingsRefresh::OnRequest => None,
            }
        };
        if let Some(kind) = kind {
            self.request(kind);
        }
    }

    /// A frame that was made hidden is shown: it asked for no reading then
    /// (`WindowState::configure`), and asks as a new one does, but doesn't wait.
    pub(crate) fn frame_shown(self: &Arc<Self>) {
        drop(self.begin_frame());
        self.frame_created();
    }

    /// A window's theme was reset to the system's: read again in
    /// [`DecorationSettingsRefresh::OnWindowCreation`].
    pub(crate) fn theme_reset(self: &Arc<Self>) {
        if self.lock().refresh == DecorationSettingsRefresh::OnWindowCreation {
            self.request(ReadKind::Full);
        }
    }

    pub(crate) fn set_refresh(&self, refresh: DecorationSettingsRefresh) {
        self.lock().refresh = refresh;
    }

    /// What the event loop does with its retry timer after a notice: arm it when a retry is owed
    /// and none is scheduled (the back-off's next pause, while it has one), remove it when nothing
    /// is owed any more (the back-off then starts again), or leave it.
    pub(crate) fn schedule_retry(&self) -> Retry {
        let mut state = self.lock();
        if state.debt.is_none() {
            state.retry_scheduled = false;
            return Retry::Cancel;
        }
        if state.retry_scheduled || state.in_flight {
            return Retry::Keep;
        }
        let Some(&pause) = RETRY_BACKOFF.get(state.backoff_step) else { return Retry::Keep };
        state.retry_scheduled = true;
        state.backoff_step += 1;
        Retry::Arm(pause)
    }

    /// The retry could not be scheduled after all: the other triggers retry.
    pub(crate) fn retry_cancelled(&self) {
        self.lock().retry_scheduled = false;
    }

    /// The scheduled retry is due: read what is owed, if anything still is.
    pub(crate) fn retry_due(self: &Arc<Self>) {
        let owed = {
            let mut state = self.lock();
            state.retry_scheduled = false;
            state.debt
        };
        if let Some(kind) = owed {
            self.follow(kind);
        }
    }

    #[cfg(test)]
    pub(crate) fn debt(&self) -> Option<ReadKind> {
        self.lock().debt
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> bool {
        self.lock().in_flight
    }

    #[cfg(test)]
    pub(crate) fn startup_waits(&self) -> usize {
        self.lock().startup_waits
    }
}

/// Whether a frame that shows the reading of generation `shown` takes the reading of generation
/// `latest`: only a newer one, so that a slower update never puts an older reading back.
pub(crate) fn is_newer(shown: u64, latest: u64) -> bool {
    latest > shown
}

#[cfg(test)]
#[path = "csd_settings/tests.rs"]
mod tests;
