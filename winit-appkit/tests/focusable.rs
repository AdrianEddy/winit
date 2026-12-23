//! A window that can't get the focus: its show, `focus_window` and being asked for the keyboard
//! leave the key window what it is.
//!
//! This has to run on the main thread, hence `harness = false`.

#[cfg(target_os = "macos")]
#[allow(
    clippy::disallowed_macros,
    reason = "a test binary without the test harness reports why it failed on stderr"
)]
fn main() {
    use std::time::{Duration, Instant};

    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSApplication, NSView, NSWindow};
    use winit::application::ApplicationHandler;
    use winit::event::{StartCause, WindowEvent};
    use winit::event_loop::run_on_demand::EventLoopExtRunOnDemand;
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::{Window, WindowAttributes, WindowId};

    /// How often the first window is looked at, until the application is active.
    const STEP: Duration = Duration::from_millis(100);

    fn native(window: &dyn Window) -> Retained<NSWindow> {
        let handle = window.window_handle().unwrap();
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else { unreachable!() };
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        view.window().unwrap()
    }

    /// Whether `window` is the key window now.
    fn is_key(window: &dyn Window) -> bool {
        let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
        app.keyWindow().is_some_and(|key| key == native(window))
    }

    #[derive(Default)]
    struct App {
        first: Option<Box<dyn Window>>,
        step: usize,
    }

    impl ApplicationHandler for App {
        fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
            let first = event_loop.create_window(WindowAttributes::default()).unwrap();
            first.focus_window();
            self.first = Some(first);
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + STEP));
        }

        fn new_events(&mut self, event_loop: &dyn ActiveEventLoop, cause: StartCause) {
            if !matches!(cause, StartCause::ResumeTimeReached { .. }) {
                return;
            }
            self.step += 1;
            let first = self.first.as_deref().unwrap();
            if !is_key(first) {
                assert!(self.step < 50, "the first window never got the keyboard");
                event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + STEP));
                return;
            }

            let palette = WindowAttributes::default().with_focusable(false);
            let palette = event_loop.create_window(palette).unwrap();
            let hidden = WindowAttributes::default().with_visible(false);
            let told = event_loop.create_window(hidden).unwrap();
            told.set_focusable(false).unwrap();
            told.set_visible(true);
            for window in [&palette, &told] {
                assert!(native(&**window).isVisible());
                window.focus_window();
                native(&**window).makeKeyWindow();
                window.set_visible(false);
                window.set_visible(true);
                assert!(!is_key(&**window) && is_key(first), "the first window keeps the keyboard");
            }
            assert!(!native(&*palette).hidesOnDeactivate());

            told.set_focusable(true).unwrap();
            assert!(is_key(first));
            told.focus_window();
            assert!(is_key(&*told), "it can get the keyboard now");
            event_loop.exit();
        }

        fn window_event(&mut self, _: &dyn ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    let mut app = App::default();
    EventLoop::new().unwrap().run_app_on_demand(&mut app).unwrap();
    assert_ne!(app.step, 0);
}

#[cfg(not(target_os = "macos"))]
fn main() {}
