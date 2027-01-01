//! A compositor the tests script, in the test's own process: no display server is needed, and a
//! test decides the order of every event its client reads, the orders no compositor at hand sends
//! included.
//!
//! The client under test blocks in round trips of its own (its event loop's creation and its
//! windows'), so a thread of its own serves it. A test scripts that thread with
//! [`Session::script`]: the script's events go out in one flush, so the client reads them in one
//! turn, with an `xdg_wm_base.ping` behind them, whose answer says the client dispatched them all.
//! One more turn follows, for what a turn defers to the next. Nothing waits for a time.
//!
//! Each test target compiles this module and uses a part of it.
#![allow(dead_code, reason = "each test target uses a part of the compositor")]

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{env, fs, mem};

use dpi::{LogicalSize, PhysicalSize};
use rustix::event::{PollFd, PollFlags};
use wayland_backend::client::Backend;
use wayland_client::Connection;
use wayland_protocols::wp::tablet::zv2::server::zwp_tablet_manager_v2::{self, ZwpTabletManagerV2};
use wayland_protocols::wp::tablet::zv2::server::zwp_tablet_seat_v2::{self, ZwpTabletSeatV2};
use wayland_protocols::wp::tablet::zv2::server::zwp_tablet_tool_v2::{self, ZwpTabletToolV2};
use wayland_protocols::wp::tablet::zv2::server::zwp_tablet_v2::{self, ZwpTabletV2};
use wayland_protocols::xdg::activation::v1::server::xdg_activation_token_v1::{
    self, XdgActivationTokenV1,
};
use wayland_protocols::xdg::activation::v1::server::xdg_activation_v1::{self, XdgActivationV1};
use wayland_protocols::xdg::decoration::zv1::server::zxdg_decoration_manager_v1::{
    self, ZxdgDecorationManagerV1,
};
use wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::{
    self, ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::server::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::server::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::server::xdg_wm_base::{self, XdgWmBase};
use wayland_protocols::xdg::xdg_output::zv1::server::zxdg_output_manager_v1::{
    self, ZxdgOutputManagerV1,
};
use wayland_protocols::xdg::xdg_output::zv1::server::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_server::backend::{ClientData, GlobalId, ObjectId};
use wayland_server::protocol::wl_buffer::{self, WlBuffer};
use wayland_server::protocol::wl_callback::{self, WlCallback};
use wayland_server::protocol::wl_compositor::{self, WlCompositor};
use wayland_server::protocol::wl_output::{self, WlOutput};
use wayland_server::protocol::wl_region::{self, WlRegion};
use wayland_server::protocol::wl_seat::{self, WlSeat};
use wayland_server::protocol::wl_shm::{self, WlShm};
use wayland_server::protocol::wl_shm_pool::{self, WlShmPool};
use wayland_server::protocol::wl_subcompositor::{self, WlSubcompositor};
use wayland_server::protocol::wl_subsurface::{self, WlSubsurface};
use wayland_server::protocol::wl_surface::{self, WlSurface};
use wayland_server::protocol::wl_touch::{self, WlTouch};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
    Resource,
};
use winit_core::application::ApplicationHandler;
use winit_core::event::WindowEvent;
use winit_core::event_loop::ActiveEventLoop;
use winit_core::event_loop::pump_events::{EventLoopExtPumpEvents, PumpStatus};
use winit_core::window::{Theme, Window, WindowAttributes, WindowId, WindowState};
use winit_wayland::{ActiveEventLoopExtWayland, DecorationSettingsRefresh, EventLoop};

/// Set in the process that runs a test's body (`scripted`).
const IN_CHILD: &str = "WINIT_SCRIPTED_COMPOSITOR";
/// The file that process leaves beside its socket once the body returned: a test name that matches
/// no test exits with success too, having run nothing.
const RAN: &str = "ran";
/// How long a test may take before its process is aborted, so a round trip the compositor never
/// answers fails the test.
const LIMIT: Duration = Duration::from_secs(60);

/// What the compositor advertises.
#[derive(Clone, Copy, Debug)]
pub struct Globals {
    pub outputs: &'static [OutputSpec],
    /// The version of `zxdg_output_manager_v1`, which decides whether an output's description ends
    /// with `zxdg_output_v1.done` (below 3) or `wl_output.done`. `None`: it is not advertised.
    pub xdg_output: Option<u32>,
    /// Whether it advertises `wl_subcompositor`, which client-side decorations need.
    pub subcompositor: bool,
    /// Whether it advertises `zxdg_decoration_manager_v1`, and decorates every window itself that
    /// doesn't ask for client-side decorations.
    pub decorates: bool,
}

/// An output, 1920 × 1080 pixels.
#[derive(Clone, Copy, Debug)]
pub struct OutputSpec {
    pub name: &'static str,
    /// Its left edge; its top edge is 0.
    pub x: i32,
    pub scale: i32,
    /// Whether the compositor describes it when the client binds it, `done` included, or only when
    /// the script does.
    pub described: bool,
}

/// Run `body` with a client on a compositor that advertises `globals`, in a process of its own:
/// an event loop can be created once in a process, and it finds its compositor through the
/// environment. `test` is the name of the calling test.
pub fn scripted(test: &str, globals: Globals, body: impl FnOnce(Session)) {
    scripted_with(test, globals, Setup::default(), body)
}

