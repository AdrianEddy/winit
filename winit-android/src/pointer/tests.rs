use super::*;

/// The events that follow at once, one line for each, then those of a pause.
fn run(steps: &[(MotionAction, Sample)]) -> Vec<String> {
    let mut pointers = Pointers::default();
    let mut lines = Vec::new();
    let now = Instant::now();
    for (action, sample) in steps {
        pointers.handle(*action, sample, now, &mut |event| lines.push(line(&event)));
    }
    pointers.leave_overdue(now + LEAVE_DELAY, &mut |event| lines.push(line(&event)));
    assert_eq!(pointers.deadline(), None);
    lines
}

fn line(event: &WindowEvent) -> String {
    let kind = |kind: &PointerKind| match kind {
        PointerKind::Touch(finger) => format!("finger {}", finger.into_raw()),
        PointerKind::TabletTool(tool) => format!("{tool:?}"),
        kind => format!("{kind:?}"),
    };
    let (device, line) = match event {
        WindowEvent::PointerEntered { kind: it, device_id, .. } => {
            (device_id, format!("enter {}", kind(it)))
        },
        WindowEvent::PointerLeft { kind: it, device_id, .. } => {
            (device_id, format!("leave {}", kind(it)))
        },
        WindowEvent::PointerMoved { source, device_id, .. } => {
            (device_id, format!("move {}", kind(&source.clone().into())))
        },
        WindowEvent::PointerButton { state, button, device_id, .. } => {
            let button = match button {
                ButtonSource::Mouse(button) => format!("{button:?}"),
                ButtonSource::Touch { finger_id, .. } => format!("finger {}", finger_id.into_raw()),
                ButtonSource::TabletTool { kind, button, .. } => format!("{kind:?} {button:?}"),
                other => format!("{other:?}"),
            };
            (device_id, format!("{state:?} {button}"))
        },
        WindowEvent::MouseWheel { delta, device_id, .. } => (device_id, format!("{delta:?}")),
        other => panic!("not a pointer event: {other:?}"),
    };
    match device.map(DeviceId::into_raw) {
        Some(DEVICE) => line,
        device => format!("{line} of {device:?}"),
    }
}

const DEVICE: i64 = 4;

fn sample(source: Source, tool: ToolType) -> Sample {
    Sample {
        device: DEVICE as i32,
        pointer: 0,
        source,
        tool,
        buttons: ButtonState(0),
        position: PhysicalPosition::new(10., 20.),
        pressure: 0.,
        tilt: 0.,
        orientation: 0.,
        scroll: (0., 0.),
        canceled: false,
    }
}

fn mouse(buttons: u32) -> Sample {
    Sample { buttons: ButtonState(buttons), ..sample(Source::Mouse, ToolType::Mouse) }
}

fn touchpad(buttons: u32) -> Sample {
    Sample { buttons: ButtonState(buttons), ..sample(Source::Mouse, ToolType::Finger) }
}

fn pen(buttons: u32) -> Sample {
    Sample { buttons: ButtonState(buttons), ..sample(Source::Stylus, ToolType::Stylus) }
}

fn finger(pointer: i32) -> Sample {
    Sample { pointer, ..sample(Source::Touchscreen, ToolType::Finger) }
}

#[test]
fn a_click_presses_once_and_never_leaves() {
    for (whose, sample) in [("mouse", mouse as fn(u32) -> Sample), ("touchpad", touchpad)] {
        let lines = run(&[
            (MotionAction::HoverEnter, sample(0)),
            (MotionAction::HoverMove, sample(0)),
            // Android ends the hovering ahead of the press.
            (MotionAction::HoverExit, sample(0)),
            (MotionAction::Down, sample(PRIMARY)),
            (MotionAction::ButtonPress, sample(PRIMARY)),
            (MotionAction::Move, sample(PRIMARY)),
            (MotionAction::ButtonRelease, sample(0)),
            (MotionAction::Up, sample(0)),
            (MotionAction::HoverEnter, sample(0)),
        ]);
        let expected = [
            "enter Mouse",
            "move Mouse",
            "Pressed Left",
            "move Mouse",
            "Released Left",
            "move Mouse",
        ];
        assert_eq!(lines, expected, "{whose}");
    }
}

