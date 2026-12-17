//! Which monitors a window is on and the scale it takes by them, in the orders a compositor may
//! send its events in.

mod compositor;

use wayland_backend::client::Backend;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use winit_core::window::Window;

use crate::compositor::{Entry, Globals, OutputSpec, last, scales, scripted};

/// An output of scale 1, described as it is bound.
const ONE: OutputSpec = OutputSpec { name: "one", x: 0, scale: 1, described: true };
/// Its right neighbour, of scale 1 too.
const OTHER: OutputSpec = OutputSpec { name: "other", x: 1920, scale: 1, described: true };
/// An output of scale 2, where a window without a position is expected.
const TWO: OutputSpec = OutputSpec { name: "two", x: 0, scale: 2, described: true };
/// An output whose description the script sends.
const LATE: OutputSpec = OutputSpec { name: "late", x: 0, scale: 1, described: false };

const fn globals(outputs: &'static [OutputSpec]) -> Globals {
    Globals { outputs, xdg_output: None, subcompositor: false, decorates: false }
}

/// An enter of a monitor and the leave of it count once each, and move the window's monitor.
#[test]
fn an_enter_and_a_leave_count_once_each() {
    scripted("an_enter_and_a_leave_count_once_each", globals(&[ONE, OTHER]), |mut session| {
        let log = session.script(|server| server.enter(0));
        assert_eq!(last(&log).window_outputs_generation, 1);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("one"));
        let log = session.script(|server| {
            server.enter(1);
            server.leave(0);
        });
        assert_eq!(last(&log).window_outputs_generation, 3);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("other"));
    });
}

/// A compositor may send the enter before the output's description is done: the output is no
/// monitor yet, and its listing counts as the enter.
#[test]
fn an_enter_before_the_listing_counts_at_the_listing() {
    let name = "an_enter_before_the_listing_counts_at_the_listing";
    scripted(name, globals(&[LATE]), |mut session| {
        let log = session.script(|server| server.enter(0));
        assert_eq!(last(&log).window_outputs_generation, 0);
        assert_eq!(last(&log).monitors_generation, 0);
        assert_eq!(last(&log).current_monitor, None);
        let log = session.script(|server| {
            server.describe(0);
            server.done(0);
        });
        assert_eq!(last(&log).window_outputs_generation, 1);
        assert_eq!(last(&log).monitors_generation, 1);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("late"));
    });
}

/// A surface that entered and left an output before it was listed is not on it at the listing.
#[test]
fn an_enter_and_a_leave_before_the_listing_count_nothing() {
    let name = "an_enter_and_a_leave_before_the_listing_count_nothing";
    scripted(name, globals(&[LATE]), |mut session| {
        let log = session.script(|server| {
            server.enter(0);
            server.leave(0);
            server.describe(0);
            server.done(0);
        });
        assert_eq!(last(&log).monitors_generation, 1);
        assert_eq!(last(&log).window_outputs_generation, 0);
        assert_eq!(last(&log).current_monitor, None);
    });
}

/// Below version 3 an output's description ends with both its `wl_output` and its `xdg_output`
/// `done`, in either order. The later one lists it, once, and a later description counts nothing.
fn the_listing_counts_once(name: &str, xdg_first: bool) {
    let globals =
        Globals { outputs: &[LATE], xdg_output: Some(2), subcompositor: false, decorates: false };
    scripted(name, globals, move |mut session| {
        let log = session.script(move |server| {
            server.enter(0);
            if xdg_first {
                server.describe(0);
                server.describe_xdg(0);
                server.done_xdg(0);
            } else {
                server.describe(0);
                server.done(0);
            }
        });
        assert_eq!(last(&log).monitors_generation, 0, "half described");
        assert_eq!(last(&log).window_outputs_generation, 0, "half described");
        let log = session.script(move |server| {
            if xdg_first {
                server.done(0);
            } else {
                server.describe_xdg(0);
                server.done_xdg(0);
            }
        });
        assert_eq!(last(&log).monitors_generation, 1, "listed");
        assert_eq!(last(&log).window_outputs_generation, 1, "listed");
        assert_eq!(last(&log).current_monitor.as_deref(), Some("late"));
        let log = session.script(|server| {
            server.describe(0);
            server.done(0);
        });
        assert_eq!(last(&log).monitors_generation, 2, "described again");
        assert_eq!(last(&log).window_outputs_generation, 1, "described again");
    });
}