/// What a test sets up besides the compositor: its process's environment and its application.
#[derive(Clone, Debug, Default)]
pub struct Setup {
    /// Variables set in the process that runs the test's body.
    pub env: Vec<(String, String)>,
    pub app: AppConfig,
}

/// How the application makes its windows.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppConfig {
    /// The decoration settings' refresh mode, set before the first window.
    pub refresh: Option<DecorationSettingsRefresh>,
    /// The theme every window is made with.
    pub theme: Option<Theme>,
    /// Whether every window is made without decorations.
    pub undecorated: bool,
    /// What else every window is made with.
    pub attributes: Option<fn(WindowAttributes) -> WindowAttributes>,
}

/// [`scripted`], with `setup`.
pub fn scripted_with(test: &str, globals: Globals, setup: Setup, body: impl FnOnce(Session)) {
    if env::var_os(IN_CHILD).is_some() {
        thread::spawn(|| {
            thread::sleep(LIMIT);
            let _ = writeln!(io::stderr(), "the scripted test did not end in {LIMIT:?}");
            process::abort();
        });
        let socket = env::var_os("WAYLAND_DISPLAY").expect("the parent process names the socket");
        let socket = PathBuf::from(socket);
        let ran = socket.with_file_name(RAN);
        body(Session::start(socket, globals, setup.app));
        fs::write(ran, []).expect("the test reports that it ran");
        return;
    }

    static CHILDREN: AtomicUsize = AtomicUsize::new(0);
    let child = CHILDREN.fetch_add(1, Ordering::Relaxed);
    let directory = env::temp_dir().join(format!("winit-scripted-{}-{child}", process::id()));
    fs::create_dir(&directory).expect("a directory for the socket");
    let output = run_child(test, &directory, &setup.env);
    let ran = directory.join(RAN).exists();
    fs::remove_dir_all(&directory).expect("the socket's directory is removed");
    let (stdout, stderr) =
        (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(
        output.status.success() && ran,
        "{test} in its own process: {}, ran to its end: {ran}\n{stdout}\n{stderr}",
        output.status,
    );
}

fn run_child(test: &str, directory: &Path, vars: &[(String, String)]) -> process::Output {
    Command::new(env::current_exe().expect("the test's executable"))
        .args([test, "--exact", "--nocapture"])
        .envs(vars.iter().map(|(key, value)| (key, value)))
        .env(IN_CHILD, "1")
        .env("WAYLAND_DISPLAY", directory.join("wayland"))
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null())
        .output()
        .expect("the test's executable runs")
}

/// A client with one window, on a scripted compositor.
// The order the fields are dropped in: the window, its event loop, then the compositor.
pub struct Session {
    app: App,
    event_loop: EventLoop,
    compositor: Compositor,
}

impl Session {
    fn start(socket: PathBuf, globals: Globals, config: AppConfig) -> Self {
        let compositor = Compositor::start(socket, globals);
        let event_loop = EventLoop::new().expect("an event loop on the scripted compositor");
        let app = App { config, ..App::default() };
        let mut session = Self { app, event_loop, compositor };
        session.script(|_| {});
        assert!(session.app.window.is_some(), "the first turn creates the window");
        session
    }

    pub fn window(&self) -> &dyn Window {
        self.app.window.as_deref().expect("the session's window")
    }

    /// The session's first window, to use on another thread.
    pub fn shared_window(&self) -> Arc<dyn Window> {
        Arc::clone(self.app.window.as_ref().expect("the session's window"))
    }

    /// How often the application was told to draw.
    pub fn redraws(&self) -> usize {
        self.app.redraws
    }

    /// The sizes that the application was told of, in order.
    pub fn sizes(&self) -> &[PhysicalSize<u32>] {
        &self.app.sizes
    }

    /// How often the application was told to draw while the surface had another size than the one
    /// that it was told of last.
    pub fn redraws_at_another_size(&self) -> usize {
        self.app.redraws_at_another_size
    }

    /// Have the application show or hide the decorations as it is told of its next state.
    pub fn set_decorations_at_next_state(&mut self, shown: bool) {
        self.app.decorations_at_next_state = Some(shown);
    }

    /// Have the application show or hide the decorations as it is told of a surface this high.
    pub fn set_decorations_at_height(&mut self, height: u32, shown: bool) {
        self.app.decorations_at_height = Some((height, shown));
    }

    /// How long making each window took, the session's first window first.
    pub fn creation_times(&self) -> &[Duration] {
        &self.app.creation_times
    }

    /// Make another window, in the next turn, and return how long making it took. Turns follow
    /// until the window's first frame is drawn: the window is made after the turn's frames are
    /// refreshed, and nothing the compositor sends here starts another turn.
    pub fn create_window(&mut self) -> Duration {
        self.app.pending.push(Pending::CreateWindow);
        self.script(|_| {});
        self.settle();
        *self.app.creation_times.last().expect("the window was made")
    }

    /// Ask the event loop to read the decoration settings again, in the next turn.
    pub fn reload_decoration_settings(&mut self) {
        self.app.pending.push(Pending::Reload);
        self.turn();
    }