#[test]
fn every_mouse_button_is_reported_when_it_changes() {
    let lines = run(&[
        (MotionAction::Down, mouse(SECONDARY)),
        (MotionAction::ButtonPress, mouse(SECONDARY)),
        // A button's change may come with a move.
        (MotionAction::Move, mouse(SECONDARY | TERTIARY)),
        (MotionAction::ButtonPress, mouse(SECONDARY | TERTIARY)),
        (MotionAction::ButtonRelease, mouse(TERTIARY)),
        (MotionAction::ButtonRelease, mouse(0)),
        (MotionAction::Up, mouse(0)),
        (MotionAction::HoverMove, mouse(BACK)),
        (MotionAction::HoverMove, mouse(FORWARD)),
        (MotionAction::HoverExit, mouse(FORWARD)),
    ]);
    assert_eq!(lines, [
        "enter Mouse",
        "Pressed Right",
        "move Mouse",
        "Pressed Middle",
        "Released Right",
        "Released Middle",
        "move Mouse",
        "Pressed Back",
        "move Mouse",
        "Released Back",
        "Pressed Forward",
        "Released Forward",
        "leave Mouse",
    ]);
}

/// Android names a second button in an event of its own, ahead of the move that holds it too.
#[test]
fn a_button_is_reported_where_android_names_it() {
    let lines = run(&[
        (MotionAction::Down, mouse(PRIMARY)),
        (MotionAction::ButtonPress, mouse(PRIMARY | SECONDARY)),
        (MotionAction::Move, mouse(PRIMARY | SECONDARY)),
        (MotionAction::ButtonRelease, mouse(PRIMARY)),
        (MotionAction::Move, mouse(PRIMARY)),
        (MotionAction::Cancel, mouse(PRIMARY)),
    ]);
    assert_eq!(lines, [
        "enter Mouse",
        "Pressed Left",
        "Pressed Right",
        "move Mouse",
        "Released Right",
        "move Mouse",
        "leave Mouse",
    ]);
}

#[test]
fn two_buttons_that_change_at_once_change_once() {
    let lines = run(&[
        (MotionAction::Down, mouse(PRIMARY | SECONDARY)),
        (MotionAction::ButtonPress, mouse(PRIMARY)),
        (MotionAction::ButtonPress, mouse(PRIMARY | SECONDARY)),
        (MotionAction::ButtonRelease, mouse(SECONDARY)),
        (MotionAction::ButtonRelease, mouse(0)),
        (MotionAction::Up, mouse(0)),
        (MotionAction::HoverMove, mouse(0)),
    ]);
    assert_eq!(lines, [
        "enter Mouse",
        "Pressed Left",
        "Pressed Right",
        "Released Left",
        "Released Right",
        "move Mouse",
    ]);
}

#[test]
fn a_click_without_a_button_is_the_primary_ones() {
    let lines = run(&[
        (MotionAction::Down, mouse(0)),
        (MotionAction::Move, mouse(0)),
        (MotionAction::Up, mouse(0)),
    ]);
    let expected = ["enter Mouse", "Pressed Left", "move Mouse", "Released Left", "leave Mouse"];
    assert_eq!(lines, expected, "and nothing hovers after it");
}

#[test]
fn a_canceled_press_leaves_without_a_release() {
    let steps = [(MotionAction::Down, mouse(PRIMARY)), (MotionAction::Cancel, mouse(PRIMARY))];
    assert_eq!(run(&steps), ["enter Mouse", "Pressed Left", "leave Mouse"]);
    let steps = [(MotionAction::Down, pen(0)), (MotionAction::Cancel, pen(0))];
    assert_eq!(run(&steps), ["enter Pen", "Pressed Pen Contact", "leave Pen"]);
}

