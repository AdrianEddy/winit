//! An exit asked before the event loop's wait ends the loop at once: from `about_to_wait`, and at
//! the first iteration from `can_create_surfaces`, with no message queued and `ControlFlow::Wait`.
//!
//! winit allows one event loop per process, so each test runs in a process of its own
//! (cargo-nextest). The event loop's thread window is a top-level window, so each test makes the
//! event loop on a desktop of its own.

use std::cell::RefCell;
use std::io::Write as _;
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{mem, ptr};

use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetQueueStatus, MSG, PM_REMOVE, PeekMessageW, PostThreadMessageW,
    QS_ALLINPUT, WM_NULL,
};
use winit_core::application::ApplicationHandler;
use winit_core::event::{StartCause, WindowEvent};
use winit_core::event_loop::pump_events::{EventLoopExtPumpEvents, PumpStatus};
use winit_core::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProvider};
use winit_core::window::WindowId;

use crate::event_loop::{EventLoop, PlatformSpecificEventLoopAttributes};
use crate::test_support::Desktop;

/// How long `run_app` may take, from its call to its return.
const BOUND: Duration = Duration::from_secs(1);

/// How many messages the [`Watchdog`] posts before it gives up: a loop that has not returned after
/// them waits for something else, and the test fails instead of hanging.
const POSTS: u32 = 5;

/// Posts `WM_NULL` to the event loop's thread each time [`BOUND`] passes before `run_app` has
/// returned, and counts its posts: a loop that waits for a message then ends instead of hanging
/// the test. After [`POSTS`] of them it ends the test's process with an error.
struct Watchdog {
    returned: Sender<()>,
    thread: JoinHandle<u32>,
}

impl Watchdog {
    /// Watches the calling thread, the event loop's.
    fn start() -> Watchdog {
        let loop_thread = unsafe { GetCurrentThreadId() };
        let (returned, wait) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut posts = 0;
            while let Err(RecvTimeoutError::Timeout) = wait.recv_timeout(BOUND) {
                if posts == POSTS {
                    let message = format!("run_app has not returned after {POSTS} messages");
                    let _ = writeln!(std::io::stderr(), "{message}");
                    std::process::exit(101);
                }
                unsafe { PostThreadMessageW(loop_thread, WM_NULL, 0, 0) };
                posts += 1;
            }
            posts
        });
        Watchdog { returned, thread }
    }

    /// Stops it, once `run_app` has returned: the messages it had to post.
    fn posts(self) -> u32 {
        let _ = self.returned.send(());
        self.thread.join().unwrap()
    }
}

/// Dispatches every message queued for the calling thread, `WM_PAINT` included: the event loop's
/// thread window asks for a paint at each other message it gets, and answers the paint without
/// asking for another.
fn dispatch_queued() {
    let mut msg: MSG = unsafe { mem::zeroed() };
    while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
        unsafe { DispatchMessageW(&msg) };
    }
}

/// Where the application asks the exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// In `can_create_surfaces`, at the first iteration.
    AtFirstIteration,
    /// In the `about_to_wait` that follows the delivery of a proxy's wake-up.
    AfterWakeUp,
}

/// What the application saw: its handlers' calls, in order, when it first asked the exit, and
/// the kinds of message queued (`GetQueueStatus`'s `QS_*` flags) in the first `about_to_wait`
/// that ended with the exit asked.
#[derive(Default)]
struct Seen {
    calls: Vec<&'static str>,
    asked: Option<Instant>,
    queued: Option<u32>,
}

struct App {
    exit: Exit,
    woken: bool,
    seen: Rc<RefCell<Seen>>,
}

impl App {
    fn call(&self, name: &'static str) {
        self.seen.borrow_mut().calls.push(name);
    }

    fn ask_exit(&self, event_loop: &dyn ActiveEventLoop) {
        event_loop.exit();
        self.seen.borrow_mut().asked.get_or_insert_with(Instant::now);
    }
}

impl ApplicationHandler for App {
    fn new_events(&mut self, _: &dyn ActiveEventLoop, cause: StartCause) {
        self.call(match cause {
            StartCause::Init => "new_events(Init)",
            StartCause::WaitCancelled { .. } => "new_events(WaitCancelled)",
            _ => "new_events(another cause)",
        });
    }

    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.call("can_create_surfaces");
        event_loop.set_control_flow(ControlFlow::Wait);
        match self.exit {
            Exit::AtFirstIteration => {
                // What the event loop's creation queued would end the wait: raw input's arrival
                // of each device, for its thread window (`RIDEV_DEVNOTIFY`).
                dispatch_queued();
                self.ask_exit(event_loop);
            },
            // Wakes the loop once.
            Exit::AfterWakeUp => event_loop.create_proxy().wake_up(),
        }
    }

    fn proxy_wake_up(&mut self, _: &dyn ActiveEventLoop) {
        self.call("proxy_wake_up");
        self.woken = true;
    }

    fn window_event(&mut self, _: &dyn ActiveEventLoop, _: WindowId, _: WindowEvent) {
        self.call("window_event");
    }

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.call("about_to_wait");
        if self.exit == Exit::AfterWakeUp && self.woken {
            self.ask_exit(event_loop);
        }
        // The last handler before the wait, once the exit is asked: what the queue holds.
        let mut seen = self.seen.borrow_mut();
        if seen.asked.is_some() && seen.queued.is_none() {
            seen.queued = Some(unsafe { GetQueueStatus(QS_ALLINPUT) } >> 16);
        }
    }
}