    /// Run turns that do not wait for a while, so that what the client's other threads finished
    /// is dispatched.
    pub fn settle(&mut self) {
        for _ in 0..20 {
            self.turn();
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Run `query` on the compositor, after every request the client has flushed.
    pub fn query<R: Send + 'static>(
        &self,
        query: impl FnOnce(&mut Server) -> R + Send + 'static,
    ) -> R {
        self.compositor.run(query)
    }

    /// Run the client's turns, each waiting without a timeout for something to happen, until
    /// `done` holds on the compositor. Only what the client does by itself can end a turn: nothing
    /// pings it or pumps it on a timer.
    pub fn wait_for(
        &mut self,
        what: &str,
        done: impl Fn(&mut Server) -> bool + Clone + Send + 'static,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.compositor.run(done.clone()) {
            assert!(Instant::now() < deadline, "waited for {what}");
            let status = self.event_loop.pump_app_events(None, &mut self.app);
            assert_eq!(status, PumpStatus::Continue, "the client lost its compositor");
            // An iteration's requests are flushed when the next one starts, before it waits: a
            // turn that does not wait sends them, as the client's next wait would. That turn can
            // draw as well, and nothing may come after it that would end the next wait.
            self.turn();
            self.flush();
        }
    }

    /// Send the client's requests, as its next wait would.
    fn flush(&self) {
        let display = self.event_loop.window_target().rwh_06_handle().display_handle();
        let rwh_06::RawDisplayHandle::Wayland(display) = display.expect("a display").as_raw()
        else {
            unreachable!("a Wayland event loop");
        };
        // SAFETY: the event loop keeps its connection open, and it is alive.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        Connection::from_backend(backend).flush().expect("the client's requests are sent");
    }

    /// Run `script` on the compositor and flush its events at once, then run the client's turns
    /// until it has dispatched them all, and one more. Returns what the application saw in those
    /// turns.
    pub fn script(&mut self, script: impl FnOnce(&mut Server) + Send + 'static) -> Vec<Entry> {
        self.app.log.clear();
        let ping = self.compositor.run(move |server| {
            script(server);
            server.ping()
        });
        while !self.compositor.run(move |server| server.pongs.contains(&ping)) {
            self.turn();
        }
        // The answer is seen after the turn that dispatched the ping or after the next one, by
        // which of the client's threads flushed it first. With one turn more, the next one has run
        // either way.
        self.turn();
        mem::take(&mut self.app.log)
    }

    /// Whether a turn that may wait for `time` does so: nothing wakes the client.
    pub fn idles(&mut self, time: Duration) -> bool {
        let start = Instant::now();
        let status = self.event_loop.pump_app_events(Some(time), &mut self.app);
        assert_eq!(status, PumpStatus::Continue, "the client lost its compositor");
        start.elapsed() >= time
    }

    /// A turn that does not wait: it reads what the compositor flushed.
    fn turn(&mut self) {
        let status = self.event_loop.pump_app_events(Some(Duration::ZERO), &mut self.app);
        assert_eq!(status, PumpStatus::Continue, "the client lost its compositor");
    }
}

/// What the application saw.
#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// `WindowEvent::ScaleFactorChanged`.
    Scale(f64),
    /// `WindowEvent::StateChanged`.
    State(WindowState),
    /// What `about_to_wait` read, at the end of a turn.
    Turn(Reading),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub monitors_generation: u64,
    pub window_outputs_generation: u64,
    pub current_monitor: Option<String>,
    pub scale_factor: f64,
}

/// The scales the application was told of, in order.
pub fn scales(log: &[Entry]) -> Vec<f64> {
    log.iter()
        .filter_map(|entry| match entry {
            Entry::Scale(scale) => Some(*scale),
            Entry::State(_) | Entry::Turn(_) => None,
        })
        .collect()
}

/// The states the application was told of, in order.
pub fn states(log: &[Entry]) -> Vec<WindowState> {
    log.iter()
        .filter_map(|entry| match entry {
            Entry::State(state) => Some(*state),
            Entry::Scale(_) | Entry::Turn(_) => None,
        })
        .collect()
}

/// What the last turn read.
pub fn last(log: &[Entry]) -> &Reading {
    log.iter()
        .rev()
        .find_map(|entry| match entry {
            Entry::Turn(reading) => Some(reading),
            Entry::Scale(_) | Entry::State(_) => None,
        })
        .expect("a script runs a turn")
}

#[derive(Default)]
struct App {
    config: AppConfig,
    window: Option<Arc<dyn Window>>,
    /// The windows made after the first.
    more_windows: Vec<Arc<dyn Window>>,
    creation_times: Vec<Duration>,
    pending: Vec<Pending>,
    log: Vec<Entry>,
    redraws: usize,
    redraws_at_another_size: usize,
    sizes: Vec<PhysicalSize<u32>>,
    decorations_at_next_state: Option<bool>,
    decorations_at_height: Option<(u32, bool)>,
}

/// What the application does at the end of its next turn.
#[derive(Clone, Copy, Debug)]
enum Pending {
    CreateWindow,
    Reload,
}

impl App {
    fn create_window(&mut self, event_loop: &dyn ActiveEventLoop) -> Arc<dyn Window> {
        let attributes = WindowAttributes::default()
            .with_surface_size(LogicalSize::new(400.0, 300.0))
            .with_theme(self.config.theme)
            .with_decorations(!self.config.undecorated);
        let attributes = match self.config.attributes {
            Some(with) => with(attributes),
            None => attributes,
        };
        let start = Instant::now();
        let window = event_loop.create_window(attributes).expect("a window");
        self.creation_times.push(start.elapsed());
        Arc::from(window)
    }
}