/// The system takes every finger at once, and names one.
#[test]
fn a_canceled_gesture_ends_for_every_finger() {
    let lines = run(&[
        (MotionAction::Down, finger(0)),
        (MotionAction::PointerDown, finger(1)),
        (MotionAction::Cancel, finger(1)),
    ]);
    assert_eq!(lines, [
        "enter finger 0",
        "Pressed finger 0",
        "enter finger 1",
        "Pressed finger 1",
        "leave finger 0",
        "leave finger 1",
    ]);
}

#[test]
fn a_window_that_goes_takes_its_pointers_along() {
    let mut pointers = Pointers::default();
    let mut lines = Vec::new();
    let now = Instant::now();
    let hovering = Sample { device: 5, ..pen(STYLUS_PRIMARY) };
    for (action, sample) in [
        (MotionAction::Down, &finger(0)),
        (MotionAction::HoverEnter, &hovering),
        (MotionAction::HoverExit, &hovering),
    ] {
        pointers.handle(action, sample, now, &mut |_| {});
    }
    pointers.leave_all(&mut |event| lines.push(line(&event)));
    assert_eq!(lines, [
        "leave finger 0",
        "Released Pen Barrel of Some(5)",
        "leave Pen of Some(5)"
    ]);
    assert_eq!(pointers.deadline(), None);

    // The rest of the gesture is nobody's; a new one starts from nothing.
    lines.clear();
    for (action, sample) in [
        (MotionAction::Move, &finger(0)),
        (MotionAction::Up, &finger(0)),
        (MotionAction::HoverEnter, &hovering),
    ] {
        pointers.handle(action, sample, now, &mut |event| lines.push(line(&event)));
    }
    assert_eq!(lines, ["enter Pen of Some(5)", "Pressed Pen Barrel of Some(5)"]);
}

#[test]
fn a_pointer_leaves_where_it_was() {
    let at = |x: f64, sample: Sample| Sample { position: PhysicalPosition::new(x, 0.), ..sample };
    let mut pointers = Pointers::default();
    let mut left = Vec::new();
    for (action, sample) in [
        (MotionAction::Down, at(1., finger(0))),
        (MotionAction::Move, at(2., finger(0))),
        // Its end was dropped, and the next gesture begins elsewhere.
        (MotionAction::Down, at(9., finger(0))),
        (MotionAction::Up, at(9., finger(0))),
        (MotionAction::HoverEnter, at(3., pen(0))),
        (MotionAction::HoverMove, at(8., Sample { tool: ToolType::Eraser, ..pen(0) })),
    ] {
        pointers.handle(action, &sample, Instant::now(), &mut |event| {
            if let WindowEvent::PointerLeft { position, .. } = event {
                left.push(position.expect("a place").x);
            }
        });
    }
    assert_eq!(left, [2., 9., 3.]);
}

#[test]
fn the_wheel_moves_the_content_as_winit_has_it() {
    // Up and to the right on the wheel: the content goes down and to the left.
    let wheel = Sample { scroll: (1., 0.5), ..mouse(0) };
    let steps = [(MotionAction::HoverEnter, mouse(0)), (MotionAction::Scroll, wheel)];
    assert_eq!(run(&steps), ["enter Mouse", "LineDelta(-1.0, 0.5)"]);
}

#[test]
fn a_touchpads_scroll_and_pinch_are_fingers() {
    let second = Sample { pointer: 1, ..touchpad(0) };
    let lines = run(&[
        (MotionAction::HoverEnter, touchpad(0)),
        (MotionAction::HoverExit, touchpad(0)),
        (MotionAction::Down, touchpad(0)),
        (MotionAction::PointerDown, second),
        (MotionAction::Move, touchpad(0)),
        (MotionAction::Move, second),
        (MotionAction::PointerUp, second),
        (MotionAction::Up, touchpad(0)),
        (MotionAction::HoverEnter, touchpad(0)),
    ]);
    assert_eq!(lines, [
        "enter Mouse",
        "leave Mouse",
        "enter finger 0",
        "Pressed finger 0",
        "enter finger 1",
        "Pressed finger 1",
        "move finger 0",
        "move finger 1",
        "Released finger 1",
        "leave finger 1",
        "Released finger 0",
        "leave finger 0",
        "enter Mouse",
    ]);
}

