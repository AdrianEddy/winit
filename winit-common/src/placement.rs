//! Which monitor holds a new window's requested position.
//!
//! A backend lays its desktop out in one unit: physical pixels on Windows, points (logical
//! coordinates) on macOS. A position in that unit names one point of the desktop. A position in
//! the other unit names a point only once a scale factor is chosen, and on a desktop whose
//! monitors have different scale factors it can name a point on more than one monitor. Such a
//! position is held by a monitor when, converted at that monitor's own scale factor, it lies on
//! that monitor: the window is then placed where a later `set_outer_position` with the same
//! position would leave it, at the scale factor it has there.
//!
//! This is only needed by backends that create a window at its position, and choose its scale
//! factor from the monitor it is created on; it is not part of winit's public API.

use dpi::Position;

/// The unit a backend lays its desktop out in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DesktopUnit {
    /// Physical pixels: each monitor's rectangle in its own pixels, in one space (Windows).
    Physical,
    /// Logical coordinates: each monitor's rectangle in points, in one space (macOS).
    Logical,
}

/// A monitor's rectangle in its desktop's unit, and its scale factor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorArea {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale_factor: f64,
}

impl MonitorArea {
    /// Whether `position`, in the desktop's unit at this monitor's scale factor, lies on this
    /// monitor: its rectangle holds its left and top edges, not its right and bottom ones. On a
    /// desktop laid out in physical pixels the position is the whole pixel a window placed there
    /// gets (`to_physical::<i32>`), so the monitor that holds it is the one its corner lands on.
    pub fn holds(&self, position: Position, unit: DesktopUnit) -> bool {
        let (x, y): (f64, f64) = match unit {
            DesktopUnit::Physical => {
                let (x, y): (i32, i32) = position.to_physical::<i32>(self.scale_factor).into();
                (x.into(), y.into())
            },
            DesktopUnit::Logical => position.to_logical::<f64>(self.scale_factor).into(),
        };
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// The index of the first of `monitors` that holds `position` ([`MonitorArea::holds`]), or `None`
/// when none does.
///
/// A position in the desktop's unit is held by the one monitor whose rectangle contains it. One in
/// the other unit can be held by several, and the order of `monitors` decides: a caller lists
/// first the monitor whose scale factor it converts such a position with when no monitor is known,
/// so a position that lands on that monitor at that scale factor is placed as before.
pub fn monitor_holding(
    position: Position,
    unit: DesktopUnit,
    monitors: &[MonitorArea],
) -> Option<usize> {
    monitors.iter().position(|monitor| monitor.holds(position, unit))
}

#[cfg(test)]
mod tests;