impl ApplicationHandler for App {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        if let Some(refresh) = self.config.refresh {
            event_loop.set_decoration_settings_refresh(refresh);
        }
        self.window = Some(self.create_window(event_loop));
    }

    fn window_event(&mut self, _: &dyn ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.log.push(Entry::Scale(scale_factor))
            },
            WindowEvent::StateChanged(state) => {
                self.log.push(Entry::State(state));
                if let Some(shown) = self.decorations_at_next_state.take() {
                    self.window.as_ref().expect("the window").set_decorations(shown);
                }
            },
            WindowEvent::RedrawRequested => {
                self.redraws += 1;
                let size = self.window.as_ref().map(|window| window.surface_size());
                self.redraws_at_another_size += usize::from(size != self.sizes.last().copied());
            },
            WindowEvent::SurfaceResized(size) => {
                self.sizes.push(size);
                if let Some((_, shown)) =
                    self.decorations_at_height.take_if(|(height, _)| *height == size.height)
                {
                    self.window.as_ref().expect("the window").set_decorations(shown);
                }
            },
            _ => {},
        }
    }

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        for pending in mem::take(&mut self.pending) {
            match pending {
                Pending::CreateWindow => {
                    let window = self.create_window(event_loop);
                    self.more_windows.push(window);
                },
                Pending::Reload => event_loop.reload_decoration_settings(),
            }
        }
        let window = self.window.as_deref().expect("the window is created first");
        self.log.push(Entry::Turn(Reading {
            monitors_generation: event_loop.monitors_generation().expect("a Wayland event loop"),
            window_outputs_generation: event_loop
                .window_outputs_generation()
                .expect("a Wayland event loop"),
            current_monitor: window
                .current_monitor()
                .map(|monitor| monitor.name().expect("a named output").into_owned()),
            scale_factor: window.scale_factor(),
        }));
    }
}

/// A script for the server's thread. Run once, it returns the answer to send once its events are
/// flushed.
type Script = Box<dyn FnOnce(&mut Server) -> Answer + Send>;
type Answer = Box<dyn FnOnce()>;

/// The compositor's thread.
struct Compositor {
    scripts: Option<Sender<Script>>,
    waker: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Compositor {
    fn start(socket: PathBuf, globals: Globals) -> Self {
        let listener = ListeningSocket::bind_absolute(socket).expect("the compositor's socket");
        let (scripts, received) = mpsc::channel();
        let (waker, woken) = UnixStream::pair().expect("a socket pair");
        woken.set_nonblocking(true).expect("a non-blocking socket");
        let thread = thread::Builder::new()
            .name("scripted compositor".into())
            .spawn(move || serve(&listener, globals, &received, &woken))
            .expect("the compositor's thread");
        Self { scripts: Some(scripts), waker, thread: Some(thread) }
    }

    /// Run `script` on the compositor's thread, after every request the client has flushed, and
    /// return its result once its events are flushed.
    fn run<R: Send + 'static>(&self, script: impl FnOnce(&mut Server) -> R + Send + 'static) -> R {
        let (answer, answered) = mpsc::channel();
        let script: Script = Box::new(move |server| {
            let result = script(server);
            Box::new(move || answer.send(result).expect("the test waits for the answer"))
        });
        self.scripts.as_ref().unwrap().send(script).expect("the compositor runs");
        self.wake();
        answered.recv().expect("the compositor runs the script")
    }

    fn wake(&self) {
        (&self.waker).write_all(&[0]).expect("the compositor's thread is woken");
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        // Without its scripts' sender the thread ends at its next wake-up. It may have ended
        // already, by a panic the test reports itself.
        drop(self.scripts.take());
        let _ = (&self.waker).write_all(&[0]);
        let _ = self.thread.take().unwrap().join();
    }
}