#[test]
fn a_pen_hovers_touches_and_hovers_again() {
    let lines = run(&[
        (MotionAction::HoverEnter, pen(0)),
        (MotionAction::HoverMove, pen(0)),
        (MotionAction::HoverExit, pen(0)),
        (MotionAction::Down, pen(0)),
        (MotionAction::Move, pen(0)),
        (MotionAction::Up, pen(0)),
        (MotionAction::HoverEnter, pen(0)),
        (MotionAction::HoverExit, pen(0)),
    ]);
    assert_eq!(lines, [
        "enter Pen",
        "move Pen",
        "Pressed Pen Contact",
        "move Pen",
        "Released Pen Contact",
        "move Pen",
        "leave Pen",
    ]);
}

#[test]
fn a_pen_that_cannot_hover_leaves_after_the_lift() {
    let steps = [(MotionAction::Down, pen(0)), (MotionAction::Up, pen(0))];
    let expected = ["enter Pen", "Pressed Pen Contact", "Released Pen Contact", "leave Pen"];
    assert_eq!(run(&steps), expected);
}

#[test]
fn a_pointer_leaves_when_nothing_is_heard_of_it() {
    let mut pointers = Pointers::default();
    let mut lines = Vec::new();
    let now = Instant::now();
    pointers.handle(MotionAction::HoverEnter, &pen(0), now, &mut |event| lines.push(line(&event)));
    assert_eq!(pointers.deadline(), None);
    pointers.handle(MotionAction::HoverExit, &pen(0), now, &mut |event| lines.push(line(&event)));
    let deadline = pointers.deadline().expect("it is about to leave");
    pointers.leave_overdue(deadline - Duration::from_millis(1), &mut |event| panic!("{event:?}"));
    pointers.leave_overdue(deadline, &mut |event| lines.push(line(&event)));
    assert_eq!(lines, ["enter Pen", "leave Pen"]);
}

#[test]
fn a_pens_side_button_is_one_button_under_both_its_names() {
    for (names, button) in
        [([STYLUS_PRIMARY, SECONDARY], "Barrel"), ([STYLUS_SECONDARY, TERTIARY], "Other(1)")]
    {
        let lines = run(&[
            (MotionAction::HoverEnter, pen(names[0])),
            (MotionAction::HoverMove, pen(names[0] | names[1])),
            (MotionAction::HoverMove, pen(names[1])),
            (MotionAction::HoverMove, pen(0)),
        ]);
        assert_eq!(lines, [
            "enter Pen",
            format!("Pressed Pen {button}").as_str(),
            "move Pen",
            "move Pen",
            "move Pen",
            format!("Released Pen {button}").as_str(),
        ]);
    }
}

#[test]
fn a_side_button_held_across_a_stroke_stays_pressed() {
    let lines = run(&[
        (MotionAction::HoverEnter, pen(0)),
        (MotionAction::HoverMove, pen(STYLUS_PRIMARY)),
        (MotionAction::HoverExit, pen(STYLUS_PRIMARY)),
        (MotionAction::Down, pen(STYLUS_PRIMARY)),
        (MotionAction::Up, pen(STYLUS_PRIMARY)),
        (MotionAction::HoverEnter, pen(STYLUS_PRIMARY)),
        (MotionAction::HoverMove, pen(0)),
    ]);
    assert_eq!(lines, [
        "enter Pen",
        "move Pen",
        "Pressed Pen Barrel",
        "Pressed Pen Contact",
        "Released Pen Contact",
        "move Pen",
        "move Pen",
        "Released Pen Barrel",
    ]);
}

#[test]
fn a_pen_turned_over_is_an_eraser() {
    let eraser = Sample { tool: ToolType::Eraser, ..pen(0) };
    let steps = [(MotionAction::HoverEnter, pen(0)), (MotionAction::HoverMove, eraser)];
    assert_eq!(run(&steps), ["enter Pen", "leave Pen", "enter Eraser"]);
}

