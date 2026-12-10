use dpi::{LogicalPosition, PhysicalPosition, Position};

use super::{DesktopUnit, MonitorArea, monitor_holding};

fn area(x: f64, y: f64, width: f64, height: f64, scale_factor: f64) -> MonitorArea {
    MonitorArea { x, y, width, height, scale_factor }
}

fn physical(x: i32, y: i32) -> Position {
    PhysicalPosition::new(x, y).into()
}

fn logical(x: f64, y: f64) -> Position {
    LogicalPosition::new(x, y).into()
}

/// A desktop laid out in physical pixels: a 1920x1080 monitor at scale 1, a 3840x2160 one at scale
/// 2 to its right, and a 1920x1200 one at scale 1.5 to the left of the first.
fn physical_desktop() -> [MonitorArea; 3] {
    [
        area(0.0, 0.0, 1920.0, 1080.0, 1.0),
        area(1920.0, 0.0, 3840.0, 2160.0, 2.0),
        area(-1920.0, 0.0, 1920.0, 1200.0, 1.5),
    ]
}

/// **A position in the desktop's unit is held by the one monitor whose rectangle contains it**,
/// whatever the scale factors: its left and top edges are the monitor's, its right and bottom
/// edges the next one's. Plant: the right and bottom edges counted in (red: (1920, 0) read as the
/// first monitor's).
#[test]
fn a_position_in_the_desktop_unit_is_held_by_the_monitor_containing_it() {
    let desktop = physical_desktop();
    let unit = DesktopUnit::Physical;
    assert_eq!(monitor_holding(physical(100, 100), unit, &desktop), Some(0));
    assert_eq!(monitor_holding(physical(0, 0), unit, &desktop), Some(0));
    assert_eq!(monitor_holding(physical(1919, 1079), unit, &desktop), Some(0));
    assert_eq!(monitor_holding(physical(1920, 0), unit, &desktop), Some(1));
    assert_eq!(monitor_holding(physical(3000, 1500), unit, &desktop), Some(1));
    assert_eq!(monitor_holding(physical(-1, 1199), unit, &desktop), Some(2));
    assert_eq!(monitor_holding(physical(100, 1080), unit, &desktop), None);
    assert_eq!(monitor_holding(physical(5760, 0), unit, &desktop), None);
    assert_eq!(monitor_holding(physical(-1921, 0), unit, &desktop), None);
}

/// **A logical position on a desktop laid out in physical pixels is held by each monitor it lands
/// on at that monitor's own scale factor**, and the first such monitor listed wins. (1000, 500)
/// lands on the first monitor at its scale 1 and on the second at its scale 2, (2000, 1000);
/// (2000, 500) only on the second, (4000, 1000); (-1000, 100) only on the third, (-1500, 150);
/// (1000, 1500) on none. With the second listed first, (1000, 500) is the second's, and
/// (700, 700), which the second does not hold at its scale (1400, 1400), is the first's at its
/// own. A position is held where it rounds to: (1535.7, 100) at 1.25 is the pixel (1920, 125), and
/// (-0.2, 100) the pixel (0, 125).
/// Plants: every monitor tested at the scale factor of the monitor listed first (red:
/// (700, 700) with the second listed first read as no monitor's, the first tested at (1400, 1400));
/// the unrounded position tested (red: (1535.7, 100) read as the first monitor's, at 1919.625, and
/// (-0.2, 100) as the left one's).
#[test]
fn a_logical_position_is_held_where_it_lands_at_each_monitor_s_own_scale() {
    let desktop = physical_desktop();
    let unit = DesktopUnit::Physical;
    assert_eq!(monitor_holding(logical(1000.0, 500.0), unit, &desktop), Some(0));
    assert_eq!(monitor_holding(logical(2000.0, 500.0), unit, &desktop), Some(1));
    assert_eq!(monitor_holding(logical(-1000.0, 100.0), unit, &desktop), Some(2));
    assert_eq!(monitor_holding(logical(1000.0, 1500.0), unit, &desktop), None);

    // The order decides between the monitors that hold it.
    let [first, second, third] = desktop;
    let reordered = [second, first, third];
    assert_eq!(monitor_holding(logical(1000.0, 500.0), unit, &reordered), Some(0));
    assert_eq!(monitor_holding(logical(700.0, 700.0), unit, &reordered), Some(1));
    assert!(first.holds(logical(1000.0, 500.0), unit));
    assert!(second.holds(logical(1000.0, 500.0), unit));
    assert!(!third.holds(logical(1000.0, 500.0), unit));

    // A position held where it rounds to: (1535.7, 100) at scale 1.25 is (1919.625, 125), the
    // whole pixel (1920, 125), on the second of two 1920-pixel monitors at that scale.
    let edge = [area(0.0, 0.0, 1920.0, 1080.0, 1.25), area(1920.0, 0.0, 1920.0, 1080.0, 1.25)];
    assert_eq!(monitor_holding(logical(1535.7, 100.0), unit, &edge), Some(1));
    // And on the other side of the origin: (-0.2, 100) at 1.25 is (-0.25, 125), the pixel (0, 125),
    // on the monitor right of a 1920-pixel one at x = -1920.
    let edge = [area(0.0, 0.0, 1920.0, 1080.0, 1.25), area(-1920.0, 0.0, 1920.0, 1080.0, 1.25)];
    assert_eq!(monitor_holding(logical(-0.2, 100.0), unit, &edge), Some(0));
}

/// **A physical position on a desktop laid out in points is held by each monitor it lands on at
/// that monitor's own scale factor**: a 1440x900-point monitor at scale 2 and a 1200x1920-point
/// one at scale 1 to its right. (2000, 600) lands on the first at scale 2, (1000, 300), and on the
/// second at scale 1; (2000, 1900) only on the second; (2000, 2000) on none. A logical position is
/// held by the one rectangle that contains it. Plant: every monitor tested at the scale factor of
/// the monitor listed first (red: (2000, 1900) read as no monitor's, the second tested at
/// (1000, 950)).
#[test]
fn a_physical_position_on_a_desktop_in_points_is_held_at_each_monitor_s_own_scale() {
    let desktop = [area(0.0, 0.0, 1440.0, 900.0, 2.0), area(1440.0, 0.0, 1200.0, 1920.0, 1.0)];
    let unit = DesktopUnit::Logical;
    assert_eq!(monitor_holding(physical(2000, 600), unit, &desktop), Some(0));
    assert_eq!(monitor_holding(physical(2000, 1900), unit, &desktop), Some(1));
    assert_eq!(monitor_holding(physical(2000, 600), unit, &[desktop[1], desktop[0]]), Some(0));
    assert_eq!(monitor_holding(physical(2000, 2000), unit, &desktop), None);
    assert_eq!(monitor_holding(logical(1500.0, 100.0), unit, &desktop), Some(1));
    assert_eq!(monitor_holding(logical(1439.0, 899.0), unit, &desktop), Some(0));
    assert_eq!(monitor_holding(logical(1440.0, 899.0), unit, &desktop), Some(1));
}