fn serve(
    listener: &ListeningSocket,
    globals: Globals,
    scripts: &Receiver<Script>,
    mut woken: &UnixStream,
) {
    let mut display = Display::<Server>::new().expect("a display");
    let mut server = Server::new(&display.handle(), globals);
    loop {
        {
            let clients = display.backend().poll_fd();
            let mut fds = [
                PollFd::from_borrowed_fd(clients, PollFlags::IN),
                PollFd::new(woken, PollFlags::IN),
                PollFd::new(listener, PollFlags::IN),
            ];
            rustix::event::poll(&mut fds, None).expect("the compositor polls");
        }
        if let Some(stream) = listener.accept().expect("the compositor accepts its client") {
            display.handle().insert_client(stream, Arc::new(TheClient)).expect("a client");
        }
        display.dispatch_clients(&mut server).expect("the client's requests");
        // A byte only ends the poll; the channel says what for.
        let _ = woken.read(&mut [0; 16]);
        loop {
            match scripts.try_recv() {
                Ok(script) => {
                    // What the client flushed before it sent the script may have come behind the
                    // dispatch above.
                    display.dispatch_clients(&mut server).expect("the client's requests");
                    let answer = script(&mut server);
                    display.flush_clients().expect("the script's events are sent");
                    answer();
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        // The client may be gone: its test is over.
        let _ = display.flush_clients();
    }
}

struct TheClient;

impl ClientData for TheClient {}

/// The compositor's state, which a script acts on.
pub struct Server {
    display: DisplayHandle,
    outputs: Vec<Output>,
    wm_base: Option<XdgWmBase>,
    toplevels: Vec<Toplevel>,
    serial: u32,
    pongs: Vec<u32>,
    /// Each subsurface's parent surface.
    parents: HashMap<ObjectId, ObjectId>,
    /// The buffer each surface has attached since its last commit.
    attached: HashMap<ObjectId, BufferInfo>,
    /// Every commit of a subsurface with a buffer, in order.
    pub commits: Vec<Commit>,
    /// The client's tablets, as it asked the seat for them.
    tablets: Option<ZwpTabletSeatV2>,
    /// The input serial of the activation token that the client is asking for.
    token_serial: Option<u32>,
    /// The input serial, if any, of every activation token that the client asked for, in order.
    pub token_serials: Vec<Option<u32>>,
}

/// A subsurface's commit of a buffer.
#[derive(Clone, Debug)]
pub struct Commit {
    /// The toplevel the subsurface belongs to, in the order the toplevels were made.
    pub toplevel: Option<usize>,
    pub width: i32,
    pub height: i32,
    /// The pixel at a quarter of the width and half the height, as `[r, g, b, a]`.
    pub pixel: [u8; 4],
    /// The pixels at half the height, as `[r, g, b, a]`.
    pub row: Vec<[u8; 4]>,
}

impl Commit {
    /// Whether this is a commit of a frame's header bar, which is as wide as the window and 35
    /// points high.
    pub fn is_header(&self) -> bool {
        self.height == 35 && self.width >= 400
    }

    /// Whether the header bar is drawn dark (its background's red channel below the middle).
    pub fn is_dark(&self) -> bool {
        self.pixel[0] < 128
    }

    /// Whether anything but the background (the pixel at a quarter of the width) is drawn at half
    /// the height between `from` and `to`, counted from the left edge: a button's icon.
    pub fn drawn_between(&self, from: i32, to: i32) -> bool {
        let [r, g, b, _] = self.pixel;
        self.row[from as usize..to as usize].iter().any(|&[pr, pg, pb, _]| {
            pr.abs_diff(r) as u32 + pg.abs_diff(g) as u32 + pb.abs_diff(b) as u32 > 60
        })
    }
}

/// A `wl_shm_pool`: its file and size.
struct Pool {
    file: File,
    size: Mutex<i32>,
}

/// A `wl_buffer` of a `wl_shm_pool`.
#[derive(Clone)]
struct BufferInfo {
    pool: Arc<Pool>,
    offset: i32,
    width: i32,
    height: i32,
    stride: i32,
}

impl BufferInfo {
    /// The pixels of row `y` of an ARGB8888 buffer, as `[r, g, b, a]`.
    fn row(&self, y: i32) -> Vec<[u8; 4]> {
        let size = *self.pool.size.lock().unwrap();
        let map = unsafe {
            memmap2::MmapOptions::new()
                .len(size as usize)
                .map(&self.pool.file)
                .expect("the pool maps")
        };
        let start = (self.offset + y * self.stride) as usize;
        map[start..start + self.width as usize * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[b, g, r, a]| [r, g, b, a])
            .collect()
    }
}

struct Output {
    spec: OutputSpec,
    global: GlobalId,
    /// The client's bindings, in the order it made them: the event loop's first.
    bound: Vec<WlOutput>,
    xdg: Vec<ZxdgOutputV1>,
}

struct Toplevel {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    xdg_toplevel: XdgToplevel,
    configured: bool,
    /// The window geometry that the client set last: x, y, width and height.
    geometry: Option<[i32; 4]>,
    /// The smallest and the largest size that the client set last. 0 is no limit.
    limits: [[i32; 2]; 2],
}

impl Server {
    fn new(display: &DisplayHandle, globals: Globals) -> Self {
        display.create_global::<Self, WlCompositor, ()>(6, ());
        display.create_global::<Self, WlShm, ()>(1, ());
        display.create_global::<Self, XdgWmBase, ()>(3, ());
        display.create_global::<Self, WlSeat, ()>(1, ());
        display.create_global::<Self, ZwpTabletManagerV2, ()>(1, ());
        display.create_global::<Self, XdgActivationV1, ()>(1, ());
        if globals.subcompositor {
            display.create_global::<Self, WlSubcompositor, ()>(1, ());
        }
        if globals.decorates {
            display.create_global::<Self, ZxdgDecorationManagerV1, ()>(1, ());
        }
        if let Some(version) = globals.xdg_output {
            display.create_global::<Self, ZxdgOutputManagerV1, ()>(version, ());
        }
        let outputs = globals
            .outputs
            .iter()
            .enumerate()
            .map(|(index, &spec)| Output {
                spec,
                global: display.create_global::<Self, WlOutput, usize>(4, index),
                bound: Vec::new(),
                xdg: Vec::new(),
            })
            .collect();
        Self {
            display: display.clone(),
            outputs,
            wm_base: None,
            toplevels: Vec::new(),
            serial: 0,
            pongs: Vec::new(),
            parents: HashMap::new(),
            attached: HashMap::new(),
            commits: Vec::new(),
            tablets: None,
            token_serial: None,
            token_serials: Vec::new(),
        }
    }

    /// A pen taps the client's first window once. Returns the serial of the touch.
    pub fn tap_with_pen(&mut self) -> u32 {
        let (near, down) = (self.next_serial(), self.next_serial());
        let tablets = self.tablets.as_ref().expect("the client asked for the seat's tablets");
        let client = tablets.client().expect("the client is connected");
        let tablet = client.create_resource::<ZwpTabletV2, (), Self>(&self.display, 1, ());
        let tablet = tablet.expect("a tablet");
        tablets.tablet_added(&tablet);
        tablet.done();
        let pen = client.create_resource::<ZwpTabletToolV2, (), Self>(&self.display, 1, ());
        let pen = pen.expect("a pen");
        tablets.tool_added(&pen);
        pen._type(zwp_tablet_tool_v2::Type::Pen);
        pen.done();
        pen.proximity_in(near, &tablet, self.surface());
        pen.motion(100.0, 100.0);
        pen.down(down);
        pen.frame(10);
        pen.up();
        pen.frame(20);
        pen.proximity_out();
        pen.frame(30);
        down
    }

    /// The header bar commits of toplevel `index`.
    pub fn header_commits(&self, index: usize) -> Vec<Commit> {
        self.commits
            .iter()
            .filter(|commit| commit.toplevel == Some(index) && commit.is_header())
            .cloned()
            .collect()
    }

    fn next_serial(&mut self) -> u32 {
        self.serial += 1;
        self.serial
    }

    fn ping(&mut self) -> u32 {
        let serial = self.next_serial();
        self.wm_base.as_ref().expect("the client bound xdg_wm_base").ping(serial);
        serial
    }

    /// The window's surface.
    fn surface(&self) -> &WlSurface {
        &self.toplevels.first().expect("the client's window").surface
    }

    /// `wl_surface.enter`, with the event loop's binding of `output`.
    pub fn enter(&self, output: usize) {
        self.enter_binding(output, 0);
    }

    /// `wl_surface.enter`, with the client's binding number `binding` of `output`.
    pub fn enter_binding(&self, output: usize, binding: usize) {
        self.surface().enter(&self.outputs[output].bound[binding]);
    }

    /// `wl_surface.leave`, with the event loop's binding of `output`.
    pub fn leave(&self, output: usize) {
        self.surface().leave(&self.outputs[output].bound[0]);
    }

    /// `xdg_toplevel.configure` with `states`, leaving the size to the client, and its
    /// `xdg_surface.configure`.
    pub fn configure(&mut self, states: &[xdg_toplevel::State]) {
        self.configure_to(0, 0, states);
    }

    /// `xdg_toplevel.configure` with a size and `states`, and its `xdg_surface.configure`.
    pub fn configure_to(&mut self, width: i32, height: i32, states: &[xdg_toplevel::State]) {
        let serial = self.next_serial();
        let toplevel = self.toplevels.first().expect("the client's window");
        let states = states.iter().flat_map(|&state| u32::from(state).to_ne_bytes()).collect();
        toplevel.xdg_toplevel.configure(width, height, states);
        toplevel.xdg_surface.configure(serial);
    }

    /// The window geometry that the client set last for its first window: x, y, width and height.
    pub fn geometry(&self) -> [i32; 4] {
        let toplevel = self.toplevels.first().expect("the client's window");
        toplevel.geometry.expect("a window geometry")
    }

    /// The smallest and the largest size that the client set last for its first window. 0 is no
    /// limit.
    pub fn limits(&self) -> [[i32; 2]; 2] {
        self.toplevels.first().expect("the client's window").limits
    }

    /// `wl_surface.preferred_buffer_scale`.
    pub fn prefer_scale(&self, scale: i32) {
        self.surface().preferred_buffer_scale(scale);
    }

    /// `wl_output`'s description of `output`, `done` aside.
    pub fn describe(&self, output: usize) {
        for bound in &self.outputs[output].bound {
            self.outputs[output].spec.describe(bound);
        }
    }

    /// `wl_output.done` for `output`.
    pub fn done(&self, output: usize) {
        for bound in &self.outputs[output].bound {
            bound.done();
        }
    }

    /// `zxdg_output_v1`'s description of `output`, `done` aside.
    pub fn describe_xdg(&self, output: usize) {
        let Output { spec, xdg, .. } = &self.outputs[output];
        for xdg in xdg {
            xdg.logical_position(spec.x, 0);
            xdg.logical_size(1920 / spec.scale, 1080 / spec.scale);
        }
    }

    /// `zxdg_output_v1.done` for `output`, which only a version below 3 sends.
    pub fn done_xdg(&self, output: usize) {
        for xdg in &self.outputs[output].xdg {
            assert!(xdg.version() < 3, "`zxdg_output_v1.done` is deprecated since version 3");
            xdg.done();
        }
    }

    /// Describe `output` again, at another scale, `done` included.
    pub fn rescale(&mut self, output: usize, scale: i32) {
        self.outputs[output].spec.scale = scale;
        for bound in &self.outputs[output].bound {
            bound.scale(scale);
        }
        self.done(output);
    }

    /// `wl_registry.global_remove` for `output`.
    pub fn remove(&self, output: usize) {
        self.display.disable_global::<Self>(self.outputs[output].global.clone());
    }
}

impl OutputSpec {
    fn describe(&self, bound: &WlOutput) {
        bound.geometry(
            self.x,
            0,
            0,
            0,
            wl_output::Subpixel::Unknown,
            "winit".into(),
            self.name.into(),
            wl_output::Transform::Normal,
        );
        bound.mode(wl_output::Mode::Current, 1920, 1080, 60_000);
        bound.scale(self.scale);
        bound.name(self.name.into());
    }
}

impl GlobalDispatch<WlOutput, usize> for Server {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlOutput>,
        &output: &usize,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let bound = data_init.init(resource, output);
        let output = &mut state.outputs[output];
        if output.spec.described {
            output.spec.describe(&bound);
            bound.done();
        }
        output.bound.push(bound);
    }
}

impl Dispatch<WlOutput, usize> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlOutput,
        _: wl_output::Request,
        _: &usize,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZxdgOutputManagerV1,
        request: zxdg_output_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_output_manager_v1::Request::GetXdgOutput { id, output } = request {
            let &output = output.data::<usize>().expect("the compositor's output");
            let xdg = data_init.init(id, ());
            state.outputs[output].xdg.push(xdg);
        }
    }
}