#[test]
fn a_palm_is_no_pointer_and_a_finger_that_becomes_one_is_canceled() {
    let palm = Sample { tool: ToolType::Palm, ..finger(0) };
    let steps =
        [(MotionAction::Down, palm), (MotionAction::Move, palm), (MotionAction::Up, palm)];
    assert_eq!(run(&steps), [""; 0]);

    let lifted = Sample { canceled: true, pointer: 1, ..palm };
    let steps = [
        (MotionAction::Down, finger(0)),
        (MotionAction::PointerDown, finger(1)),
        (MotionAction::PointerUp, lifted),
        (MotionAction::Up, finger(0)),
    ];
    assert_eq!(run(&steps), [
        "enter finger 0",
        "Pressed finger 0",
        "enter finger 1",
        "Pressed finger 1",
        "leave finger 1",
        "Released finger 0",
        "leave finger 0",
    ]);
}

#[test]
fn a_gesture_whose_end_was_dropped_ends_at_the_next_one() {
    let steps = [
        (MotionAction::Down, finger(0)),
        (MotionAction::PointerDown, finger(1)),
        (MotionAction::Down, finger(0)),
    ];
    assert_eq!(run(&steps), [
        "enter finger 0",
        "Pressed finger 0",
        "enter finger 1",
        "Pressed finger 1",
        "leave finger 0",
        "leave finger 1",
        "enter finger 0",
        "Pressed finger 0",
    ]);
}

#[test]
fn the_first_finger_alone_is_primary() {
    let mut pointers = Pointers::default();
    let mut primaries = Vec::new();
    for (action, sample) in [
        (MotionAction::Down, finger(0)),
        (MotionAction::PointerDown, finger(1)),
        (MotionAction::PointerUp, finger(0)),
        (MotionAction::Up, finger(1)),
    ] {
        pointers.handle(action, &sample, Instant::now(), &mut |event| {
            if let WindowEvent::PointerButton { primary, .. } = event {
                primaries.push((sample.pointer, primary));
            }
        });
    }
    assert_eq!(primaries, [(0, true), (1, false), (0, true), (1, false)]);
}

#[test]
fn two_devices_are_two_pointers() {
    let touch = Sample { device: 9, ..finger(0) };
    let steps = [
        (MotionAction::HoverEnter, mouse(0)),
        (MotionAction::Down, touch),
        (MotionAction::HoverExit, mouse(0)),
        (MotionAction::Down, mouse(PRIMARY)),
        (MotionAction::Up, touch),
        (MotionAction::Move, mouse(PRIMARY)),
    ];
    assert_eq!(run(&steps), [
        "enter Mouse",
        "enter finger 0 of Some(9)",
        "Pressed finger 0 of Some(9)",
        "Pressed Left",
        "Released finger 0 of Some(9)",
        "leave finger 0 of Some(9)",
        "move Mouse",
    ]);
}

#[test]
fn a_pens_axes_are_winits() {
    let tilted = |orientation: f32| Sample {
        pressure: 1.5,
        tilt: std::f32::consts::FRAC_PI_4,
        orientation,
        ..pen(0)
    };
    let read = |orientation| {
        let data = data(&tilted(orientation));
        assert_eq!(data.force, Some(Force::Normalized(1.)), "above a normal touch");
        let tilt = data.tilt().unwrap();
        (tilt.x, tilt.y)
    };
    let right = std::f32::consts::FRAC_PI_2;
    // The tip points up: the pen leans towards the user, down the screen.
    assert_eq!(read(0.), (0, 45));
    assert_eq!(read(right), (-45, 0), "the tip points right, the pen leans left");
    assert_eq!(read(-right), (45, 0));
    assert_eq!(read(2. * right), (0, -45));
    assert_eq!(data(&pen(0)).angle, Some(TabletToolAngle { altitude: FRAC_PI_2, azimuth: 0. }));
}
