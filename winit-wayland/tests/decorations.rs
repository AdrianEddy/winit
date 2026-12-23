//! Client-side decorations drawn from the desktop settings read away from the event loop's
//! thread: the frames' header bars as the compositor receives them, with stand-in helper programs
//! (`dbus-send`, `gsettings`, `fc-match`) first on the client's `PATH`, whose answers and delays
//! each test chooses through files.
#![cfg(all(feature = "sctk-adwaita", not(feature = "csd-adwaita-notitlebar")))]

mod compositor;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use dpi::PhysicalSize;
use wayland_protocols::xdg::shell::server::xdg_toplevel::State;
use winit_core::window::Theme;
use winit_wayland::DecorationSettingsRefresh;

use crate::compositor::{AppConfig, Globals, OutputSpec, Session, Setup, scripted_with};

const ONE: OutputSpec = OutputSpec { name: "one", x: 0, scale: 1, described: true };
const GLOBALS: Globals =
    Globals { outputs: &[ONE], xdg_output: None, subcompositor: true, decorates: false };

/// The variable that names the stand-in desktop's directory, for its helpers and the test's body.
const DESKTOP: &str = "WINIT_TEST_DESKTOP";

/// A stand-in desktop: a directory with the helpers and the files that steer them.
struct Desktop {
    dir: PathBuf,
}

