//! Unit tests for widening the serials of the events, which run without an X server.

use super::*;

const LOW_32_BITS: u64 = u32::MAX as u64;

#[test]
fn a_64_bit_serial_is_the_whole_sequence_number() {
    for reference in [0, 100, 1 << 32, u64::MAX] {
        for serial in [0, 99, 101, (1 << 32) + 5, 1 << 63, u64::MAX] {
            assert_eq!(widen_sequence(serial, 64, reference), serial);
        }
    }
}

#[test]
fn a_32_bit_serial_is_widened_to_the_sequence_number_nearest_the_reference() {
    let reference = (3 << 32) + 1000;

    // Later than the reference, or earlier, as when an event left queued is pulled after a later
    // one.
    assert_eq!(widen_sequence(1500, 32, reference), (3 << 32) + 1500);
    assert_eq!(widen_sequence(1000, 32, reference), reference);
    assert_eq!(widen_sequence(500, 32, reference), (3 << 32) + 500);
    // Up to 2^31 requests away.
    let latest = reference + (1 << 31) - 1;
    assert_eq!(widen_sequence(latest & LOW_32_BITS, 32, reference), latest);
    let earliest = reference - (1 << 31);
    assert_eq!(widen_sequence(earliest & LOW_32_BITS, 32, reference), earliest);
}

#[test]
fn a_32_bit_serial_is_widened_across_its_wraparound() {
    // Generated just after the serial wrapped, the reference just before.
    assert_eq!(widen_sequence(7, 32, (1 << 32) - 3), (1 << 32) + 7);
    // Generated just before, the reference just after.
    assert_eq!(widen_sequence(LOW_32_BITS - 2, 32, (1 << 32) + 7), (1 << 32) - 3);
}

#[test]
fn a_32_bit_serial_is_never_widened_below_zero() {
    assert_eq!(widen_sequence(LOW_32_BITS, 32, 0), LOW_32_BITS);
    assert_eq!(widen_sequence(LOW_32_BITS - 2, 32, 7), LOW_32_BITS - 2);
}

#[test]
fn a_32_bit_serial_long_after_a_window_creation_is_placed_after_it() {
    // A window created by the request `created`, and its `DestroyNotify`, generated more than 2^33
    // requests later, with events every 2^30 requests in between. Compared with wrapping, its low
    // 32 bits alone would place it before the window's creation.
    let created = (1 << 32) - 5;
    let destroyed = created + (1 << 33) + (1 << 31) + 3;
    assert!(((destroyed as u32).wrapping_sub(created as u32) as i32) < 0);

    let mut reference = created - 1;
    for sequence in (created..destroyed).step_by(1 << 30) {
        reference = reference.max(widen_sequence(sequence & LOW_32_BITS, 32, reference));
        assert_eq!(reference, sequence);
    }

    let sequence = widen_sequence(destroyed & LOW_32_BITS, 32, reference);
    assert_eq!(sequence, destroyed);
    assert!(sequence >= created);
}

#[test]
fn a_32_bit_serial_generated_before_a_window_creation_is_placed_before_it() {
    // A `DestroyNotify` about an earlier window that had the XID, generated before the window
    // registered under it was created, just before the serial wrapped, and pulled after events
    // generated later.
    let created = (1 << 32) + 5;
    let earlier = (1 << 32) - 10;
    let reference = created + 40;

    let sequence = widen_sequence(earlier & LOW_32_BITS, 32, reference);
    assert_eq!(sequence, earlier);
    assert!(sequence < created);
}

#[test]
fn an_xlib_serial_is_widened_in_its_own_width() {
    let reference = (1 << 32) + 100;

    // Xlib's serial on this target, all of the sequence number or its low 32 bits.
    let serial = (reference + 1) as c_ulong;
    assert_eq!(widen_serial(serial, reference), reference + 1);
}
