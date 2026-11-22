use std::borrow::Cow;
use std::num::NonZeroU32;
use std::ops::RangeInclusive;

use dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use sctk::compositor::SurfaceData;
use sctk::output::{Mode, OutputData};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::protocol::wl_output::WlOutput;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use winit_core::monitor::{MonitorHandleProvider as CoreMonitorHandle, VideoMode};

#[derive(Clone, Debug)]
pub struct MonitorHandle {
    pub(crate) proxy: WlOutput,
}

impl MonitorHandle {
    #[inline]
    pub(crate) fn new(proxy: WlOutput) -> Self {
        Self { proxy }
    }

    /// The output's rectangle in the compositor's logical space (`LogicalRect::of_output`).
    pub(crate) fn logical_geometry(&self) -> LogicalRect {
        let output_data = self.proxy.data::<OutputData>().unwrap();
        output_data.with_output_info(|info| {
            let mode_size =
                info.modes.iter().find(|mode| mode.current).map_or((0, 0), |mode| mode.dimensions);
            // What the output has not sent is 0.
            let xdg_output = match (info.logical_position, info.logical_size) {
                (None, None) => None,
                (position, size) => Some((position.unwrap_or_default(), size.unwrap_or_default())),
            };
            LogicalRect::of_output(info.location, mode_size, info.scale_factor, xdg_output)
        })
    }
}

impl CoreMonitorHandle for MonitorHandle {
    fn id(&self) -> u128 {
        self.native_id() as _
    }

    fn native_id(&self) -> u64 {
        let output_data = self.proxy.data::<OutputData>().unwrap();
        output_data.with_output_info(|info| info.id as u64)
    }

    fn name(&self) -> Option<Cow<'_, str>> {
        let output_data = self.proxy.data::<OutputData>().unwrap();
        output_data.with_output_info(|info| info.name.clone().map(Cow::Owned))
    }

    fn position(&self) -> Option<PhysicalPosition<i32>> {
        let output_data = self.proxy.data::<OutputData>().unwrap();
        Some(output_data.with_output_info(|info| {
            info.logical_position.map_or_else(
                || {
                    LogicalPosition::<i32>::from(info.location)
                        .to_physical(info.scale_factor as f64)
                },
                |logical_position| {
                    LogicalPosition::<i32>::from(logical_position)
                        .to_physical(info.scale_factor as f64)
                },
            )
        }))
    }

    fn scale_factor(&self) -> f64 {
        let output_data = self.proxy.data::<OutputData>().unwrap();
        output_data.scale_factor() as f64
    }

    fn current_video_mode(&self) -> Option<winit_core::monitor::VideoMode> {
        let output_data = self.proxy.data::<OutputData>().unwrap();
        output_data.with_output_info(|info| {
            let mode = info.modes.iter().find(|mode| mode.current).cloned();

            mode.map(wayland_mode_to_core_mode)
        })
    }

    fn video_modes(&self) -> Box<dyn Iterator<Item = VideoMode>> {
        let output_data = self.proxy.data::<OutputData>().unwrap();
        let modes = output_data.with_output_info(|info| info.modes.clone());

        Box::new(modes.into_iter().map(wayland_mode_to_core_mode))
    }
}

impl PartialEq for MonitorHandle {
    fn eq(&self, other: &Self) -> bool {
        self.native_id() == other.native_id()
    }
}

impl Eq for MonitorHandle {}

/// Whether `output` is one of `monitors`, the outputs the event loop bound and has described.
///
/// The proxies are compared, not the monitors' ids: an output another library on the same
/// connection bound is a different proxy for the same output, and one the compositor removed is
/// no longer listed, whatever data its proxy still carries.
pub(crate) fn is_monitor(output: &WlOutput, monitors: &[MonitorHandle]) -> bool {
    monitors.iter().any(|monitor| monitor.proxy == *output)
}

/// The monitors a surface is on, in the order it entered them, oldest first: the outputs the
/// compositor said it entered (`wl_surface.enter`) and has not said it left, that are still among
/// `monitors` ([`is_monitor`]).
///
/// A surface enters an output once per `wl_output` the client bound for it, another library's
/// included, and keeps an output the compositor removed until a `wl_surface.leave` that may never
/// come once the output is released.
pub(crate) fn entered_monitors(surface: &WlSurface, monitors: &[MonitorHandle]) -> Vec<WlOutput> {
    let Some(data) = surface.data::<SurfaceData<()>>() else { return Vec::new() };
    data.outputs().filter(|output| is_monitor(output, monitors)).collect()
}