#[test]
fn a_listing_by_the_xdg_output_s_done_counts_once() {
    the_listing_counts_once("a_listing_by_the_xdg_output_s_done_counts_once", false);
}

#[test]
fn a_listing_by_the_output_s_done_after_the_xdg_output_s_counts_once() {
    let name = "a_listing_by_the_output_s_done_after_the_xdg_output_s_counts_once";
    the_listing_counts_once(name, true);
}

/// An output that was never described was no monitor, so its removal changes nothing.
#[test]
fn the_removal_of_an_output_never_listed_changes_nothing() {
    let name = "the_removal_of_an_output_never_listed_changes_nothing";
    scripted(name, globals(&[LATE]), |mut session| {
        let log = session.script(|server| {
            server.enter(0);
            server.remove(0);
        });
        assert_eq!(last(&log).monitors_generation, 0);
        assert_eq!(last(&log).window_outputs_generation, 0);
        assert_eq!(last(&log).current_monitor, None);
    });
}

/// A removal counts as the leave the compositor may not send, and the window is on the monitor no
/// longer.
#[test]
fn a_removal_counts_as_the_leave() {
    scripted("a_removal_counts_as_the_leave", globals(&[ONE, OTHER]), |mut session| {
        let log = session.script(|server| {
            server.enter(0);
            server.enter(1);
        });
        let before = last(&log).clone();
        let log = session.script(|server| server.remove(0));
        assert_eq!(last(&log).monitors_generation, before.monitors_generation + 1);
        assert_eq!(last(&log).window_outputs_generation, before.window_outputs_generation + 1);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("other"));
    });
}

/// A leave sent before the removal is the one counted.
#[test]
fn a_leave_and_then_the_removal_count_once() {
    scripted("a_leave_and_then_the_removal_count_once", globals(&[ONE, OTHER]), |mut session| {
        let log = session.script(|server| {
            server.enter(0);
            server.enter(1);
        });
        let before = last(&log).clone();
        let log = session.script(|server| {
            server.leave(0);
            server.remove(0);
        });
        assert_eq!(last(&log).monitors_generation, before.monitors_generation + 1);
        assert_eq!(last(&log).window_outputs_generation, before.window_outputs_generation + 1);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("other"));
    });
}

/// A leave sent after the removal, read with it, names an output the client has released by then:
/// the removal already counted it.
#[test]
fn a_removal_and_then_the_leave_count_once() {
    scripted("a_removal_and_then_the_leave_count_once", globals(&[ONE, OTHER]), |mut session| {
        let log = session.script(|server| {
            server.enter(0);
            server.enter(1);
        });
        let before = last(&log).clone();
        let log = session.script(|server| {
            server.remove(0);
            server.leave(0);
        });
        assert_eq!(last(&log).monitors_generation, before.monitors_generation + 1);
        assert_eq!(last(&log).window_outputs_generation, before.window_outputs_generation + 1);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("other"));
    });
}

/// Another library on the client's connection, which binds the output for itself.
struct Guest;

