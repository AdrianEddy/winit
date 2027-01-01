//! The size limits and the resize increments that a window is made with, given in pixels on an
//! output whose scale isn't 1.

mod compositor;

use dpi::PhysicalSize;
use wayland_protocols::xdg::shell::server::xdg_toplevel::State;
use winit_core::window::WindowAttributes;

use crate::compositor::{AppConfig, Globals, OutputSpec, Session, Setup, scripted_with};

const THRICE: OutputSpec = OutputSpec { name: "thrice", x: 0, scale: 3, described: true };
const GLOBALS: Globals =
    Globals { outputs: &[THRICE], xdg_output: None, subcompositor: false, decorates: false };

fn with(
    test: &str,
    attributes: fn(WindowAttributes) -> WindowAttributes,
    body: impl FnOnce(Session),
) {
    let app = AppConfig { attributes: Some(attributes), ..Default::default() };
    scripted_with(test, GLOBALS, Setup { app, ..Default::default() }, body);
}

/// A fixed window's limits are its size, and the ones it was made with as it becomes resizable.
/// RED with the fixed size stored over them at the first configure.
#[test]
fn a_fixed_window_keeps_the_limits_it_was_made_with() {
    let attributes = |attributes: WindowAttributes| {
        attributes
            .with_resizable(false)
            .with_surface_size(PhysicalSize::new(600, 450))
            .with_min_surface_size(PhysicalSize::new(300, 150))
            .with_max_surface_size(PhysicalSize::new(2400, 1800))
    };
    with("a_fixed_window_keeps_the_limits_it_was_made_with", attributes, |mut session| {
        let window = session.shared_window();
        for (resizable, limits) in [
            (false, [[200, 150]; 2]),
            (true, [[100, 50], [800, 600]]),
            (false, [[200, 150]; 2]),
            (true, [[100, 50], [800, 600]]),
        ] {
            window.set_resizable(resizable);
            session.script(|_| {});
            assert_eq!(session.query(|server| server.limits()), limits, "resizable: {resizable}");
        }
    });
}

/// An increment smaller than a logical pixel is a step of one: it snaps nothing and divides
/// nothing, while the other axis snaps.
#[test]
fn increments_below_a_logical_pixel_snap_nothing() {
    let attributes = |attributes: WindowAttributes| {
        attributes.with_surface_resize_increments(PhysicalSize::new(1, 12))
    };
    with("increments_below_a_logical_pixel_snap_nothing", attributes, |mut session| {
        let window = session.shared_window();
        assert_eq!(window.surface_resize_increments(), Some(PhysicalSize::new(3, 12)));
        session.script(|server| server.configure_to(501, 303, &[State::Resizing]));
        assert_eq!(window.surface_size(), PhysicalSize::new(1503, 900));
    });
}

/// A window of a fixed size has that size, whatever its increments and limits. RED with a fixed
/// window snapped: 588 by 438.
#[test]
fn increments_leave_a_fixed_window_its_size() {
    let attributes = |attributes: WindowAttributes| {
        attributes
            .with_resizable(false)
            .with_surface_size(PhysicalSize::new(600, 450))
            .with_min_surface_size(PhysicalSize::new(300, 150))
            .with_surface_resize_increments(PhysicalSize::new(36, 36))
    };
    with("increments_leave_a_fixed_window_its_size", attributes, |mut session| {
        assert_eq!(session.shared_window().surface_size(), PhysicalSize::new(600, 450));
        assert_eq!(session.query(|server| server.limits()), [[200, 150]; 2]);
    });
}