impl GlobalDispatch<XdgWmBase, ()> for Server {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<XdgWmBase>,
        (): &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        state.wm_base = Some(data_init.init(resource, ()));
    }
}

impl Dispatch<XdgWmBase, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &XdgWmBase,
        request: xdg_wm_base::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                data_init.init(id, surface);
            },
            xdg_wm_base::Request::Pong { serial } => state.pongs.push(serial),
            xdg_wm_base::Request::CreatePositioner { .. } => unreachable!("the test has no popup"),
            _ => {},
        }
    }
}

impl Dispatch<XdgSurface, WlSurface> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        xdg_surface: &XdgSurface,
        request: xdg_surface::Request,
        surface: &WlSurface,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_surface::Request::GetToplevel { id } => {
                let xdg_toplevel = data_init.init(id, ());
                state.toplevels.push(Toplevel {
                    surface: surface.clone(),
                    xdg_surface: xdg_surface.clone(),
                    xdg_toplevel,
                    configured: false,
                    geometry: None,
                    limits: [[0; 2]; 2],
                });
            },
            xdg_surface::Request::SetWindowGeometry { x, y, width, height } => {
                let toplevel = state.toplevels.iter_mut().find(|t| t.xdg_surface == *xdg_surface);
                if let Some(toplevel) = toplevel {
                    toplevel.geometry = Some([x, y, width, height]);
                }
            },
            xdg_surface::Request::GetPopup { .. } => unreachable!("the test has no popup"),
            _ => {},
        }
    }
}

