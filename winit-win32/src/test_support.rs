//! What the unit tests that make windows share: a desktop of the test's own, an event loop on it,
//! windows of the test's thread that winit did not create, a second thread with windows of its own
//! that can be paused, and reads of the desktop's order.
//!
//! Every such test makes its windows on a desktop of its own: no other process has windows there,
//! so the order of its windows is the test's alone, and nothing it does reaches the input desktop.
//! winit allows one event loop per process, so each test runs in a process of its own
//! (cargo-nextest).

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{mem, ptr};

use windows_sys::Win32::Foundation::{GENERIC_ALL, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::StationsAndDesktops::{CreateDesktopW, SetThreadDesktop};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetActiveWindow, GetLastInputInfo, LASTINPUTINFO,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CallNextHookEx, CreateWindowExW, DestroyWindow, DispatchMessageW,
    GW_HWNDNEXT, GW_OWNER, GWL_EXSTYLE, GetTopWindow, GetWindow, HCBT_ACTIVATE, IsWindow,
    IsWindowVisible, PM_REMOVE, PeekMessageW, SW_SHOWNOACTIVATE, SetWindowsHookExW, ShowWindow,
    TranslateMessage, WH_CBT, WM_PAINT, WS_EX_TOPMOST, WS_POPUP,
};
use winit_core::application::ApplicationHandler;
use winit_core::event::WindowEvent;
use winit_core::event_loop::ActiveEventLoop as RootActiveEventLoop;
use winit_core::event_loop::run_on_demand::EventLoopExtRunOnDemand;
use winit_core::window::{WindowAttributes, WindowId};

use crate::event_loop::{ActiveEventLoop, EventLoop, PlatformSpecificEventLoopAttributes};
use crate::window::Window;
use crate::{WindowAttributesWindows, util};

/// A desktop the test made, by handle.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Desktop(isize);

