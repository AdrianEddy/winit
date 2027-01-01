//! The input serial that an activation token is asked for with.

mod compositor;

use winit_wayland::Window;

use crate::compositor::{Globals, OutputSpec, scripted};

const ONE: OutputSpec = OutputSpec { name: "one", x: 0, scale: 1, described: true };
const GLOBALS: Globals =
    Globals { outputs: &[ONE], xdg_output: None, subcompositor: false, decorates: false };

/// A token that is asked for after a pen's tap has the tap's serial, and one that is asked for
/// before any input has none. RED where a tablet tool's press isn't recorded.
#[test]
fn a_token_has_the_serial_of_a_pen_s_tap() {
    scripted("a_token_has_the_serial_of_a_pen_s_tap", GLOBALS, |mut session| {
        let window = session.shared_window();
        let window = window.cast_ref::<Window>().expect("a Wayland window");
        window.request_activation_token().expect("the compositor gives tokens");
        session.script(|_| {});
        let tap = session.query(|server| server.tap_with_pen());
        session.script(|_| {});
        window.request_activation_token().expect("the compositor gives tokens");
        session.script(|_| {});
        assert_eq!(session.query(|server| server.token_serials.clone()), [None, Some(tap)]);
    });
}
