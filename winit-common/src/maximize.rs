//! Whether a window is maximized, for a backend whose window system answers only for some windows.
//!
//! On macOS a resizable window is maximized by AppKit's zoom, which moves it to its standard frame,
//! and AppKit's `isZoomed` answers whether it is there. A window without the resizable style is not
//! resized by the zoom: the backend maximizes it by setting its frame itself, to the frame the zoom
//! uses for a resizable window. For such a window the backend judges the state the same way, by
//! comparing the window's frame with that frame.
//!
//! The decision and the comparison are here, so they run on every platform; reading the frames is
//! the backend's.
//!
//! This is not part of winit's public API.

/// A rectangle in one backend's coordinate space: a window's frame, or the frame a maximize gives
/// it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Whether a window is maximized.
///
/// A resizable window is maximized by the window system's own zoom, so the answer is the window
/// system's (`zoomed`). A window that is not resizable is maximized by setting its frame to
/// `maximized_frame`, so it is maximized while its frame is exactly that frame: the one the backend
/// set, unchanged. With no screen connected there is no such frame, and no such window is
/// maximized.
pub fn is_maximized(
    resizable: bool,
    zoomed: impl FnOnce() -> bool,
    frame: Frame,
    maximized_frame: Option<Frame>,
) -> bool {
    if resizable { zoomed() } else { Some(frame) == maximized_frame }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen's visible frame.
    const VISIBLE: Frame = Frame { x: 0.0, y: 0.0, width: 1440.0, height: 875.0 };

    fn not_asked() -> bool {
        panic!("the window system is not asked for a window that is not resizable")
    }

    #[test]
    fn a_window_that_is_not_resizable_is_maximized_while_its_frame_is_the_maximized_frame() {
        assert!(is_maximized(false, not_asked, VISIBLE, Some(VISIBLE)));
        for frame in [
            Frame { x: 10.0, ..VISIBLE },
            Frame { y: 10.0, ..VISIBLE },
            Frame { width: 1439.0, ..VISIBLE },
            Frame { height: 874.0, ..VISIBLE },
            Frame { x: 200.0, y: 150.0, width: 720.0, height: 480.0 },
        ] {
            assert!(!is_maximized(false, not_asked, frame, Some(VISIBLE)), "{frame:?} is not it");
        }
    }

    #[test]
    fn with_no_screen_a_window_that_is_not_resizable_is_not_maximized() {
        assert!(!is_maximized(false, not_asked, VISIBLE, None));
        assert!(is_maximized(true, || true, VISIBLE, None), "a resizable one as AppKit answers");
    }

    #[test]
    fn a_resizable_window_is_maximized_as_the_window_system_answers() {
        let elsewhere = Frame { x: 200.0, y: 150.0, width: 720.0, height: 480.0 };
        assert!(is_maximized(true, || true, elsewhere, Some(VISIBLE)));
        assert!(!is_maximized(true, || false, VISIBLE, Some(VISIBLE)));
    }
}