impl Dispatch<WlRegistry, GlobalListContents> for Guest {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for Guest {
    fn event(
        _: &mut Self,
        _: &WlOutput,
        _: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Bind the output once more, on `window`'s connection.
fn bind_again(window: &dyn Window) -> (EventQueue<Guest>, WlOutput) {
    let handle = window.rwh_06_display_handle().display_handle().unwrap().as_raw();
    let rwh_06::RawDisplayHandle::Wayland(handle) = handle else {
        panic!("not a Wayland display: {handle:?}");
    };
    // SAFETY: the display is the event loop's, alive as long as the session, which the caller
    // keeps longer than what is returned here.
    let backend = unsafe { Backend::from_foreign_display(handle.display.as_ptr().cast()) };
    let connection = Connection::from_backend(backend);
    let (globals, mut queue) = registry_queue_init::<Guest>(&connection).unwrap();
    let output = globals.bind(&queue.handle(), 4..=4, ()).unwrap();
    queue.roundtrip(&mut Guest).unwrap();
    (queue, output)
}

/// The compositor sends an enter for each binding the client has. Only the event loop's own is a
/// monitor.
#[test]
fn an_enter_of_another_library_s_binding_is_no_monitor_s() {
    let name = "an_enter_of_another_library_s_binding_is_no_monitor_s";
    scripted(name, globals(&[ONE]), |mut session| {
        let guest = bind_again(session.window());
        let log = session.script(|server| server.enter_binding(0, 1));
        assert_eq!(last(&log).window_outputs_generation, 0);
        assert_eq!(last(&log).current_monitor, None);
        let log = session.script(|server| server.enter(0));
        assert_eq!(last(&log).window_outputs_generation, 1);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("one"));
        drop(guest);
    });
}

/// A window expected on an output of scale 2 starts at 2. The compositor puts it on one of scale 1
/// and prefers 2 in the same read: the enter alone judges nothing, so the window stays at 2 and is
/// told nothing.
#[test]
fn a_preference_read_with_the_enter_wins_over_the_default() {
    let name = "a_preference_read_with_the_enter_wins_over_the_default";
    scripted(name, globals(&[TWO, OTHER]), |mut session| {
        assert_eq!(session.window().scale_factor(), 2.0);
        let log = session.script(|server| {
            server.enter(1);
            server.prefer_scale(2);
        });
        assert_eq!(scales(&log), []);
        assert_eq!(last(&log).scale_factor, 2.0);
    });
}

/// The same with the preference first, in an earlier turn: it stands.
#[test]
fn a_preference_before_the_enter_stands() {
    let name = "a_preference_before_the_enter_stands";
    scripted(name, globals(&[TWO, OTHER]), |mut session| {
        let log = session.script(|server| server.prefer_scale(2));
        assert_eq!(scales(&log), []);
        let log = session.script(|server| server.enter(1));
        assert_eq!(scales(&log), []);
        assert_eq!(last(&log).scale_factor, 2.0);
    });
}

/// Without a preference the surface prefers 1, and the application is told in the turn that read
/// the enter: before `about_to_wait` first reads the new monitor.
#[test]
fn the_default_is_told_in_the_turn_of_the_enter() {
    let name = "the_default_is_told_in_the_turn_of_the_enter";
    scripted(name, globals(&[TWO, OTHER]), |mut session| {
        let log = session.script(|server| server.enter(1));
        assert_eq!(scales(&log), [1.0]);
        let told = log.iter().position(|entry| *entry == Entry::Scale(1.0));
        let read = log.iter().position(
            |entry| matches!(entry, Entry::Turn(reading) if reading.window_outputs_generation == 1),
        );
        assert!(told < read, "{log:?}");
        assert_eq!(last(&log).scale_factor, 1.0);
    });
}

/// On several monitors the one entered first decides: at its own scale the window keeps it, and
/// takes the default once only the other is left.
#[test]
fn the_oldest_monitor_decides_the_default() {
    let name = "the_oldest_monitor_decides_the_default";
    scripted(name, globals(&[TWO, OTHER]), |mut session| {
        let log = session.script(|server| {
            server.enter(0);
            server.enter(1);
        });
        assert_eq!(scales(&log), []);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("two"));
        let log = session.script(|server| server.leave(0));
        assert_eq!(scales(&log), [1.0]);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("other"));
    });
}

/// The oldest monitor's new scale has the default judged again.
#[test]
fn a_monitor_s_new_scale_has_the_default_judged_again() {
    let name = "a_monitor_s_new_scale_has_the_default_judged_again";
    scripted(name, globals(&[TWO]), |mut session| {
        let log = session.script(|server| server.enter(0));
        assert_eq!(scales(&log), []);
        let log = session.script(|server| server.rescale(0, 1));
        assert_eq!(scales(&log), [1.0]);
        assert_eq!(last(&log).window_outputs_generation, 1);
    });
}

/// So does its removal, which makes the next one the oldest.
#[test]
fn a_monitor_s_removal_has_the_default_judged_again() {
    let name = "a_monitor_s_removal_has_the_default_judged_again";
    scripted(name, globals(&[TWO, OTHER]), |mut session| {
        let log = session.script(|server| {
            server.enter(0);
            server.enter(1);
        });
        assert_eq!(scales(&log), []);
        let log = session.script(|server| server.remove(0));
        assert_eq!(scales(&log), [1.0]);
        assert_eq!(last(&log).current_monitor.as_deref(), Some("other"));
    });
}
