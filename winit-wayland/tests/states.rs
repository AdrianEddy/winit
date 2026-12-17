//! The window's state as a compositor's configures set it, in the orders a compositor may send
//! them in.

mod compositor;

use wayland_protocols::xdg::shell::server::xdg_toplevel::State;
use winit_core::window::WindowState;

use crate::compositor::{Globals, OutputSpec, scripted, states};

const ONE: OutputSpec = OutputSpec { name: "one", x: 0, scale: 1, described: true };
const GLOBALS: Globals =
    Globals { outputs: &[ONE], xdg_output: None, subcompositor: false, decorates: false };

/// A configure that changes the window's state reports the new state, once, and a configure that
/// changes only what is not the window's state (its activation) reports nothing.
#[test]
fn a_configure_reports_a_changed_state_once() {
    scripted("a_configure_reports_a_changed_state_once", GLOBALS, |mut session| {
        let log = session.script(|server| server.configure(&[State::Maximized, State::Activated]));
        assert_eq!(states(&log), [WindowState::MAXIMIZED]);
        let log = session.script(|server| server.configure(&[State::Maximized]));
        assert_eq!(states(&log), []);
        let log = session.script(|server| server.configure(&[State::Maximized, State::Fullscreen]));
        assert_eq!(states(&log), [WindowState::MAXIMIZED | WindowState::FULLSCREEN]);
        let log = session.script(|server| server.configure(&[]));
        assert_eq!(states(&log), [WindowState::empty()]);
    });
}

/// Configures that change the state and change it back within one turn report nothing, and two
/// changes in one turn report the second: a turn reports the state it ends in.
#[test]
fn a_turn_reports_the_state_it_ends_in() {
    scripted("a_turn_reports_the_state_it_ends_in", GLOBALS, |mut session| {
        let log = session.script(|server| {
            server.configure(&[State::Fullscreen]);
            server.configure(&[]);
        });
        assert_eq!(states(&log), []);
        let log = session.script(|server| {
            server.configure(&[State::Fullscreen]);
            server.configure(&[State::Maximized]);
        });
        assert_eq!(states(&log), [WindowState::MAXIMIZED]);
    });
}