/// Runs an application that asks the exit at `exit` with `run_app`, on a desktop of its own, under
/// a [`Watchdog`], and fails if the watchdog had to post. Returns the handlers' calls.
fn run(exit: Exit) -> Vec<&'static str> {
    Desktop::new().enter();
    let mut attributes =
        PlatformSpecificEventLoopAttributes { any_thread: true, ..Default::default() };
    let event_loop = EventLoop::new(&mut attributes).expect("one event loop per process");
    let seen = Rc::new(RefCell::new(Seen::default()));
    let app = App { exit, woken: false, seen: seen.clone() };

    let watchdog = Watchdog::start();
    Box::new(event_loop).run_app(Box::new(app)).unwrap();
    let returned = Instant::now();
    let posts = watchdog.posts();

    let Seen { calls, asked, queued } = seen.take();
    let took = returned - asked.expect("the application asked the exit");
    let _ = writeln!(std::io::stderr(), "{exit:?}: run_app returned {took:?} after exit()");
    // Gate: a queued message would end the wait, as it always did.
    assert_eq!(
        queued, Some(0),
        "{exit:?}: the queue held messages (QS_* {queued:#x?}) as the wait would begin"
    );
    assert_eq!(
        posts, 0,
        "{exit:?}: run_app returned {took:?} after the exit was asked, only once the watchdog had \
         posted a message to the loop's thread; calls {calls:?}"
    );
    calls
}

/// **An exit asked in `about_to_wait` ends the loop at once**, with no message queued and
/// `ControlFlow::Wait`: the loop's first wait ends at a proxy's wake-up, and the `about_to_wait`
/// after its delivery asks the exit. `new_events` follows it, as it follows a wait. Plant: the
/// wait made whatever the exit (red: the watchdog's message ends the wait).
#[test]
fn an_exit_asked_in_about_to_wait_ends_the_loop_at_once() {
    let calls = run(Exit::AfterWakeUp);
    assert_eq!(calls, [
        "new_events(Init)",
        "can_create_surfaces",
        "about_to_wait",
        "new_events(WaitCancelled)",
        "proxy_wake_up",
        "about_to_wait",
        "new_events(WaitCancelled)",
        // The loop's end calls it once more.
        "about_to_wait",
    ]);
}

/// **An exit asked in `can_create_surfaces` ends the loop at once**, at the first iteration, with
/// no message queued (the handler dispatches what the event loop's creation queued) and
/// `ControlFlow::Wait`: the iteration's `about_to_wait` and the `new_events` that follows it come,
/// and no wait. Plant: the wait made whatever the exit (red: the watchdog's message ends the
/// wait).
#[test]
fn an_exit_asked_at_the_first_iteration_ends_the_loop_at_once() {
    let calls = run(Exit::AtFirstIteration);
    assert_eq!(calls, [
        "new_events(Init)",
        "can_create_surfaces",
        "about_to_wait",
        "new_events(WaitCancelled)",
        // The loop's end calls it once more.
        "about_to_wait",
    ]);
}

/// An application pumped with `pump_app_events`: it asks the exit in the trailing `about_to_wait`
/// of the pump call `exit_at`, the second `about_to_wait` of the call (the first comes before the
/// call's wait).
struct Pumped {
    exit_at: u32,
    call: u32,
    about_to_wait: u32,
    asked_in: Option<u32>,
}

impl ApplicationHandler for Pumped {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn window_event(&mut self, _: &dyn ActiveEventLoop, _: WindowId, _: WindowEvent) {}

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.about_to_wait += 1;
        if self.call == self.exit_at && self.about_to_wait == 2 && self.asked_in.is_none() {
            event_loop.exit();
            self.asked_in = Some(self.call);
        }
    }
}

/// **An exit asked in the last handler of a `pump_app_events` call ends the loop in that call**:
/// the application pumps with a zero timeout under `ControlFlow::Wait` and asks the exit only in
/// the third call's trailing `about_to_wait`, the handler that precedes the caller's own wait; that
/// call returns `PumpStatus::Exit`, so a caller that waits on its own events between calls does
/// not wait with the exit asked. Plant: the call returning `PumpStatus::Continue` after its
/// trailing `about_to_wait` (red: the exit comes one call late).
#[test]
fn an_exit_asked_at_the_end_of_a_pump_ends_the_loop_in_that_call() {
    Desktop::new().enter();
    let mut attributes =
        PlatformSpecificEventLoopAttributes { any_thread: true, ..Default::default() };
    let mut event_loop = EventLoop::new(&mut attributes).expect("one event loop per process");
    let mut app = Pumped { exit_at: 2, call: 0, about_to_wait: 0, asked_in: None };
    let mut exited_in = None;
    for call in 0..10 {
        app.call = call;
        app.about_to_wait = 0;
        let status = event_loop.pump_app_events(Some(Duration::ZERO), &mut app);
        if let PumpStatus::Exit(code) = status {
            assert_eq!(code, 0);
            exited_in = Some(call);
            break;
        }
    }
    assert_eq!(app.asked_in, Some(2), "gate: the exit asked in the third call");
    assert_eq!(exited_in, app.asked_in, "the call that asked the exit returned `Exit`");
}