impl Dispatch<WlSurface, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        surface: &WlSurface,
        request: wl_surface::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_surface::Request::Frame { callback } => {
                data_init.init(callback, ());
            },
            wl_surface::Request::Attach { buffer, .. } => {
                match buffer.and_then(|b| b.data::<BufferInfo>().cloned()) {
                    Some(info) => {
                        state.attached.insert(surface.id(), info);
                    },
                    None => {
                        state.attached.remove(&surface.id());
                    },
                }
            },
            // The initial commit of a toplevel is answered with its first configure, which leaves
            // the size to the client.
            wl_surface::Request::Commit => {
                if let (Some(info), Some(parent)) =
                    (state.attached.remove(&surface.id()), state.parents.get(&surface.id()))
                {
                    let toplevel = state
                        .toplevels
                        .iter()
                        .position(|toplevel| toplevel.surface.id() == *parent);
                    let row = info.row(info.height / 2);
                    state.commits.push(Commit {
                        toplevel,
                        width: info.width,
                        height: info.height,
                        pixel: row[(info.width / 4) as usize],
                        row,
                    });
                }
                let serial = state.next_serial();
                let toplevel = state
                    .toplevels
                    .iter_mut()
                    .find(|toplevel| !toplevel.configured && toplevel.surface == *surface);
                if let Some(toplevel) = toplevel {
                    toplevel.configured = true;
                    toplevel.xdg_toplevel.configure(0, 0, Vec::new());
                    toplevel.xdg_surface.configure(serial);
                }
            },
            _ => {},
        }
    }
}

impl Dispatch<WlCompositor, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlCompositor,
        request: wl_compositor::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                data_init.init(id, ());
            },
            wl_compositor::Request::CreateRegion { id } => {
                data_init.init(id, ());
            },
            _ => {},
        }
    }
}

impl GlobalDispatch<WlShm, ()> for Server {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlShm>,
        (): &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let shm = data_init.init(resource, ());
        shm.format(wl_shm::Format::Argb8888);
        shm.format(wl_shm::Format::Xrgb8888);
    }
}

impl Dispatch<WlShm, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlShm,
        request: wl_shm::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_shm::Request::CreatePool { id, fd, size } = request {
            data_init.init(id, Arc::new(Pool { file: File::from(fd), size: Mutex::new(size) }));
        }
    }
}

