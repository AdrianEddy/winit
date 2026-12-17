use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{io, thread};

use sctk_adwaita::DesktopSettings;

use super::{
    DecorationSettings, FIRST_FRAME_WAIT, Notice, RETRY_BACKOFF, ReadKind, Retry, is_newer,
};
use crate::DecorationSettingsRefresh;

/// The settings under test, with a reader that answers from `answers`, a spawner that runs reads
/// on threads unless `refuse_spawn` is set, and the notices sent to the event loop.
struct Harness {
    settings: Arc<DecorationSettings>,
    answers: Arc<Mutex<Vec<Answer>>>,
    reads: Arc<Mutex<Vec<ReadKind>>>,
    /// The reads started, counted when they are started (on the caller's thread), whether or not
    /// their thread then could be.
    started: Arc<AtomicUsize>,
    refuse_spawn: Arc<AtomicBool>,
    notices: Receiver<Notice>,
}

/// What the stand-in reader does for one read.
enum Answer {
    Reading(DesktopSettings),
    Panic,
    /// Wait on the receiver, then answer.
    After(Receiver<()>, DesktopSettings),
    /// Wait on the receiver, then panic.
    PanicAfter(Receiver<()>),
}

fn dark() -> DesktopSettings {
    DesktopSettings::new(true, None, None)
}

fn light() -> DesktopSettings {
    DesktopSettings::new(false, None, None)
}

impl Harness {
    fn new() -> Self {
        let answers: Arc<Mutex<Vec<Answer>>> = Arc::default();
        let reads: Arc<Mutex<Vec<ReadKind>>> = Arc::default();
        let started = Arc::new(AtomicUsize::new(0));
        let refuse_spawn = Arc::new(AtomicBool::new(false));
        let (sender, notices) = mpsc::channel();
        let sender = Mutex::new(sender);
        let settings = {
            let answers = Arc::clone(&answers);
            let reads = Arc::clone(&reads);
            let started = Arc::clone(&started);
            let refuse_spawn = Arc::clone(&refuse_spawn);
            DecorationSettings::with_parts(
                Box::new(move |kind, base: Option<&DesktopSettings>| {
                    reads.lock().unwrap().push(kind);
                    // As `DesktopSettings::read_owed`: a reading that owes nothing is given back
                    // as it is, with no helper started.
                    if kind == ReadKind::Owed
                        && let Some(base) = base
                        && !base.needs_retry()
                    {
                        return base.clone();
                    }
                    let answer = answers.lock().unwrap().remove(0);
                    match answer {
                        Answer::Reading(reading) => reading,
                        Answer::Panic => panic!("a read that panics"),
                        Answer::After(go, reading) => {
                            let _ = go.recv();
                            reading
                        },
                        Answer::PanicAfter(go) => {
                            let _ = go.recv();
                            panic!("a read that panics");
                        },
                    }
                }),
                Box::new(move |read| {
                    started.fetch_add(1, Ordering::SeqCst);
                    if refuse_spawn.load(Ordering::SeqCst) {
                        return Err(io::Error::other("no thread for you"));
                    }
                    thread::spawn(read);
                    Ok(())
                }),
                Box::new(move |notice| {
                    let _ = sender.lock().unwrap().send(notice);
                }),
            )
        };
        Self { settings, answers, reads, started, refuse_spawn, notices }
    }

    fn answer(&self, answer: Answer) {
        self.answers.lock().unwrap().push(answer);
    }

    /// Wait for the next notice.
    fn notice(&self) -> Notice {
        self.notices.recv_timeout(Duration::from_secs(10)).expect("a notice")
    }

