//! Unit tests for the geometry a window's getters answer once the server no longer has the window,
//! which run without an X server.

use super::*;

/// The size the window was created with.
const CREATION_SIZE: (u32, u32) = (800, 600);

/// The state of a window just created, before any `ConfigureNotify`.
fn created_window() -> SharedState {
    SharedState::new(X11MonitorHandle::dummy(), &WindowAttributes::default()).into_inner().unwrap()
}

/// Frame extents as the window manager reports them in `_NET_FRAME_EXTENTS`: left, right, top
/// (the title bar) and bottom.
fn frame_extents(left: u32, right: u32, top: u32, bottom: u32) -> util::FrameExtentsHeuristic {
    util::FrameExtentsHeuristic {
        frame_extents: util::FrameExtents::new(left, right, top, bottom),
        heuristic_path: util::FrameExtentsHeuristicPath::Supported,
    }
}

#[test]
fn the_surface_size_is_the_creation_size_before_any_configure() {
    let state = created_window();
    assert_eq!(state.last_known_surface_size(CREATION_SIZE), CREATION_SIZE);
}

#[test]
fn the_surface_size_is_the_last_configure_s_size() {
    let mut state = created_window();
    state.size = Some((500, 400));
    assert_eq!(state.last_known_surface_size(CREATION_SIZE), (500, 400));
}

#[test]
fn the_outer_size_adds_the_cached_frame_extents() {
    let mut state = created_window();
    state.frame_extents = Some(frame_extents(2, 3, 24, 4));
    assert_eq!(state.last_known_outer_size(CREATION_SIZE), (805, 628));
    state.size = Some((500, 400));
    assert_eq!(state.last_known_outer_size(CREATION_SIZE), (505, 428));
}

#[test]
fn the_outer_size_is_the_surface_size_where_no_frame_extents_are_cached() {
    let mut state = created_window();
    assert_eq!(state.last_known_outer_size(CREATION_SIZE), CREATION_SIZE);
    state.size = Some((500, 400));
    assert_eq!(state.last_known_outer_size(CREATION_SIZE), (500, 400));
}

#[test]
fn the_surface_position_is_the_cached_frame_extents_inset() {
    let mut state = created_window();
    state.frame_extents = Some(frame_extents(2, 3, 24, 4));
    assert_eq!(state.last_known_surface_position(), (2, 24));
}

#[test]
fn the_surface_position_is_zero_where_no_frame_extents_are_cached() {
    let state = created_window();
    assert_eq!(state.last_known_surface_position(), (0, 0));
}