/// Convert the wayland's [`Mode`] to winit's [`VideoMode`].
fn wayland_mode_to_core_mode(mode: Mode) -> VideoMode {
    VideoMode::new(
        (mode.dimensions.0, mode.dimensions.1).into(),
        None,
        NonZeroU32::new(mode.refresh_rate as u32),
    )
}

/// A rectangle in the compositor's logical space, which chooses the output a new window is expected
/// on (`output_for_window`). Its corners are inclusive: `width` × `height` at `x`, `y` spans
/// `x ..= x + width - 1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogicalRect {
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
}

impl LogicalRect {
    pub(crate) fn new(position: (i32, i32), size: (i32, i32)) -> Self {
        let (left, top) = (i64::from(position.0), i64::from(position.1));
        Self { left, top, right: left + i64::from(size.0) - 1, bottom: top + i64::from(size.1) - 1 }
    }

    /// An output's rectangle: the `xdg_output` logical rectangle, unless the output is scaled and
    /// that rectangle has the current mode's size, which Mutter sent in error (mutter#2631);
    /// otherwise the `wl_output` position, with the current mode's size divided by the output's
    /// scale, rounded half away from zero.
    fn of_output(
        location: (i32, i32),
        mode_size: (i32, i32),
        scale: i32,
        xdg_output: Option<((i32, i32), (i32, i32))>,
    ) -> Self {
        match xdg_output {
            Some((position, size)) if !(scale > 1 && size == mode_size) => {
                Self::new(position, size)
            },
            _ => {
                let scaled = |length: i32| (f64::from(length) / f64::from(scale)).round() as i32;
                Self::new(location, (scaled(mode_size.0), scaled(mode_size.1)))
            },
        }
    }

    /// The top-left corner.
    pub(crate) fn position(&self) -> LogicalPosition<i32> {
        LogicalPosition::new(self.left as i32, self.top as i32)
    }

    /// The width and height.
    pub(crate) fn size(&self) -> LogicalSize<i32> {
        LogicalSize::new((self.right - self.left + 1) as i32, (self.bottom - self.top + 1) as i32)
    }

    /// The centre, rounded toward zero.
    fn center(&self) -> (i64, i64) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }

    /// Both sides have length 0.
    fn is_null(&self) -> bool {
        self.right == self.left - 1 && self.bottom == self.top - 1
    }

    /// The coordinates one axis covers; an inverted span covers its mirror image.
    fn span(start: i64, end: i64) -> RangeInclusive<i64> {
        if end < start - 1 { end + 1..=start - 1 } else { start..=end }
    }

    /// The point is on the rectangle, its edges included.
    fn contains(&self, (x, y): (i64, i64)) -> bool {
        Self::span(self.left, self.right).contains(&x)
            && Self::span(self.top, self.bottom).contains(&y)
    }

    /// The rectangles share a point, and neither has both sides of length 0.
    fn intersects(&self, other: &Self) -> bool {
        if self.is_null() || other.is_null() {
            return false;
        }
        let overlap = |a: RangeInclusive<i64>, b: RangeInclusive<i64>| {
            a.start() <= b.end() && b.start() <= a.end()
        };
        overlap(Self::span(self.left, self.right), Self::span(other.left, other.right))
            && overlap(Self::span(self.top, self.bottom), Self::span(other.top, other.bottom))
    }
}