impl Dispatch<WlShmPool, Arc<Pool>> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlShmPool,
        request: wl_shm_pool::Request,
        pool: &Arc<Pool>,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_shm_pool::Request::CreateBuffer { id, offset, width, height, stride, .. } => {
                let pool = Arc::clone(pool);
                data_init.init(id, BufferInfo { pool, offset, width, height, stride });
            },
            wl_shm_pool::Request::Resize { size } => {
                let before = std::mem::replace(&mut *pool.size.lock().unwrap(), size);
                assert!(size >= before, "a pool only grows: {before} to {size}");
            },
            _ => {},
        }
    }
}

impl Dispatch<WlBuffer, BufferInfo> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlBuffer,
        _: wl_buffer::Request,
        _: &BufferInfo,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<WlSubcompositor, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &WlSubcompositor,
        request: wl_subcompositor::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_subcompositor::Request::GetSubsurface { id, surface, parent } = request {
            state.parents.insert(surface.id(), parent.id());
            data_init.init(id, ());
        }
    }
}

impl Dispatch<ZxdgDecorationManagerV1, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZxdgDecorationManagerV1,
        request: zxdg_decoration_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, toplevel } = request
        {
            let decoration = data_init.init(id, toplevel);
            decoration.configure(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        }
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, XdgToplevel> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        decoration: &ZxdgToplevelDecorationV1,
        request: zxdg_toplevel_decoration_v1::Request,
        xdg_toplevel: &XdgToplevel,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let mode = match request {
            zxdg_toplevel_decoration_v1::Request::SetMode { mode } => {
                mode.into_result().expect("a mode of the protocol")
            },
            zxdg_toplevel_decoration_v1::Request::UnsetMode => {
                zxdg_toplevel_decoration_v1::Mode::ServerSide
            },
            _ => return,
        };
        decoration.configure(mode);
        // It takes effect with the surface's configure: the first one, or one of its own.
        let serial = state.next_serial();
        let configured = state
            .toplevels
            .iter()
            .find(|toplevel| toplevel.configured && toplevel.xdg_toplevel == *xdg_toplevel);
        if let Some(toplevel) = configured {
            toplevel.xdg_toplevel.configure(0, 0, Vec::new());
            toplevel.xdg_surface.configure(serial);
        }
    }
}

impl Dispatch<XdgToplevel, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        xdg_toplevel: &XdgToplevel,
        request: xdg_toplevel::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let (limit, size) = match request {
            xdg_toplevel::Request::SetMinSize { width, height } => (0, [width, height]),
            xdg_toplevel::Request::SetMaxSize { width, height } => (1, [width, height]),
            _ => return,
        };
        if let Some(toplevel) = state.toplevels.iter_mut().find(|t| t.xdg_toplevel == *xdg_toplevel)
        {
            toplevel.limits[limit] = size;
        }
    }
}

impl GlobalDispatch<WlSeat, ()> for Server {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlSeat>,
        (): &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ()).capabilities(wl_seat::Capability::Touch);
    }
}

impl Dispatch<WlSeat, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlSeat,
        request: wl_seat::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_seat::Request::GetTouch { id } = request {
            data_init.init(id, ());
        }
    }
}

impl Dispatch<ZwpTabletManagerV2, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwpTabletManagerV2,
        request: zwp_tablet_manager_v2::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zwp_tablet_manager_v2::Request::GetTabletSeat { tablet_seat, .. } = request {
            state.tablets = Some(data_init.init(tablet_seat, ()));
        }
    }
}

impl Dispatch<XdgActivationV1, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &XdgActivationV1,
        request: xdg_activation_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let xdg_activation_v1::Request::GetActivationToken { id } = request {
            data_init.init(id, ());
        }
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        token: &XdgActivationTokenV1,
        request: xdg_activation_token_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_activation_token_v1::Request::SetSerial { serial, .. } => {
                state.token_serial = Some(serial);
            },
            xdg_activation_token_v1::Request::Commit => {
                let serial = state.token_serial.take();
                state.token_serials.push(serial);
                token.done("token".into());
            },
            _ => {},
        }
    }
}

/// Globals with nothing to say when bound.
macro_rules! silent_globals {
    ($($interface:ty),*) => {$(
        impl GlobalDispatch<$interface, ()> for Server {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$interface>,
                (): &(),
                data_init: &mut DataInit<'_, Self>,
            ) {
                data_init.init(resource, ());
            }
        }
    )*};
}

silent_globals!(
    WlCompositor,
    WlSubcompositor,
    XdgActivationV1,
    ZwpTabletManagerV2,
    ZxdgDecorationManagerV1,
    ZxdgOutputManagerV1
);

/// Objects whose requests change nothing a test reads.
macro_rules! ignored_requests {
    ($($interface:ty: $request:ty),*) => {$(
        impl Dispatch<$interface, ()> for Server {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &$interface,
                _: $request,
                (): &(),
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
            }
        }
    )*};
}

ignored_requests!(
    WlSubsurface: wl_subsurface::Request,
    WlCallback: wl_callback::Request,
    WlRegion: wl_region::Request,
    WlTouch: wl_touch::Request,
    ZwpTabletSeatV2: zwp_tablet_seat_v2::Request,
    ZwpTabletToolV2: zwp_tablet_tool_v2::Request,
    ZwpTabletV2: zwp_tablet_v2::Request,
    ZxdgOutputV1: zxdg_output_v1::Request
);
