//! The size limits and the resize increments that a window is made with, given in pixels on an
//! output whose scale isn't 1.

mod compositor;

use dpi::{LogicalSize, PhysicalSize};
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

/// A maximum below the minimum would end the connection: the maximum gives way. The narrowest
/// window that winit allows is 2 wide, also where the window is fixed at less.
#[test]
fn a_maximum_is_never_below_the_minimum() {
    let attributes = |attributes: WindowAttributes| {
        attributes.with_resizable(false).with_surface_size(PhysicalSize::new(3, 300))
    };
    with("a_maximum_is_never_below_the_minimum", attributes, |mut session| {
        let window = session.shared_window();
        assert_eq!(session.query(|server| server.limits()), [[2, 100]; 2]);
        window.set_min_surface_size(Some(PhysicalSize::new(600, 300).into()));
        window.set_max_surface_size(Some(PhysicalSize::new(300, 900).into()));
        window.set_resizable(true);
        session.script(|_| {});
        assert_eq!(session.query(|server| server.limits()), [[200, 100], [200, 300]]);
        // 0 is no maximum. One pixel of this output is one, though it converts to 0.
        window.set_min_surface_size(None);
        window.set_max_surface_size(Some(PhysicalSize::new(0, 900).into()));
        session.script(|_| {});
        assert_eq!(session.query(|server| server.limits()), [[2, 1], [0, 300]]);
        window.set_max_surface_size(Some(PhysicalSize::new(900, 1).into()));
        session.script(|_| {});
        assert_eq!(session.query(|server| server.limits()), [[2, 1], [300, 1]]);
    });
}

/// A limit on one axis alone comes with a huge number for the other, which is no limit. Huge sizes
/// and increments go out as ones that the protocol takes. RED without the bound: -1, a protocol
/// error.
#[test]
fn huge_sizes_fit_the_protocol() {
    let attributes = |attributes: WindowAttributes| {
        attributes
            .with_max_surface_size(LogicalSize::new(f64::INFINITY, 600.))
            .with_surface_resize_increments(LogicalSize::new(f64::INFINITY, 1.))
    };
    with("huge_sizes_fit_the_protocol", attributes, |mut session| {
        let window = session.shared_window();
        assert_eq!(session.query(|server| server.limits())[1], [0, 600]);
        let [_, _, width, _] = session.query(|server| server.geometry());
        assert_eq!(width, 16383, "one increment wide");
        let _ = window.request_surface_size(LogicalSize::new(f64::INFINITY, 1.).into());
        session.script(|_| {});
        let [_, _, width, height] = session.query(|server| server.geometry());
        assert_eq!([width, height], [16383, 1]);
    });
}

/// The title bar and the borders of a window of a huge size are drawn, into buffers that the
/// protocol takes, and a size that the compositor gives is taken as it is. RED with a bound of
/// 2^19 - 1: the size of the buffers' pool goes out as a negative number. With 2^24 - 1 they don't
/// fit into 24 GiB of memory.
#[cfg(all(feature = "sctk-adwaita", not(feature = "csd-adwaita-notitlebar")))]
#[test]
fn the_frame_of_a_huge_window_is_drawn() {
    let huge = |attributes: WindowAttributes| {
        attributes.with_surface_size(LogicalSize::new(f64::INFINITY, f64::INFINITY))
    };
    let app = AppConfig { attributes: Some(huge), ..Default::default() };
    // Without the desktop's settings, which programs on the `PATH` are asked for.
    let setup = Setup { env: vec![("PATH".into(), String::new())], app };
    let globals = Globals { subcompositor: true, ..GLOBALS };
    scripted_with("the_frame_of_a_huge_window_is_drawn", globals, setup, |mut session| {
        session.settle();
        let drawn = session.query(|server| {
            let sizes = server.commits.iter().map(|commit| [commit.width, commit.height]);
            sizes.collect::<Vec<_>>()
        });
        // The title bar has a line of its own at each side.
        assert!(drawn.contains(&[3 * (1 + 16383 + 1), 3 * 35]), "the title bar: {drawn:?}");
        assert!(drawn.iter().any(|[_, height]| *height > 3 * 16383), "a border: {drawn:?}");
        session.script(|server| server.configure_to(20_000, 300, &[State::Maximized]));
        assert_eq!(session.query(|server| server.geometry())[2..], [20_000, 300]);
    });
}

/// A window smaller than a logical pixel is one wide and one high. RED without the floor: the
/// geometry the client sends is 0, a protocol error.
#[test]
fn a_size_below_a_logical_pixel_is_one() {
    let attributes =
        |attributes: WindowAttributes| attributes.with_surface_size(PhysicalSize::new(1, 300));
    with("a_size_below_a_logical_pixel_is_one", attributes, |mut session| {
        let window = session.shared_window();
        assert_eq!(window.surface_size(), PhysicalSize::new(3, 300));
        assert_eq!(session.query(|server| server.geometry()), [0, 0, 1, 100]);
        let asked = window.request_surface_size(PhysicalSize::new(300, 1).into());
        assert_eq!(asked, Some(PhysicalSize::new(300, 3)));
        session.script(|_| {});
        assert_eq!(window.surface_size(), PhysicalSize::new(300, 3));
        assert_eq!(session.query(|server| server.geometry()), [0, 0, 100, 1]);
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
    with("increments_leave_a_fixed_window_its_size", attributes, |session| {
        assert_eq!(session.shared_window().surface_size(), PhysicalSize::new(600, 450));
        assert_eq!(session.query(|server| server.limits()), [[200, 150]; 2]);
    });
}
