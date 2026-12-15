//! In a program of its own: a process makes one event loop.

use std::time::{Duration, Instant};

use winit_core::application::ApplicationHandler;
use winit_core::event::WindowEvent;
use winit_core::event_loop::ActiveEventLoop;
use winit_core::event_loop::pump_events::EventLoopExtPumpEvents;
use winit_core::monitor::Fullscreen;
use winit_core::window::{Window, WindowAttributes, WindowId};
use winit_x11::EventLoop;
use x11rb::protocol::xproto::ConnectionExt;

/// The window, and the events that came for it.
#[derive(Default)]
struct App(Option<Box<dyn Window>>, Vec<WindowEvent>);

impl ApplicationHandler for App {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.0 = Some(event_loop.create_window(WindowAttributes::default()).unwrap());
    }

    fn window_event(&mut self, _: &dyn ActiveEventLoop, _: WindowId, event: WindowEvent) {
        self.1.push(event);
    }
}

/// Only a window whose `VisibilityNotify` was handled reads its state to enter a fullscreen.
#[test]
#[ignore = "requires an isolated X server without a window manager"]
fn requests_after_destroy_of_a_visible_window() {
    let mut event_loop = EventLoop::new().unwrap();
    let (conn, _) = x11rb::connect(None).unwrap();
    let mut app = App::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    let window = loop {
        event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut app);
        if app.0.as_ref().is_some_and(|window| window.is_visible() == Some(true)) {
            break app.0.take().unwrap();
        }
        assert!(Instant::now() < deadline, "the window didn't become visible: {:?}", app.1);
    };

    conn.destroy_window(window.id().into_raw() as u32).unwrap().check().unwrap();
    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
    window.set_fullscreen(None);
    // The events from before the destruction are handled, and then the destruction.
    while !app.1.contains(&WindowEvent::Destroyed) {
        event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut app);
        assert!(Instant::now() < deadline, "the window wasn't reported destroyed: {:?}", app.1);
    }
}