/// The output a new top-level window is expected on, as an index into `outputs`, the outputs'
/// rectangles in the order the outputs were described, for the window's requested rectangle
/// `window`: the first output if it contains the rectangle's centre, else the first output that
/// does, else the last one the rectangle intersects, else the first.
///
/// `outputs` must not be empty.
pub(crate) fn output_for_window(outputs: &[LogicalRect], window: LogicalRect) -> usize {
    let center = window.center();
    if outputs[0].contains(center) {
        return 0;
    }
    let mut fallback = 0;
    for (index, output) in outputs.iter().enumerate() {
        if output.contains(center) {
            return index;
        }
        if output.intersects(&window) {
            fallback = index;
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use dpi::{LogicalPosition, LogicalSize};

    use super::{LogicalRect, output_for_window};

    /// A at 2x (2560x1440 pixels, 1280x720 logical) at the origin, B at 1x (1920x1080) to its
    /// right.
    const A: LogicalRect = LogicalRect { left: 0, top: 0, right: 1279, bottom: 719 };
    const B: LogicalRect = LogicalRect { left: 1280, top: 0, right: 3199, bottom: 1079 };

    #[test]
    fn rectangles_have_inclusive_edges() {
        assert_eq!(LogicalRect::new((0, 0), (1280, 720)), A);
        assert_eq!(LogicalRect::new((1280, 0), (1920, 1080)), B);
        assert_eq!(
            (B.position(), B.size()),
            (LogicalPosition::new(1280, 0), LogicalSize::new(1920, 1080))
        );
        assert!(A.contains((1279, 719)));
        assert!(!A.contains((1280, 0)));
        // Side by side, they share no point.
        assert!(!A.intersects(&B));
        assert!(A.intersects(&LogicalRect::new((1279, 719), (1, 1))));
        // The centre rounds toward zero, on either side of the origin.
        assert_eq!(LogicalRect::new((0, 0), (800, 600)).center(), (399, 299));
        assert_eq!(LogicalRect::new((-500, 0), (800, 600)).center(), (-100, 299));
        // An empty rectangle contains nothing.
        assert!(!LogicalRect::new((10, 10), (0, 0)).contains((10, 10)));
        assert!(!LogicalRect::new((10, 10), (0, 0)).intersects(&A));
    }

    #[test]
    fn an_output_is_its_xdg_output_rectangle() {
        let rect = LogicalRect::of_output((0, 0), (2560, 1440), 2, Some(((0, 0), (1280, 720))));
        assert_eq!(rect, A);
        // A fractional scale shows only in the logical size.
        let rect = LogicalRect::of_output((0, 0), (2880, 1800), 2, Some(((0, 0), (1920, 1200))));
        assert_eq!(rect, LogicalRect::new((0, 0), (1920, 1200)));
    }

    /// At a fractional scale the compositor advertises the scale rounded up: 1.5 is a `wl_output`
    /// scale of 2. The mode over that scale is not the output's logical size; `xdg_output`'s is.
    #[test]
    fn a_fractionally_scaled_output_keeps_its_xdg_output_size() {
        let rect = LogicalRect::of_output((0, 0), (2880, 1620), 2, Some(((1920, 0), (1920, 1080))));
        assert_eq!(
            (rect.position(), rect.size()),
            (LogicalPosition::new(1920, 0), LogicalSize::new(1920, 1080))
        );
    }

    #[test]
    fn a_logical_size_equal_to_the_mode_of_a_scaled_output_is_ignored() {
        // Mutter's error (mutter#2631): the logical size is the mode's.
        let rect = LogicalRect::of_output((0, 0), (2560, 1440), 2, Some(((0, 0), (2560, 1440))));
        assert_eq!(rect, A);
        // At 1x the two are the same anyway.
        let rect = LogicalRect::of_output((0, 0), (1920, 1080), 1, Some(((1280, 0), (1920, 1080))));
        assert_eq!(rect, B);
    }

    #[test]
    fn without_xdg_output_an_output_is_its_mode_divided_by_its_scale() {
        assert_eq!(LogicalRect::of_output((1280, 0), (1920, 1080), 1, None), B);
        // Half a pixel rounds away from zero.
        let rect = LogicalRect::of_output((0, 0), (1367, 769), 2, None);
        assert_eq!(rect, LogicalRect::new((0, 0), (684, 385)));
        // Without a current mode the size is 0.
        let rect = LogicalRect::of_output((5, 5), (0, 0), 1, None);
        assert_eq!(rect, LogicalRect::new((5, 5), (0, 0)));
    }

    #[test]
    fn a_window_centred_on_the_first_output_is_on_it() {
        let window = LogicalRect::new((0, 0), (800, 600));
        assert_eq!(output_for_window(&[A, B], window), 0);
        // Even when another output contains the centre too.
        assert_eq!(output_for_window(&[A, A], window), 0);
    }

    #[test]
    fn a_window_centred_off_the_first_output_is_on_the_first_output_containing_its_centre() {
        // B is first: the origin is on A.
        let window = LogicalRect::new((0, 0), (800, 600));
        assert_eq!(output_for_window(&[B, A], window), 1);
        let window = LogicalRect::new((1500, 100), (800, 600));
        assert_eq!(output_for_window(&[A, B], window), 1);
    }

    #[test]
    fn a_window_centred_on_no_output_is_on_the_last_output_it_intersects() {
        let elsewhere = LogicalRect::new((0, 5000), (100, 100));
        // Over both A and B, its centre below A and left of B.
        let window = LogicalRect::new((1000, 500), (600, 1200));
        assert_eq!(window.center(), (1299, 1099));
        assert_eq!(output_for_window(&[elsewhere, A, B], window), 2);
        assert_eq!(output_for_window(&[elsewhere, B, A], window), 2);
        // Left of A.
        let window = LogicalRect::new((-500, 0), (800, 600));
        assert_eq!(output_for_window(&[B, A], window), 1);
    }

    #[test]
    fn a_window_on_no_output_is_on_the_first_output() {
        let window = LogicalRect::new((-5000, -5000), (800, 600));
        assert_eq!(output_for_window(&[B, A], window), 0);
    }
}