    fn idle(&self) {
        let start = Instant::now();
        while self.settings.in_flight() {
            assert!(start.elapsed() < Duration::from_secs(10), "the reads did not end");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }
}

#[test]
fn a_failed_first_spawn_gives_the_defaults_and_owes_a_retry_that_then_succeeds() {
    let harness = Harness::new();
    harness.refuse_spawn.store(true, Ordering::SeqCst);
    harness.settings.request(ReadKind::Full);
    assert_eq!(harness.notice(), Notice::Changed);
    let (_, reading) = harness.settings.current();
    assert_eq!(reading, DesktopSettings::default());
    assert_eq!(harness.settings.debt(), Some(ReadKind::Full), "a failed read owes every setting");
    assert!(!harness.settings.in_flight());
    // No frame waits on a read that never started.
    harness.settings.for_frame();
    assert_eq!(harness.settings.startup_waits(), 0);

    // The retry the event loop schedules then reads them all.
    assert_eq!(harness.settings.schedule_retry(), Retry::Arm(RETRY_BACKOFF[0]));
    harness.refuse_spawn.store(false, Ordering::SeqCst);
    harness.answer(Answer::Reading(dark()));
    harness.settings.retry_due();
    assert_eq!(harness.notice(), Notice::Changed);
    harness.idle();
    assert!(harness.settings.current().1.prefer_dark());
    assert_eq!(harness.settings.debt(), None);
    assert_eq!(harness.settings.schedule_retry(), Retry::Keep, "nothing owed: no retry");
}

#[test]
fn a_failed_spawn_after_a_reading_keeps_it_and_owes_a_retry() {
    let harness = Harness::new();
    harness.answer(Answer::Reading(dark()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();
    assert_eq!(harness.settings.debt(), None);

    harness.refuse_spawn.store(true, Ordering::SeqCst);
    harness.settings.request(ReadKind::Full);
    harness.notice();
    assert!(harness.settings.current().1.prefer_dark(), "the reading is kept");
    assert_eq!(harness.settings.debt(), Some(ReadKind::Full), "the failed request owes a retry");

    // The retry reads every setting, though the reading kept owes none.
    harness.refuse_spawn.store(false, Ordering::SeqCst);
    harness.answer(Answer::Reading(light()));
    assert!(matches!(harness.settings.schedule_retry(), Retry::Arm(_)));
    harness.settings.retry_due();
    harness.notice();
    harness.idle();
    assert!(!harness.settings.current().1.prefer_dark());
    assert_eq!(*harness.reads.lock().unwrap(), vec![ReadKind::Full, ReadKind::Full]);
}

#[test]
fn a_panicking_read_ends_and_the_read_asked_meanwhile_follows() {
    let harness = Harness::new();
    harness.answer(Answer::Reading(light()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();

    // A read that will panic, held while another is asked for.
    let (go, wait) = mpsc::channel();
    harness.answer(Answer::PanicAfter(wait));
    harness.settings.request(ReadKind::Full);
    harness.answer(Answer::Reading(dark()));
    harness.settings.request(ReadKind::Full);
    go.send(()).unwrap();
    harness.notice();
    harness.notice();
    harness.idle();
    // The read asked for during the panicking one followed it, with no outside trigger.
    assert_eq!(harness.reads.lock().unwrap().len(), 3);
    assert!(harness.settings.current().1.prefer_dark());
    assert_eq!(harness.settings.debt(), None, "the read that followed paid the panic's debt");
}

#[test]
fn a_panicking_read_with_nothing_behind_it_owes_a_retry() {
    let harness = Harness::new();
    let (go, wait) = mpsc::channel();
    harness.answer(Answer::After(wait, light()));
    harness.settings.request(ReadKind::Full);
    // A second request while the first runs is coalesced behind it.
    harness.answer(Answer::Panic);
    harness.settings.request(ReadKind::Full);
    harness.answer(Answer::Reading(dark()));
    harness.settings.request(ReadKind::Full);
    go.send(()).unwrap();
    harness.notice();
    harness.notice();
    harness.idle();
    // Two reads ran: the first and one coalesced follower, which panicked.
    assert_eq!(harness.reads.lock().unwrap().len(), 2);
    assert!(!harness.settings.current().1.prefer_dark(), "the panic kept the reading before");
    assert_eq!(harness.settings.debt(), Some(ReadKind::Full), "and left a retry owed");
    // The retry reads again.
    assert!(matches!(harness.settings.schedule_retry(), Retry::Arm(_)));
    harness.settings.retry_due();
    harness.notice();
    harness.idle();
    assert!(harness.settings.current().1.prefer_dark());
}

#[test]
fn the_first_frame_waits_once_for_the_first_reading() {
    let harness = Harness::new();
    let (go, wait) = mpsc::channel();
    harness.answer(Answer::After(wait, dark()));
    harness.settings.request(ReadKind::Full);

    let start = Instant::now();
    let (generation, reading) = harness.settings.for_frame();
    let waited = start.elapsed();
    assert!(waited >= FIRST_FRAME_WAIT - Duration::from_millis(5), "waited {waited:?}");
    assert!(waited < FIRST_FRAME_WAIT * 5, "waited {waited:?}");
    assert_eq!((generation, reading), (0, DesktopSettings::default()));
    assert_eq!(harness.settings.startup_waits(), 1);

    // A second frame doesn't wait, with the first read still running.
    harness.settings.for_frame();
    assert_eq!(harness.settings.startup_waits(), 1);

    go.send(()).unwrap();
    harness.notice();
    harness.idle();
    let (generation, reading) = harness.settings.for_frame();
    assert!(generation > 0 && reading.prefer_dark());
    assert_eq!(harness.settings.startup_waits(), 1);
}

#[test]
fn a_first_reading_that_comes_in_time_is_taken_at_once() {
    let harness = Harness::new();
    let (go, wait) = mpsc::channel();
    harness.answer(Answer::After(wait, dark()));
    harness.settings.request(ReadKind::Full);
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(10));
        go.send(()).unwrap();
    });
    let start = Instant::now();
    let (_, reading) = harness.settings.for_frame();
    assert!(reading.prefer_dark());
    assert!(start.elapsed() < FIRST_FRAME_WAIT);
    release.join().unwrap();
}

#[test]
fn a_stale_retry_reads_nothing() {
    let harness = Harness::new();
    harness.answer(Answer::Reading(dark()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();
    let started = harness.started();
    // A retry timer that fires with nothing owed starts no read.
    harness.settings.retry_due();
    assert_eq!(harness.started(), started);
}

#[test]
fn the_refresh_mode_decides_what_a_new_frame_reads() {
    let harness = Harness::new();
    harness.answer(Answer::Reading(light()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();

    // By default each new frame and each theme reset reads again.
    harness.answer(Answer::Reading(dark()));
    harness.settings.frame_created();
    harness.notice();
    harness.idle();
    assert!(harness.settings.current().1.prefer_dark());
    harness.answer(Answer::Reading(light()));
    harness.settings.theme_reset();
    harness.notice();
    harness.idle();
    assert_eq!(harness.started(), 3);

    // On request, neither does.
    harness.settings.set_refresh(DecorationSettingsRefresh::OnRequest);
    harness.settings.frame_created();
    harness.settings.theme_reset();
    assert_eq!(harness.started(), 3);
}

#[test]
fn on_request_a_new_frame_reads_what_is_owed_unless_a_retry_is_scheduled() {
    let harness = Harness::new();
    harness.settings.set_refresh(DecorationSettingsRefresh::OnRequest);
    harness.refuse_spawn.store(true, Ordering::SeqCst);
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.refuse_spawn.store(false, Ordering::SeqCst);
    assert_eq!(harness.settings.debt(), Some(ReadKind::Full));

    // A retry is scheduled: frames being made don't add reads.
    assert!(matches!(harness.settings.schedule_retry(), Retry::Arm(_)));
    for _ in 0..5 {
        harness.settings.frame_created();
    }
    assert_eq!(harness.started(), 1);

    // Without one, a new frame reads what is owed: every setting, after a failed read.
    harness.settings.retry_cancelled();
    harness.answer(Answer::Reading(dark()));
    harness.settings.frame_created();
    harness.notice();
    harness.idle();
    assert_eq!(*harness.reads.lock().unwrap(), vec![ReadKind::Full]);
    assert!(harness.settings.current().1.prefer_dark());
    assert_eq!(harness.settings.debt(), None);
}

#[test]
fn the_back_off_grows_and_starts_again_once_nothing_is_owed() {
    let harness = Harness::new();
    harness.refuse_spawn.store(true, Ordering::SeqCst);
    let mut pauses = Vec::new();
    for _ in 0..6 {
        harness.settings.request(ReadKind::Full);
        harness.notice();
        match harness.settings.schedule_retry() {
            Retry::Arm(pause) => pauses.push(pause),
            other => panic!("a retry is owed, got {other:?}"),
        }
        assert_eq!(harness.settings.schedule_retry(), Retry::Keep, "one retry at a time");
        // The timer fires and its read fails again.
        harness.settings.retry_due();
        harness.notice();
    }
    assert_eq!(&pauses[..4], &RETRY_BACKOFF);
    assert_eq!(pauses[4], RETRY_BACKOFF[3]);
    // The last failure's retry is scheduled, 16 s away, when a reload succeeds.
    assert_eq!(harness.settings.schedule_retry(), Retry::Arm(RETRY_BACKOFF[3]));
    harness.refuse_spawn.store(false, Ordering::SeqCst);
    harness.answer(Answer::Reading(dark()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();
    // Nothing is owed now: the scheduled retry is removed.
    assert_eq!(harness.settings.schedule_retry(), Retry::Cancel);
    assert_eq!(harness.settings.schedule_retry(), Retry::Keep);
    // Owed again later, the back-off starts from its first step, at once.
    harness.refuse_spawn.store(true, Ordering::SeqCst);
    harness.settings.request(ReadKind::Full);
    harness.notice();
    assert_eq!(harness.settings.schedule_retry(), Retry::Arm(RETRY_BACKOFF[0]));
}

/// Two frames updated in turns, as the loop's handler and `Window::set_theme` update a frame: each
/// takes the latest reading only if it is newer than the one it shows, and records it in the same
/// step, so neither shows an older reading after a newer one, and none takes the same one twice.
#[test]
fn frames_take_each_newer_reading_once_and_never_an_older_one() {
    let harness = Harness::new();
    assert_eq!(harness.settings.newer_than(0), None, "nothing read yet");
    harness.answer(Answer::Reading(light()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();

    // Generation 1: the first frame takes it, then its other updater finds nothing newer.
    let mut first = 0;
    let (generation, reading) = harness.settings.newer_than(first).expect("the first reading");
    first = generation;
    assert!(!reading.prefer_dark());
    assert_eq!(harness.settings.newer_than(first), None);

    // Generation 2 is read while a second frame still shows nothing.
    harness.answer(Answer::Reading(dark()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();
    let mut second = 0;
    let (generation, reading) = harness.settings.newer_than(second).expect("the latest reading");
    second = generation;
    assert!(reading.prefer_dark(), "a frame that shows nothing takes the latest, not the first");
    let (generation, reading) = harness.settings.newer_than(first).expect("the newer reading");
    first = generation;
    assert!(reading.prefer_dark());
    assert_eq!(first, second);
    assert_eq!(harness.settings.newer_than(first), None);
    assert_eq!(harness.settings.newer_than(second), None);
    assert!(!is_newer(first + 1, first), "an older reading never replaces a newer one");
}

/// Reads run one at a time: requests during a read coalesce into one following read.
#[test]
fn requests_during_a_read_coalesce() {
    let harness = Harness::new();
    let (go, wait) = mpsc::channel();
    harness.answer(Answer::After(wait, light()));
    harness.settings.request(ReadKind::Full);
    for _ in 0..10 {
        harness.settings.request(ReadKind::Owed);
    }
    assert_eq!(harness.started(), 1, "requests during a read start none");
    go.send(()).unwrap();
    harness.notice();
    harness.notice();
    harness.idle();
    assert_eq!(*harness.reads.lock().unwrap(), vec![ReadKind::Full, ReadKind::Owed]);
    assert_eq!(harness.started(), 2);
}

/// An `Owed` read asked for during a read that panics follows it as a full read: the panic owes
/// every setting, and an `Owed` read of a reading that owes none reads nothing.
#[test]
fn a_read_owed_behind_a_panicking_read_reads_every_setting() {
    let harness = Harness::new();
    harness.answer(Answer::Reading(light()));
    harness.settings.request(ReadKind::Full);
    harness.notice();
    harness.idle();

    let (go, wait) = mpsc::channel();
    harness.answer(Answer::PanicAfter(wait));
    harness.settings.request(ReadKind::Full);
    harness.settings.request(ReadKind::Owed);
    harness.answer(Answer::Reading(dark()));
    go.send(()).unwrap();
    harness.notice();
    harness.notice();
    harness.idle();
    assert_eq!(*harness.reads.lock().unwrap(), vec![
        ReadKind::Full,
        ReadKind::Full,
        ReadKind::Full
    ]);
    assert!(harness.settings.current().1.prefer_dark(), "the read that followed read them all");
    assert_eq!(harness.settings.debt(), None);
}