impl Desktop {
    pub(crate) fn new() -> Desktop {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = util::encode_wide(format!(
            "winit-test-{}-{}-{}",
            unsafe { GetCurrentProcessId() },
            unsafe { GetCurrentThreadId() },
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let desktop = unsafe {
            CreateDesktopW(name.as_ptr(), ptr::null(), ptr::null(), 0, GENERIC_ALL, ptr::null())
        };
        assert!(!desktop.is_null(), "CreateDesktopW: {}", std::io::Error::last_os_error());
        Desktop(desktop as isize)
    }

    /// Puts the calling thread on the desktop, before its first window: "The SetThreadDesktop
    /// function will fail if the calling thread has any windows or any hooks on its current
    /// desktop".
    pub(crate) fn enter(self) {
        let entered = unsafe { SetThreadDesktop(self.0 as _) };
        assert_ne!(entered, 0, "SetThreadDesktop: {}", std::io::Error::last_os_error());
        // The thread's activations from here on, for the gates that rest on where Windows puts a
        // new window ([`activation_state`]). A thread hook, after the thread has entered.
        let thread = unsafe { GetCurrentThreadId() };
        let hook = unsafe {
            SetWindowsHookExW(WH_CBT, Some(record_activation), ptr::null_mut(), thread)
        };
        assert!(!hook.is_null(), "SetWindowsHookExW: {}", std::io::Error::last_os_error());
        FOREGROUND_AT_ENTRY.set(Some(can_set_foreground()));
    }
}

/// Whether the process can set the foreground window: `AllowSetForegroundWindow` for the process
/// itself, which "fails if the calling process cannot set the foreground window". While a thread
/// has never had an active window, this decides where Windows puts its new window: at the top of
/// its band while the process can, directly above the thread's highest visible window while it
/// cannot, as once a window of the thread is active. The session's activity changes it.
pub(crate) fn can_set_foreground() -> bool {
    unsafe { AllowSetForegroundWindow(GetCurrentProcessId()) != 0 }
}

thread_local! {
    /// The windows of the calling thread Windows was about to activate (`HCBT_ACTIVATE`), in
    /// order, since the thread entered its desktop.
    static ACTIVATIONS: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
    /// Whether the process could set the foreground window when the thread entered its desktop.
    static FOREGROUND_AT_ENTRY: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The thread's `WH_CBT` hook: records each activation of a window of the thread.
unsafe extern "system" fn record_activation(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        ACTIVATIONS.with_borrow_mut(|activations| activations.push(wparam as isize));
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

/// The thread's activation state, for a gate that rests on where Windows puts a new window: the
/// thread's active window, every activation of a window of the thread since it entered its
/// desktop, whether the process could set the foreground window then and can now
/// ([`can_set_foreground`]), and how long ago the session's last input came. `names` labels the
/// windows.
pub(crate) fn activation_state(names: &[(&str, HWND)]) -> String {
    let label = |hwnd: isize| match names.iter().find(|&&(_, h)| h as isize == hwnd) {
        Some((name, _)) => (*name).to_owned(),
        None if hwnd == 0 => "none".to_owned(),
        None => format!("{hwnd:x}"),
    };
    let active = label(unsafe { GetActiveWindow() } as isize);
    let activated: Vec<String> =
        ACTIVATIONS.with_borrow(|all| all.iter().map(|&hwnd| label(hwnd)).collect());
    let (at_entry, now) = (FOREGROUND_AT_ENTRY.get(), can_set_foreground());
    let mut input = LASTINPUTINFO { cbSize: mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    let idle = match unsafe { GetLastInputInfo(&mut input) } {
        0 => "unknown".to_owned(),
        _ => format!("{} ms", unsafe { GetTickCount() }.wrapping_sub(input.dwTime)),
    };
    format!(
        "active {active}, activated before {activated:?}, can set the foreground at entry \
         {at_entry:?} and now {now}, last input {idle} ago"
    )
}

/// What a fixture runs with: the event loop, inside its first handler, and the desktop.
pub(crate) struct Fixture<'a> {
    pub event_loop: &'a ActiveEventLoop,
    pub desktop: Desktop,
}

impl Fixture<'_> {
    pub(crate) fn window(&self, attributes: WindowAttributes) -> Window {
        Window::new(self.event_loop, attributes).expect("window creation")
    }
}

/// Window attributes for a test window: hidden, without drag and drop (which would initialize
/// OLE), and owned by `owner` if it is not null.
pub(crate) fn attributes(owner: HWND) -> WindowAttributes {
    let mut platform = WindowAttributesWindows::default().with_drag_and_drop(false);
    if !owner.is_null() {
        platform = platform.with_owner_window(owner);
    }
    WindowAttributes::default()
        .with_visible(false)
        .with_surface_size(dpi::PhysicalSize::new(300, 200))
        .with_platform_attributes(Box::new(platform))
}

thread_local! {
    /// The window events the event loop delivered to the application, in order.
    static DELIVERED: RefCell<Vec<(WindowId, String)>> = const { RefCell::new(Vec::new()) };
}

/// The window events delivered to the application so far, each window's id and the event.
pub(crate) fn delivered() -> Vec<(WindowId, String)> {
    DELIVERED.with_borrow(|delivered| delivered.clone())
}

/// What a test runs inside the event loop.
pub(crate) type FixtureFn = Box<dyn FnOnce(&Fixture<'_>)>;

/// Where a fixture's result waits for the end of its event loop's run.
type Outcome = Rc<RefCell<Option<thread::Result<()>>>>;

/// Runs `fixture` inside the first handler of a new event loop, on a desktop of the test's own,
/// then ends the loop. A panic in the fixture fails the test once the loop has ended.
pub(crate) fn run(fixture: impl FnOnce(&Fixture<'_>) + 'static) {
    runs(vec![Box::new(fixture)]);
}

/// Runs each fixture inside the first handler of a run of its own (`run_app_on_demand`), in order,
/// all on one event loop on a desktop of the test's own, and ends each run after its fixture. What
/// a run leaves, its windows and the event loop's state, is there for the next.
pub(crate) fn runs(fixtures: Vec<FixtureFn>) {
    runs_then(fixtures, || {});
}

/// [`runs`], then drops the event loop and runs `after`, on the same thread: windows outlive their
/// event loop.
pub(crate) fn runs_then(fixtures: Vec<FixtureFn>, after: impl FnOnce()) {
    runs_around_drop(fixtures, || {}, after);
}

/// [`runs`], then `before_drop`, then drops the event loop and runs `after`, all on the same
/// thread.
pub(crate) fn runs_around_drop(
    fixtures: Vec<FixtureFn>,
    before_drop: impl FnOnce(),
    after: impl FnOnce(),
) {
    struct App {
        fixture: Option<FixtureFn>,
        desktop: Desktop,
        result: Outcome,
    }

    impl ApplicationHandler for App {
        fn can_create_surfaces(&mut self, event_loop: &dyn RootActiveEventLoop) {
            let Some(fixture) = self.fixture.take() else { return };
            let active = event_loop.cast_ref::<ActiveEventLoop>().unwrap();
            let fixture_data = Fixture { event_loop: active, desktop: self.desktop };
            let result = panic::catch_unwind(AssertUnwindSafe(|| fixture(&fixture_data)));
            *self.result.borrow_mut() = Some(result);
            event_loop.exit();
        }

        fn window_event(&mut self, _: &dyn RootActiveEventLoop, id: WindowId, event: WindowEvent) {
            DELIVERED.with_borrow_mut(|delivered| delivered.push((id, format!("{event:?}"))));
        }
    }

    let desktop = Desktop::new();
    desktop.enter();
    let mut attributes =
        PlatformSpecificEventLoopAttributes { any_thread: true, ..Default::default() };
    let mut event_loop = EventLoop::new(&mut attributes).expect("one event loop per process");
    for fixture in fixtures {
        let result = Rc::new(RefCell::new(None));
        let mut app = App { fixture: Some(fixture), desktop, result: result.clone() };
        event_loop.run_app_on_demand(&mut app).unwrap();
        match result.take() {
            Some(Ok(())) => {},
            Some(Err(payload)) => panic::resume_unwind(payload),
            None => panic!("the fixture never ran"),
        }
    }
    before_drop();
    drop(event_loop);
    after();
}

/// A window of the calling thread that winit did not create: a hidden `STATIC` popup of
/// `ex_style`, owned by `owner` if it is not null.
pub(crate) fn raw_window(owner: HWND, ex_style: u32) -> HWND {
    let class = util::encode_wide("STATIC");
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class.as_ptr(),
            ptr::null(),
            WS_POPUP,
            60,
            60,
            240,
            160,
            owner,
            ptr::null_mut(),
            util::get_instance_handle(),
            ptr::null(),
        )
    };
    assert!(!hwnd.is_null(), "CreateWindowExW: {}", std::io::Error::last_os_error());
    hwnd
}

/// Shows a window without activating it.
pub(crate) fn show(hwnd: HWND) {
    unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
}

pub(crate) fn destroy(hwnd: HWND) {
    unsafe { DestroyWindow(hwnd) };
}

/// Dispatches the calling thread's pending messages, but `WM_PAINT`: inside a handler of the
/// event loop, a winit window answers its `WM_PAINT` with another one, so a pump that dispatched
/// them would never run dry. Sent messages are dispatched by the peek itself.
pub(crate) fn pump() {
    let mut msg = unsafe { mem::zeroed() };
    for (first, last) in [(0, WM_PAINT - 1), (WM_PAINT + 1, u32::MAX)] {
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), first, last, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Pumps the calling thread's messages until `done`, for at most `limit`. Returns whether `done`.
pub(crate) fn pump_until(mut done: impl FnMut() -> bool, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        pump();
        if done() {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// How long `f` takes.
pub(crate) fn timed(f: impl FnOnce()) -> Duration {
    let start = Instant::now();
    f();
    start.elapsed()
}

/// The bound under which no call may wait on another thread.
pub(crate) const NO_WAIT: Duration = Duration::from_millis(100);

/// Ends the test's process with an error naming `pin` unless dropped within `limit`: a deadlock
/// otherwise hangs the run instead of failing it.
pub(crate) struct Watchdog(Arc<AtomicBool>);

impl Watchdog {
    pub(crate) fn new(pin: &'static str, limit: Duration) -> Watchdog {
        let done = Arc::new(AtomicBool::new(false));
        let watched = done.clone();
        thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < limit {
                if watched.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if !watched.load(Ordering::SeqCst) {
                let message = format!("{pin}: the call did not return within {limit:?}");
                let _ = writeln!(std::io::stderr(), "{message}");
                std::process::exit(101);
            }
        });
        Watchdog(done)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// The desktop's top-level windows, top first. The tests read the order; the code under test never
/// does.
pub(crate) fn z_order() -> Vec<HWND> {
    let mut order = Vec::new();
    let mut hwnd = unsafe { GetTopWindow(ptr::null_mut()) };
    while !hwnd.is_null() {
        order.push(hwnd);
        hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
    }
    order
}

/// Whether `a` is above `b` in the desktop's order.
pub(crate) fn above(a: HWND, b: HWND) -> bool {
    let order = z_order();
    let at = |hwnd| order.iter().position(|&h| h == hwnd).expect("a window of the desktop");
    at(a) < at(b)
}

/// Whether `hwnd` is directly above `below`.
pub(crate) fn directly_above(hwnd: HWND, below: HWND) -> bool {
    unsafe { GetWindow(hwnd, GW_HWNDNEXT) == below }
}

/// Whether `hwnd` is above `below` with nothing between them but the input method's windows: the
/// thread's default IME window and the windows it owns. That window is owned by a window of the
/// thread, so a knit can place the input method's windows between a window and another window
/// their owner owns: siblings keep the order the enumeration gives them.
pub(crate) fn knit_above(hwnd: HWND, below: HWND) -> bool {
    let ime = unsafe { windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd(below) };
    let mut next = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
    while !next.is_null() && (next == ime || owner(next) == ime) {
        next = unsafe { GetWindow(next, GW_HWNDNEXT) };
    }
    next == below
}

/// The desktop's order, top first, with the windows named in `names` labelled: for a failure's
/// message.
pub(crate) fn labelled_order(names: &[(&str, HWND)]) -> String {
    let ime = names
        .first()
        .map(|&(_, hwnd)| unsafe { windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd(hwnd) });
    z_order()
        .into_iter()
        .map(|hwnd| match names.iter().find(|&&(_, h)| h == hwnd) {
            Some((name, _)) => format!("{name}{}", if topmost(hwnd) { "^" } else { "" }),
            None if Some(hwnd) == ime => "ime".to_owned(),
            None => {
                let mut class = [0u16; 64];
                let len = unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(
                        hwnd,
                        class.as_mut_ptr(),
                        class.len() as i32,
                    )
                };
                let class = String::from_utf16_lossy(&class[..len as usize]);
                let owner = owner(hwnd) as isize;
                let top = if topmost(hwnd) { "^" } else { "" };
                format!("{:x}[{class}<{owner:x}]{top}", hwnd as isize)
            },
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `hwnd` is below every visible window of the desktop. Hidden windows below it do not
/// count: the input method creates hidden windows of the thread whenever it loads, and a new
/// window can land below one placed at the bottom before.
pub(crate) fn at_bottom(hwnd: HWND) -> bool {
    let mut below = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
    while !below.is_null() {
        if unsafe { IsWindowVisible(below) } != 0 {
            return false;
        }
        below = unsafe { GetWindow(below, GW_HWNDNEXT) };
    }
    true
}

pub(crate) fn topmost(hwnd: HWND) -> bool {
    unsafe { util::get_window_long(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0 }
}

pub(crate) fn owner(hwnd: HWND) -> HWND {
    unsafe { GetWindow(hwnd, GW_OWNER) }
}

enum Request {
    Window { owner: isize, ex_style: u32, reply: Sender<isize> },
    Show(isize),
    Destroy(isize),
    Pause(Receiver<()>),
}

/// A second thread on the test's desktop. It makes windows on request and pumps its messages,
/// until it is paused: then it pumps nothing, so that a call that waits on it is seen.
pub(crate) struct ForeignThread {
    requests: Option<Sender<Request>>,
    thread: Option<JoinHandle<()>>,
}

/// While it lives, the thread pumps no message.
pub(crate) struct Paused(#[allow(dead_code)] Sender<()>);

impl ForeignThread {
    pub(crate) fn new(desktop: Desktop) -> ForeignThread {
        let (requests, receiver) = mpsc::channel();
        let thread = thread::spawn(move || {
            // A new thread starts on the process's desktop, not on its creator's.
            desktop.enter();
            loop {
                pump();
                match receiver.recv_timeout(Duration::from_millis(1)) {
                    Ok(Request::Window { owner, ex_style, reply }) => {
                        let made = raw_window(owner as HWND, ex_style) as isize;
                        let _ = reply.send(made);
                    },
                    Ok(Request::Show(hwnd)) => show(hwnd as HWND),
                    Ok(Request::Destroy(hwnd)) => destroy(hwnd as HWND),
                    Ok(Request::Pause(resume)) => {
                        let _ = resume.recv();
                    },
                    Err(mpsc::RecvTimeoutError::Timeout) => {},
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        ForeignThread { requests: Some(requests), thread: Some(thread) }
    }

    fn send(&self, request: Request) {
        self.requests.as_ref().unwrap().send(request).unwrap();
    }

    /// A hidden window of the thread, owned by `owner` if it is not null. The calling thread pumps
    /// its messages meanwhile, in case the creation sends it one.
    pub(crate) fn window(&self, owner: HWND, ex_style: u32) -> HWND {
        let (reply, window) = mpsc::channel();
        self.send(Request::Window { owner: owner as isize, ex_style, reply });
        let mut made = None;
        let done = pump_until(
            || {
                made = window.try_recv().ok();
                made.is_some()
            },
            Duration::from_secs(5),
        );
        assert!(done, "the second thread made no window");
        made.unwrap() as HWND
    }

    /// Shows one of the thread's windows without activating it, and waits until it is visible.
    pub(crate) fn show(&self, hwnd: HWND) {
        self.send(Request::Show(hwnd as isize));
        let visible = pump_until(|| unsafe { IsWindowVisible(hwnd) } != 0, Duration::from_secs(5));
        assert!(visible, "the second thread's window was not shown");
    }

    /// Destroys one of the thread's windows, and waits until it is gone.
    pub(crate) fn destroy(&self, hwnd: HWND) {
        self.send(Request::Destroy(hwnd as isize));
        let gone = pump_until(|| unsafe { IsWindow(hwnd) } == 0, Duration::from_secs(5));
        assert!(gone, "the second thread's window was not destroyed");
    }

    /// Stops the thread pumping messages until the returned value is dropped.
    pub(crate) fn pause(&self) -> Paused {
        let (resume, paused) = mpsc::channel();
        self.send(Request::Pause(paused));
        // Let the thread take the request.
        thread::sleep(Duration::from_millis(20));
        Paused(resume)
    }
}

impl Drop for ForeignThread {
    fn drop(&mut self) {
        drop(self.requests.take());
        let thread = self.thread.take().unwrap();
        // Its windows are destroyed as it ends; pump meanwhile, in case that sends this thread a
        // message.
        pump_until(|| thread.is_finished(), Duration::from_secs(5));
        let _ = thread.join();
    }
}