impl Desktop {
    /// The desktop of the test: made with the scheme `dark` by the parent process, found through
    /// the environment by the process that runs the test's body.
    fn new(dark: bool) -> (Self, Setup) {
        if let Some(dir) = env::var_os(DESKTOP) {
            return (Self { dir: dir.into() }, Setup::default());
        }
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = env::temp_dir().join(format!(
            "winit-decorations-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let desktop = Self { dir };
        desktop.helper(
            "dbus-send",
            r#"echo "dbus-send $*" >> "$D/runs.log"
case "$*" in
  *color-scheme*)
    if [ -e "$D/fail-scheme" ]; then
      rm -f "$D/fail-scheme"
      echo "Error org.freedesktop.DBus.Error.NoReply: Did not receive a reply" >&2
      exit 1
    fi
    echo "   variant       variant          uint32 $(cat "$D/scheme")" ;;
  *button-layout*) echo "   variant       variant          $(cat "$D/layout")" ;;
esac"#,
        );
        desktop.helper(
            "gsettings",
            r#"echo "gsettings $*" >> "$D/runs.log"
if [ -e "$D/stall" ]; then sleep "$(cat "$D/stall")"; fi
echo "'Cantarell 10'""#,
        );
        desktop
            .helper("fc-match", r#"echo "fc-match $*" >> "$D/runs.log"; printf /nonexistent.ttf"#);
        desktop.set_dark(dark);
        desktop.set_layout("appmenu:minimize,maximize,close");
        let path = format!("{}:{}", desktop.dir.display(), env::var("PATH").unwrap_or_default());
        let env = vec![(DESKTOP.into(), desktop.dir.display().to_string()), ("PATH".into(), path)];
        (desktop, Setup { env, app: AppConfig::default() })
    }

    fn helper(&self, name: &str, body: &str) {
        let path = self.dir.join(name);
        fs::write(&path, format!("#!/bin/sh\nD=\"${DESKTOP}\"\n{body}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn set_dark(&self, dark: bool) {
        fs::write(self.file("scheme"), if dark { "1" } else { "0" }).unwrap();
    }

    fn set_layout(&self, layout: &str) {
        fs::write(self.file("layout"), layout).unwrap();
    }

    /// The helper runs so far whose line contains `what`.
    fn runs(&self, what: &str) -> usize {
        fs::read_to_string(self.file("runs.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(what))
            .count()
    }

    /// Run the session's turns, each waiting for something to happen, until `count` helper runs
    /// contain `what`.
    fn wait_for_runs(&self, session: &mut Session, what: &str, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.runs(what) < count {
            assert!(Instant::now() < deadline, "waited for {count} runs of {what}");
            session.query(|_| ());
            thread::sleep(Duration::from_millis(5));
        }
        // The read ends after its helpers: let the event loop take its result.
        session.settle();
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if env::var_os(DESKTOP).is_none() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn on_request(setup: Setup) -> Setup {
    Setup {
        app: AppConfig { refresh: Some(DecorationSettingsRefresh::OnRequest), ..setup.app },
        ..setup
    }
}

/// Whether the last header bar toplevel `index` committed is dark.
fn last_header_dark(
    index: usize,
) -> impl Fn(&mut compositor::Server) -> Option<bool> + Clone + Send {
    move |server| server.header_commits(index).last().map(|commit| commit.is_dark())
}

fn header_is(session: &mut Session, index: usize, dark: bool, what: &str) {
    let last = last_header_dark(index);
    session.wait_for(what, move |server| last(server) == Some(dark));
}

/// The first read runs once, when the event loop is made, and a frame is drawn from it without a
/// helper of its own.
#[test]
fn a_frame_is_drawn_from_the_settings_read_at_the_start() {
    let (desktop, setup) = Desktop::new(true);
    scripted_with(
        "a_frame_is_drawn_from_the_settings_read_at_the_start",
        GLOBALS,
        on_request(setup),
        |mut session| {
            header_is(&mut session, 0, true, "a dark header bar");
            assert_eq!(desktop.runs("color-scheme"), 1);
            assert_eq!(desktop.runs("button-layout"), 1);
            assert_eq!(desktop.runs("gsettings"), 1);
            assert_eq!(desktop.runs("fc-match"), 1);
        },
    );
}

/// A reload repaints an existing window's decorations while its event loop waits with nothing
/// else to do.
#[test]
fn a_reload_repaints_an_idle_window() {
    let (desktop, setup) = Desktop::new(false);
    scripted_with("a_reload_repaints_an_idle_window", GLOBALS, on_request(setup), |mut session| {
        header_is(&mut session, 0, false, "a light header bar");
        desktop.set_dark(true);
        session.reload_decoration_settings();
        header_is(&mut session, 0, true, "the header bar redrawn dark");
        assert_eq!(desktop.runs("color-scheme"), 2);
    });
}

/// An explicit theme stays as it is when the desktop's scheme changes.
#[test]
fn an_explicit_theme_is_kept() {
    let (desktop, setup) = Desktop::new(true);
    let setup = on_request(setup);
    let setup = Setup { app: AppConfig { theme: Some(Theme::Light), ..setup.app }, ..setup };
    scripted_with("an_explicit_theme_is_kept", GLOBALS, setup, |mut session| {
        header_is(&mut session, 0, false, "a light header bar");
        session.reload_decoration_settings();
        desktop.wait_for_runs(&mut session, "color-scheme", 2);
        let headers = session.query(|server| server.header_commits(0));
        assert!(headers.iter().all(|commit| !commit.is_dark()), "{headers:?}");
    });
}

/// A window made after a change is drawn with it.
#[test]
fn a_window_made_after_a_change_is_drawn_with_it() {
    let (desktop, setup) = Desktop::new(false);
    scripted_with(
        "a_window_made_after_a_change_is_drawn_with_it",
        GLOBALS,
        on_request(setup),
        |mut session| {
            header_is(&mut session, 0, false, "a light header bar");
            desktop.set_dark(true);
            session.reload_decoration_settings();
            header_is(&mut session, 0, true, "the first window redrawn dark");
            session.create_window();
            header_is(&mut session, 1, true, "the second window drawn dark");
            let first =
                session.query(|server| server.header_commits(1).first().map(|c| c.is_dark()));
            assert_eq!(first, Some(true), "the new window's first header bar is dark");
        },
    );
}

/// A stalled helper holds the first window's frame for the first-frame wait at most, and no later
/// window's; the settings reach both once it answers.
#[test]
fn a_stalled_helper_holds_only_the_first_frame_and_briefly() {
    let (desktop, setup) = Desktop::new(true);
    if env::var_os(DESKTOP).is_none() {
        fs::write(desktop.file("stall"), "1").unwrap();
    }
    scripted_with(
        "a_stalled_helper_holds_only_the_first_frame_and_briefly",
        GLOBALS,
        on_request(setup),
        |mut session| {
            let first = session.creation_times()[0];
            assert!(first >= Duration::from_millis(80), "the first window waited {first:?}");
            assert!(first < Duration::from_millis(600), "the first window waited {first:?}");
            let second = session.create_window();
            assert!(second < Duration::from_millis(80), "the second window waited {second:?}");
            header_is(&mut session, 0, true, "the first window dark once the helper answered");
            header_is(&mut session, 1, true, "the second window dark once the helper answered");
        },
    );
}

/// A color scheme that could not be read keeps its last value and is read again after a pause,
/// without a new window or a reload.
#[test]
fn a_failed_read_is_retried_without_a_trigger() {
    let (desktop, setup) = Desktop::new(false);
    scripted_with(
        "a_failed_read_is_retried_without_a_trigger",
        GLOBALS,
        on_request(setup),
        |mut session| {
            header_is(&mut session, 0, false, "a light header bar");
            // The window is made: only the event loop's timer can ask again from here on.
            desktop.set_dark(true);
            fs::write(desktop.file("fail-scheme"), "").unwrap();
            session.reload_decoration_settings();
            header_is(&mut session, 0, true, "the header bar dark after the retry");
            assert_eq!(desktop.runs("color-scheme"), 3, "the first, the failed one, its retry");
            assert_eq!(desktop.runs("gsettings"), 2, "the retry reads only what was owed");
            assert!(desktop.runs("--reply-timeout=1000") >= 1, "the retry waits longer");
        },
    );
}

/// By default each new window reads the settings again.
#[test]
fn by_default_each_window_reads_again() {
    let (desktop, setup) = Desktop::new(false);
    scripted_with("by_default_each_window_reads_again", GLOBALS, setup, |mut session| {
        header_is(&mut session, 0, false, "a light header bar");
        // The first window's own read, if the one at the start was over when it came.
        thread::sleep(Duration::from_millis(500));
        let before = desktop.runs("color-scheme");
        session.create_window();
        desktop.wait_for_runs(&mut session, "color-scheme", before + 1);
    });
}

/// Where the compositor decorates every window, no helper is started for decorations that nobody
/// draws.
#[test]
fn a_compositor_that_decorates_has_nothing_read() {
    let (desktop, setup) = Desktop::new(false);
    let globals = Globals { decorates: true, ..GLOBALS };
    scripted_with("a_compositor_that_decorates_has_nothing_read", globals, setup, |mut session| {
        session.create_window();
        session.settle();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(desktop.runs(""), 0);
        assert!(session.query(|server| server.header_commits(0)).is_empty());
    });
}

/// Nor for a window without any, whose frame is hidden. It isn't drawn, so its changes wake nobody.
#[test]
fn a_window_without_decorations_has_nothing_read() {
    let (desktop, setup) = Desktop::new(false);
    let setup = Setup { app: AppConfig { undecorated: true, ..setup.app }, ..setup };
    let globals = Globals { decorates: true, ..GLOBALS };
    scripted_with(
        "a_window_without_decorations_has_nothing_read",
        globals,
        setup,
        |mut session| {
            session.settle();
            thread::sleep(Duration::from_millis(300));
            let window = session.shared_window();
            assert!(!window.is_decorated(), "premise: the window has a frame, and it is hidden");
            assert_eq!(desktop.runs(""), 0);
            // Its theme is the system's already: saying so again and again asks for nothing.
            window.set_title("a change that the frame would show");
            session.settle();
            for _ in 0..3 {
                window.set_theme(None);
                assert!(session.idles(Duration::from_millis(50)), "the event loop was woken");
            }
            assert_eq!(desktop.runs(""), 0);
        },
    );
}

/// A window that is given decorations reads as a new one does, and draws them.
#[test]
fn a_window_that_is_given_decorations_reads_again() {
    let (desktop, setup) = Desktop::new(false);
    let setup = Setup { app: AppConfig { undecorated: true, ..setup.app }, ..setup };
    scripted_with(
        "a_window_that_is_given_decorations_reads_again",
        GLOBALS,
        setup,
        |mut session| {
            // The read at the event loop's start, to its last helper.
            desktop.wait_for_runs(&mut session, "fc-match", 1);
            thread::sleep(Duration::from_millis(300));
            assert_eq!(desktop.runs("color-scheme"), 1);
            desktop.set_dark(true);
            session.window().set_decorations(true);
            header_is(&mut session, 0, true, "a dark header bar");
            assert_eq!(desktop.runs("color-scheme"), 2);
        },
    );
}

/// On request, a new window reads nothing.
#[test]
fn on_request_a_window_reads_nothing() {
    let (desktop, setup) = Desktop::new(false);
    scripted_with(
        "on_request_a_window_reads_nothing",
        GLOBALS,
        on_request(setup),
        |mut session| {
            header_is(&mut session, 0, false, "a light header bar");
            session.create_window();
            header_is(&mut session, 1, false, "a light second header bar");
            thread::sleep(Duration::from_millis(100));
            assert_eq!(desktop.runs("color-scheme"), 1);
        },
    );
}

/// A reading that changes nothing draws nothing new.
#[test]
fn an_unchanged_reading_draws_nothing() {
    let (desktop, setup) = Desktop::new(true);
    scripted_with(
        "an_unchanged_reading_draws_nothing",
        GLOBALS,
        on_request(setup),
        |mut session| {
            header_is(&mut session, 0, true, "a dark header bar");
            let before = session.query(|server| server.header_commits(0).len());
            session.reload_decoration_settings();
            desktop.wait_for_runs(&mut session, "color-scheme", 2);
            let after = session.query(|server| server.header_commits(0).len());
            assert_eq!(before, after);
        },
    );
}

/// A theme set from another thread redraws a window whose event loop waits with nothing else to
/// do.
#[test]
fn a_theme_set_from_another_thread_redraws_an_idle_window() {
    let (_desktop, setup) = Desktop::new(false);
    scripted_with(
        "a_theme_set_from_another_thread_redraws_an_idle_window",
        GLOBALS,
        on_request(setup),
        |mut session| {
            header_is(&mut session, 0, false, "a light header bar");
            let window = session.shared_window();
            thread::spawn(move || window.set_theme(Some(Theme::Dark))).join().unwrap();
            header_is(&mut session, 0, true, "the header bar redrawn dark");
        },
    );
}

/// So do decorations given from another thread, with no reading that would wake the event loop.
#[test]
fn decorations_given_from_another_thread_are_drawn_on_an_idle_window() {
    let (desktop, setup) = Desktop::new(false);
    let setup = on_request(setup);
    let setup = Setup { app: AppConfig { undecorated: true, ..setup.app }, ..setup };
    scripted_with(
        "decorations_given_from_another_thread_are_drawn_on_an_idle_window",
        GLOBALS,
        setup,
        |mut session| {
            desktop.wait_for_runs(&mut session, "color-scheme", 1);
            let window = session.shared_window();
            let drawn = session.redraws();
            thread::spawn(move || window.set_decorations(true)).join().unwrap();
            header_is(&mut session, 0, false, "a light header bar");
            assert_eq!(desktop.runs("color-scheme"), 1);
            // The frame's surfaces are shown with the window's next commit.
            session.settle();
            assert!(session.redraws() > drawn);
        },
    );
}

/// The theme that a window has already changes nothing, also where its frame is to be drawn anew
/// for something else: an application that says it on every turn doesn't keep its loop awake.
#[test]
fn the_same_theme_again_wakes_nobody() {
    let (_desktop, setup) = Desktop::new(false);
    scripted_with("the_same_theme_again_wakes_nobody", GLOBALS, setup, |mut session| {
        header_is(&mut session, 0, false, "a light header bar");
        thread::sleep(Duration::from_millis(300));
        let window = session.shared_window();
        for _ in 0..3 {
            // The title of the round before is drawn, and the compositor has answered that.
            session.settle();
            window.set_title("a title that is drawn");
            window.set_theme(None);
            assert!(session.idles(Duration::from_millis(50)), "the event loop was woken");
        }
    });
}

/// A layout change on a window with an explicit theme moves its buttons and keeps its colours.
#[test]
fn a_layout_change_moves_the_buttons_and_keeps_an_explicit_theme() {
    let (desktop, setup) = Desktop::new(true);
    let setup = on_request(setup);
    let setup = Setup { app: AppConfig { theme: Some(Theme::Light), ..setup.app }, ..setup };
    scripted_with(
        "a_layout_change_moves_the_buttons_and_keeps_an_explicit_theme",
        GLOBALS,
        setup,
        |mut session| {
            header_is(&mut session, 0, false, "a light header bar");
            let header = session.query(|server| server.header_commits(0).pop().expect("a header"));
            let right = header.width - 80..header.width - 4;
            assert!(header.drawn_between(right.start, right.end), "the buttons on the right");
            assert!(!header.drawn_between(4, 80), "nothing on the left");

            desktop.set_layout("close:");
            session.reload_decoration_settings();
            session.wait_for("the close button on the left", move |server| {
                server.header_commits(0).last().is_some_and(|header| header.drawn_between(4, 80))
            });
            let header = session.query(|server| server.header_commits(0).pop().expect("a header"));
            assert!(!header.drawn_between(right.start, right.end), "nothing left on the right");
            assert!(!header.is_dark(), "the explicit light theme is kept");
        },
    );
}

/// A maximized or tiled window has the size that the compositor gave it. The surface makes room for
/// the decorations and takes theirs, the application is told of its new size, and the window's
/// geometry stays, whichever thread asks.
#[test]
fn a_configured_window_keeps_its_size_as_its_decorations_go_and_come() {
    let (_desktop, setup) = Desktop::new(false);
    scripted_with(
        "a_configured_window_keeps_its_size_as_its_decorations_go_and_come",
        GLOBALS,
        on_request(setup),
        |mut session| {
            let window = session.shared_window();
            let floating = window.surface_size();
            for states in [&[State::Maximized][..], &[State::TiledLeft, State::TiledTop]] {
                session.script(move |server| server.configure_to(1920, 1080, states));
                let decorated = window.surface_size();
                let header = 1080 - decorated.height;
                assert!(decorated.width == 1920 && header > 0, "{decorated:?}");

                for on_another_thread in [false, true] {
                    for shown in [false, true] {
                        let told = session.sizes().len();
                        let asked = window.clone();
                        if on_another_thread {
                            thread::spawn(move || asked.set_decorations(shown)).join().unwrap();
                        } else {
                            asked.set_decorations(shown);
                        }
                        let top = if shown { header } else { 0 };
                        let whole = [0, -(top as i32), 1920, 1080];
                        session.wait_for("the geometry", move |server| server.geometry() == whole);
                        // It can be there before a turn of the client has told the size.
                        session.script(|_| {});
                        let size = PhysicalSize::new(1920, 1080 - top);
                        assert_eq!(window.surface_size(), size, "{states:?}, shown: {shown}");
                        assert_eq!(session.sizes()[told..], [size], "{states:?}, shown: {shown}");
                    }
                }

                session.script(|server| server.configure(&[]));
                assert_eq!(window.surface_size(), floating, "the size before {states:?}");
            }
        },
    );
}

/// The application hides the decorations as it is told that it is maximized. It is told of the
/// surface's new size in the same turn, before the frame, which goes to the compositor with the
/// window's geometry and has to fill it. RED with the size told a turn later.
#[test]
fn a_size_that_a_handler_changed_is_told_before_the_frame() {
    let (_desktop, setup) = Desktop::new(false);
    scripted_with(
        "a_size_that_a_handler_changed_is_told_before_the_frame",
        GLOBALS,
        on_request(setup),
        |mut session| {
            session.settle();
            let (told, stale) = (session.sizes().len(), session.redraws_at_another_size());
            session.set_decorations_at_next_state(false);
            session.script(|server| server.configure_to(1920, 1080, &[State::Maximized]));
            let sizes = &session.sizes()[told..];
            assert!(sizes.len() == 2 && sizes[0].height < 1080, "with the decorations: {sizes:?}");
            assert_eq!(sizes[1], PhysicalSize::new(1920, 1080), "and without them");
            assert_eq!(session.redraws_at_another_size(), stale);
            assert_eq!(session.query(|server| server.geometry()), [0, 0, 1920, 1080]);

            // They come back as it is told that they are gone: no frame of either size between.
            session.window().set_decorations(true);
            session.settle();
            let (told, stale) = (session.sizes().len(), session.redraws_at_another_size());
            let drawn = session.redraws();
            session.set_decorations_at_height(1080, true);
            session.window().set_decorations(false);
            session.settle();
            let heights: Vec<_> = session.sizes()[told..].iter().map(|size| size.height).collect();
            assert!(matches!(heights[..], [1080, decorated] if decorated < 1080), "{heights:?}");
            assert_eq!(session.redraws_at_another_size(), stale);
            assert!(session.redraws() > drawn, "it draws once it has heard of the last size");
        },
    );
}

/// A configure can give one dimension and leave the other to the client. The given one is that of
/// the window with its decorations, and stays as they go. RED with such a configure taken as one
/// without a size.
#[test]
fn a_single_dimension_of_a_configure_is_obeyed() {
    let (_desktop, setup) = Desktop::new(false);
    scripted_with(
        "a_single_dimension_of_a_configure_is_obeyed",
        GLOBALS,
        on_request(setup),
        |mut session| {
            let window = session.shared_window();
            let own = window.surface_size();
            session.script(|server| {
                server.configure_to(0, 1080, &[State::TiledTop, State::TiledBottom])
            });
            let [_, top, width, height] = session.query(|server| server.geometry());
            assert_eq!([width, height], [own.width as i32, 1080]);
            assert_eq!(window.surface_size().height as i32, 1080 + top);
            window.set_decorations(false);
            session.settle();
            assert_eq!(window.surface_size(), PhysicalSize::new(own.width, 1080));
        },
    );
}

/// A window that picks its size keeps the surface's, and grows or shrinks by the decorations. A
/// fullscreen one has none to show.
#[test]
fn another_windows_surface_keeps_its_size_as_its_decorations_go_and_come() {
    let (_desktop, setup) = Desktop::new(false);
    scripted_with(
        "another_windows_surface_keeps_its_size_as_its_decorations_go_and_come",
        GLOBALS,
        on_request(setup),
        |mut session| {
            let window = session.shared_window();
            for (size, states) in [((0, 0), &[][..]), ((1920, 1080), &[State::Fullscreen][..])] {
                session.script(move |server| server.configure_to(size.0, size.1, states));
                let surface = window.surface_size();
                for shown in [false, true] {
                    let told = session.sizes().len();
                    window.set_decorations(shown);
                    session.settle();
                    assert_eq!(window.surface_size(), surface, "{states:?}, shown: {shown}");
                    assert_eq!(session.sizes().len(), told, "{states:?}, shown: {shown}");
                    let [.., height] = session.query(|server| server.geometry());
                    let bare = height == surface.height as i32;
                    assert_eq!(bare, !shown || !states.is_empty(), "{states:?}, shown: {shown}");
                }
            }
        },
    );
}
