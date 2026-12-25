use std::time::Duration;

use KeyAction::{Down, Up};
use Keycode::*;

use super::*;

const TIME: EventTime = EventTime(Duration::from_millis(7));
const CAPS_LOCK: u32 = 0x10_0000;
const S: u32 = 0x1 | 0x40;
const L_CTRL: u32 = 0x1000 | 0x2000;
const R_CTRL: u32 = 0x1000 | 0x4000;
const L_ALT: u32 = ALT | LEFT_ALT;
const R_ALT: u32 = ALT | RIGHT_ALT;
const L_META: u32 = 0x1_0000 | 0x2_0000;

/// A layout as Android's key character maps write it: for each key the characters, each with the
/// modifiers it needs. `ALT` is either Alt, `R_ALT` the right one alone.
struct Layout(&'static [(Keycode, &'static [(u32, char)])]);

impl KeyMap for Layout {
    /// `KeyCharacterMap::matchesMetaState`: Ctrl, Alt and Meta have to be named by the character.
    fn character(&self, keycode: Keycode, meta: MetaState) -> KeyMapChar {
        let keys = GENERIC.0.iter().filter(|(key, _)| !self.0.iter().any(|(own, _)| own == key));
        let characters = self.0.iter().chain(keys).find(|(key, _)| *key == keycode);
        let found = characters.and_then(|(_, characters)| {
            characters.iter().rev().find(|(needed, _)| {
                let sides = if needed & R_ALT == ALT { L_ALT | R_ALT } else { *needed };
                meta.0 & needed == *needed && meta.0 & !sides & CTRL_ALT_META == 0
            })
        });
        match found {
            None => KeyMapChar::None,
            Some((_, '\u{300}')) => KeyMapChar::CombiningAccent('`'),
            Some((_, '\u{301}')) => KeyMapChar::CombiningAccent('´'),
            Some((_, character)) => KeyMapChar::Unicode(*character),
        }
    }

    fn combine(&self, accent: char, character: char) -> Option<char> {
        match (accent, character) {
            ('´', 'e') => Some('é'),
            ('´', 'α') => Some('ά'),
            (accent, character) => (character == ' ' || character == accent).then_some(accent),
        }
    }

    fn is_full(&self) -> bool {
        !std::ptr::eq(self.0, PHONE.0)
    }
}

/// What a keyboard has whose layout nobody has chosen: accents under either Alt.
const GENERIC: Layout = Layout(&[
    (V, &[(0, 'v'), (1, 'V'), (CAPS_LOCK, 'V'), (CAPS_LOCK | 1, 'v')]),
    (E, &[(0, 'e'), (1, 'E'), (ALT, '\u{301}')]),
    (Keycode1, &[(0, '1'), (1, '!')]),
    (Tab, &[(0, '\t')]),
    (Enter, &[(0, '\n')]),
    (Space, &[(0, ' ')]),
    (Numpad1, &[(NUM_LOCK, '1')]),
]);
const GERMAN: Layout = Layout(&[
    (Q, &[(0, 'q'), (1, 'Q'), (R_ALT, '@')]),
    (Equals, &[(0, '\u{301}'), (1, '\u{300}')]),
    (E, &[(0, 'e'), (1, 'E'), (R_ALT, '€')]),
]);
const RUSSIAN: Layout = Layout(&[(V, &[(0, 'м'), (1, 'М'), (R_ALT, 'v'), (R_ALT | 1, 'V')])]);
const GREEK: Layout = Layout(&[
    (A, &[(0, 'α'), (1, 'Α')]),
    (E, &[(0, 'ε'), (1, 'Ε'), (R_ALT, '€')]),
    (Semicolon, &[(0, '\u{301}'), (R_ALT, '΅')]),
]);
/// The keyboard of a phone: digits and signs are under Alt, and more under its other keys.
const PHONE: Layout = Layout(&[
    (Q, &[(0, 'q'), (1, 'Q'), (ALT, '1')]),
    (V, &[(0, 'v'), (SYM, '%'), (FUNCTION, '&')]),
]);
const SYM: u32 = 0x4;
const FUNCTION: u32 = 0x8;
/// US English, chosen: nothing is under Alt.
const US: Layout = Layout(&[(E, &[(0, 'e'), (1, 'E')])]);

/// US English without the generic map behind it, which would answer for what it leaves out.
struct UsOnly;
const US_ONLY: UsOnly = UsOnly;

impl KeyMap for UsOnly {
    fn character(&self, keycode: Keycode, meta: MetaState) -> KeyMapChar {
        match keycode {
            E => US.character(keycode, meta),
            _ => KeyMapChar::None,
        }
    }

    fn combine(&self, _: char, _: char) -> Option<char> {
        None
    }

    fn is_full(&self) -> bool {
        true
    }
}

/// The events that the keys give, one line for each.
fn run(layout: &dyn KeyMap, keys: &[(KeyAction, Keycode, u32)]) -> Vec<String> {
    let mut keyboard = Keyboard::default();
    let mut lines = Vec::new();
    for key in keys {
        press(&mut keyboard, layout, *key, &mut lines);
    }
    lines
}

fn press(
    keyboard: &mut Keyboard,
    layout: &dyn KeyMap,
    (action, keycode, meta): (KeyAction, Keycode, u32),
    lines: &mut Vec<String>,
) {
    let sample = sample(action, keycode, meta);
    keyboard.key(&sample, layout, &mut |event| lines.push(line(&event)));
}

fn sample(action: KeyAction, keycode: Keycode, meta: u32) -> Sample {
    let meta = MetaState(meta);
    Sample { time: TIME, device: 4, action, keycode, meta, repeat: false, canceled: false }
}

fn line(event: &WindowEvent) -> String {
    let name = |key: &Key| match key {
        Key::Named(named) => format!("{named:?}"),
        Key::Character(character) => format!("{character:?}"),
        Key::Dead(accent) => format!("dead {accent:?}"),
        other => format!("{other:?}"),
    };
    match event {
        WindowEvent::ModifiersChanged(modifiers) => held(modifiers),
        WindowEvent::KeyboardInput { event, .. } => {
            assert_eq!(event.text, event.text_with_all_modifiers);
            let state = if event.state == ElementState::Pressed { "" } else { "up " };
            let plain = match event.key_without_modifiers == event.logical_key {
                true => String::new(),
                false => format!(" over {}", name(&event.key_without_modifiers)),
            };
            let text = event.text.as_ref().map(|text| format!(" types {text:?}"));
            format!("{state}{}{plain}{}", name(&event.logical_key), text.unwrap_or_default())
        },
        other => panic!("not a keyboard's event: {other:?}"),
    }
}

fn held(modifiers: &Modifiers) -> String {
    use winit_core::keyboard::ModifiersKeyState::Pressed;
    let sides = [
        ("left Shift", modifiers.lshift_state()),
        ("right Shift", modifiers.rshift_state()),
        ("left Ctrl", modifiers.lcontrol_state()),
        ("right Ctrl", modifiers.rcontrol_state()),
        ("left Alt", modifiers.lalt_state()),
        ("right Alt", modifiers.ralt_state()),
        ("left Meta", modifiers.lsuper_state()),
        ("right Meta", modifiers.rsuper_state()),
    ];
    let state = modifiers.state();
    let sides: Vec<_> =
        sides.iter().filter(|(_, side)| *side == Pressed).map(|(name, _)| *name).collect();
    let states = [
        (state.shift_key(), "Shift"),
        (state.control_key(), "Ctrl"),
        (state.alt_key(), "Alt"),
        (state.meta_key(), "Meta"),
    ];
    let states: Vec<_> = states.iter().filter(|(on, _)| *on).map(|(_, name)| *name).collect();
    format!("[{}] by {}", states.join("+"), sides.join(", "))
}

/// The last line of a press: its modifiers were told before.
fn one(layout: &Layout, keycode: Keycode, meta: u32) -> String {
    let lines = run(layout, &[(Down, keycode, meta)]);
    assert_eq!(lines.len(), 1 + usize::from(meta & !(CAPS_LOCK | NUM_LOCK) != 0), "{lines:?}");
    match lines.as_slice() {
        [held, key] => format!("{} {key}", held.split(" by").next().unwrap()),
        lines => lines[0].clone(),
    }
}

#[test]
fn a_shortcut_is_told_with_its_modifier_and_types_nothing() {
    assert_eq!(
        run(&GENERIC, &[
            (Down, CtrlLeft, L_CTRL),
            (Down, V, L_CTRL),
            (Up, V, L_CTRL),
            (Up, CtrlLeft, 0)
        ]),
        ["[Ctrl] by left Ctrl", "Control", "\"v\"", "up \"v\"", "[] by ", "up Control",]
    );
}

#[test]
fn each_modifier_on_each_kind_of_key() {
    for (keycode, meta, expected) in [
        (V, 0, r#""v" types "v""#),
        (V, S, r#"[Shift] "V" over "v" types "V""#),
        (V, CAPS_LOCK, r#""V" over "v" types "V""#),
        (V, L_CTRL, r#"[Ctrl] "v""#),
        (V, R_CTRL, r#"[Ctrl] "v""#),
        (V, L_CTRL | S, r#"[Shift+Ctrl] "V" over "v""#),
        (V, L_ALT, r#"[Alt] "v""#),
        (V, L_META, r#"[Meta] "v""#),
        (V, L_CTRL | L_ALT, r#"[Ctrl+Alt] "v""#),
        (Keycode1, S, r#"[Shift] "!" over "1" types "!""#),
        (Tab, 0, r#"Tab types "\t""#),
        (Tab, S, r#"[Shift] Tab types "\t""#),
        (Tab, L_CTRL, "[Ctrl] Tab"),
        (Enter, 0, r#"Enter types "\r""#),
        (Enter, L_CTRL, "[Ctrl] Enter"),
        (Space, 0, r#"" " types " ""#),
        (Space, L_CTRL, r#"[Ctrl] " ""#),
        (DpadLeft, 0, "ArrowLeft"),
        (DpadLeft, S, "[Shift] ArrowLeft"),
        (DpadLeft, L_CTRL | S, "[Shift+Ctrl] ArrowLeft"),
        (Del, L_CTRL, "[Ctrl] Backspace"),
        (Numpad1, NUM_LOCK, r#""1" types "1""#),
        (Numpad1, 0, "End"),
        (Numpad1, L_CTRL, "[Ctrl] End"),
    ] {
        assert_eq!(one(&GENERIC, keycode, meta), expected, "{keycode:?} with {meta:#x}");
    }
}

/// A map that knows nothing of the key, or no map at all, leaves its US name.
#[test]
fn a_key_outside_the_map_keeps_its_name() {
    assert_eq!(one(&GENERIC, Slash, 0), r#""/" types "/""#);
    assert_eq!(one(&GENERIC, Slash, L_CTRL), r#"[Ctrl] "/""#);
    assert_eq!(one(&GENERIC, F5, L_CTRL), "[Ctrl] F5");
}

#[test]
fn a_shortcut_is_named_by_the_layout() {
    assert_eq!(one(&RUSSIAN, V, L_CTRL), r#"[Ctrl] "м""#);
    assert_eq!(one(&RUSSIAN, V, L_CTRL | S), r#"[Shift+Ctrl] "М" over "м""#);
}

/// Right Alt chooses a character on this layout, so it is AltGr: no modifier of a shortcut.
#[test]
fn right_alt_types_where_the_layout_has_something_under_it() {
    assert_eq!(
        run(&GERMAN, &[
            (Down, AltRight, R_ALT),
            (Down, Q, R_ALT),
            (Up, Q, R_ALT),
            (Up, AltRight, 0)
        ]),
        [
            "[] by right Alt",
            "AltGraph",
            r#""@" over "q" types "@""#,
            r#"up "@" over "q""#,
            "[] by ",
            "up AltGraph",
        ]
    );
    // It was down before the window had the focus.
    assert_eq!(run(&GERMAN, &[(Down, Q, R_ALT)]), ["[] by right Alt", r#""@" over "q" types "@""#]);
    assert_eq!(one(&GERMAN, Q, L_CTRL | R_ALT), r#"[Ctrl] "@" over "q""#);
    assert_eq!(one(&GERMAN, Q, L_ALT | R_ALT), r#"[Alt] "@" over "q""#);
    // Nothing is under it on this key.
    assert_eq!(one(&GERMAN, V, R_ALT), r#"[] "v" types "v""#);
    assert_eq!(one(&GERMAN, V, R_ALT | S), r#"[Shift] "V" over "v" types "V""#);
    assert_eq!(one(&GERMAN, DpadLeft, R_ALT), "[] ArrowLeft");
    assert_eq!(one(&RUSSIAN, V, R_ALT), r#"[] "v" over "м" types "v""#);
    // Left Alt is Alt, though the generic map has an accent under both.
    assert_eq!(one(&GENERIC, E, L_ALT), r#"[Alt] "e""#);
    assert_eq!(one(&GENERIC, E, R_ALT), r#"[] dead Some('´') over "e""#);
}

#[test]
fn right_alt_is_alt_where_nothing_is_under_it() {
    let mut keyboard = Keyboard::default();
    let mut lines = Vec::new();
    for (action, keycode, meta) in [(Down, AltRight, R_ALT), (Down, E, R_ALT)] {
        let sample = sample(action, keycode, meta);
        keyboard.key(&sample, &US_ONLY, &mut |event| lines.push(line(&event)));
    }
    assert_eq!(lines, ["[Alt] by right Alt", "Alt", r#""e""#]);
}

/// Two keyboards, or a layout chosen between two presses of right Alt.
#[test]
fn right_alt_is_asked_for_each_keyboard_and_press() {
    let mut keyboard = Keyboard::default();
    let mut lines = Vec::new();
    let mut key = |layout: &dyn KeyMap, device, action, keycode, meta| {
        let sample = Sample { device, ..sample(action, keycode, meta) };
        lines.clear();
        keyboard.key(&sample, layout, &mut |event| lines.push(line(&event)));
        lines.join("; ")
    };
    struct Nothing;
    impl KeyMap for Nothing {
        fn character(&self, _: Keycode, _: MetaState) -> KeyMapChar {
            KeyMapChar::None
        }

        fn combine(&self, _: char, _: char) -> Option<char> {
            None
        }

        fn is_full(&self) -> bool {
            true
        }
    }
    assert_eq!(key(&Nothing, 5, Down, Q, R_ALT), r#"[Alt] by right Alt; "q""#);
    assert_eq!(key(&GERMAN, 4, Down, Q, R_ALT), r#"[] by right Alt; "@" over "q" types "@""#);
    assert_eq!(key(&Nothing, 5, Down, Q, R_ALT), r#"[Alt] by right Alt; "q""#);
    assert_eq!(key(&GERMAN, 4, Down, Q, R_ALT), r#"[] by right Alt; "@" over "q" types "@""#);
    assert_eq!(key(&GERMAN, 4, Up, AltRight, 0), "[] by ; up AltGraph");
    assert_eq!(key(&Nothing, 4, Down, AltRight, R_ALT), "[Alt] by right Alt; Alt");
}

/// On a phone's keyboard either Alt chooses a character, and Sym and Fn do on any.
#[test]
fn a_phones_alt_types() {
    for alt in [L_ALT, R_ALT, L_ALT | R_ALT, ALT] {
        let line = run(&PHONE, &[(Down, Q, alt)]).pop().unwrap();
        assert_eq!(line, r#""1" over "q" types "1""#, "{alt:#x}");
    }
    assert_eq!(run(&PHONE, &[(Down, AltLeft, L_ALT), (Up, AltLeft, 0)]), [
        "[] by left Alt",
        "AltGraph",
        "[] by ",
        "up AltGraph"
    ]);
    assert_eq!(run(&PHONE, &[(Down, V, SYM), (Down, V, FUNCTION)]), [
        r#""%" over "v" types "%""#,
        r#""&" over "v" types "&""#
    ]);
}

/// The key that is pressed between a dead key and its character.
#[test]
fn a_dead_key_waits_for_its_character_and_for_nothing_else() {
    let accent = r#"dead Some('´') over "´""#;
    let then = |between: &[(KeyAction, Keycode, u32)], (keycode, meta): (Keycode, u32)| {
        let mut keys = vec![(Down, Equals, 0), (Up, Equals, 0)];
        keys.extend_from_slice(between);
        keys.push((Down, keycode, meta));
        let mut lines = run(&GERMAN, &keys);
        assert_eq!(lines[0], accent);
        lines.pop().unwrap()
    };
    let (composed, plain) = (r#""é" over "e" types "é""#, r#""e" types "e""#);
    assert_eq!(then(&[], (E, 0)), composed);
    assert_eq!(then(&[], (Space, 0)), r#""´" over " " types "´""#);
    assert_eq!(then(&[], (Equals, 0)), r#""´" types "´""#, "twice");
    assert_eq!(then(&[(Down, Equals, 0)], (E, 0)), plain, "twice, and it is used up");
    assert_eq!(
        then(&[(Down, Equals, S)], (Space, 0)),
        r#""`" over " " types "`""#,
        "another accent"
    );

    for (keycode, meta) in [
        (ShiftLeft, S),
        (CtrlRight, R_CTRL),
        (AltRight, R_ALT),
        (MetaLeft, L_META),
        (CapsLock, CAPS_LOCK),
        (NumLock, NUM_LOCK),
        (Function, FUNCTION),
    ] {
        assert_eq!(
            then(&[(Down, keycode, meta), (Up, keycode, 0)], (E, 0)),
            composed,
            "{keycode:?}"
        );
    }
    for keycode in [Enter, Tab, Del, DpadLeft, Escape, PageUp, F5, V] {
        assert_eq!(then(&[(Down, keycode, 0)], (E, 0)), plain, "{keycode:?}");
    }
    assert_eq!(then(&[(Down, V, L_CTRL), (Up, V, L_CTRL)], (E, 0)), plain, "a shortcut");
    // On another layout, whose sign of its own under AltGr is a character.
    assert_eq!(run(&GREEK, &[(Down, Semicolon, 0), (Down, A, 0), (Down, Semicolon, R_ALT)]), [
        accent,
        r#""ά" over "α" types "ά""#,
        "[] by right Alt",
        r#""΅" over "´" types "΅""#
    ]);
    assert_eq!(then(&[], (V, 0)), r#""v" types "v""#, "without such a character");
}

/// A key that is held repeats, and asks nothing again.
#[test]
fn a_held_key_repeats() {
    let mut keyboard = Keyboard::default();
    let mut told = Vec::new();
    for (layout, keycode, repeat) in
        [(&GERMAN, AltRight, false), (&US, AltRight, true), (&US, Q, false), (&GERMAN, Q, true)]
    {
        let sample = Sample { repeat, ..sample(Down, keycode, R_ALT) };
        keyboard.key(&sample, layout, &mut |event| match &event {
            WindowEvent::KeyboardInput { event: key, .. } => told.push((key.repeat, line(&event))),
            event => told.push((false, line(event))),
        });
    }
    let told: Vec<_> = told.iter().map(|(repeat, line)| (*repeat, line.as_str())).collect();
    assert_eq!(told, [
        (false, "[] by right Alt"),
        (false, "AltGraph"),
        (true, "AltGraph"),
        (false, r#""q" types "q""#),
        (true, r#""@" over "q" types "@""#),
    ]);
}

/// The focus went while Ctrl was down: Android takes the key back with the modifiers of its press,
/// before it tells of the focus or after, and doesn't tell when it goes up.
#[test]
fn the_focus_takes_the_modifiers_with_it() {
    let mut keyboard = Keyboard::default();
    let mut lines = Vec::new();
    press(&mut keyboard, &GENERIC, (Down, CtrlLeft, L_CTRL), &mut lines);
    press(&mut keyboard, &GENERIC, (Up, CtrlLeft, L_CTRL), &mut lines);
    assert_eq!(lines.len(), 3, "{lines:?}");
    keyboard.focus_lost(&mut |event| lines.push(line(&event)));
    keyboard.focus_lost(&mut |event| lines.push(line(&event)));
    assert_eq!(lines.len(), 4, "told as the focus goes, once: {lines:?}");
    press(&mut keyboard, &GENERIC, (Up, CtrlLeft, L_CTRL), &mut lines);
    press(&mut keyboard, &GENERIC, (Down, V, 0), &mut lines);
    // Pressed again elsewhere, and still down here.
    press(&mut keyboard, &GENERIC, (Down, V, R_CTRL), &mut lines);
    assert_eq!(lines, [
        "[Ctrl] by left Ctrl",
        "Control",
        "up Control",
        "[] by ",
        "up Control",
        r#""v" types "v""#,
        "[Ctrl] by right Ctrl",
        r#""v""#,
    ]);
}

/// Android takes a key back before it tells of the focus, or after. The user released neither.
#[test]
fn a_key_that_android_takes_back_is_synthetic() {
    let mut keyboard = Keyboard::default();
    let mut told = Vec::new();
    for (keycode, canceled_before) in [(V, true), (E, false)] {
        let mut key = |keyboard: &mut Keyboard, action, canceled| {
            let sample = Sample { canceled, ..sample(action, keycode, 0) };
            keyboard.key(&sample, &GENERIC, &mut |event| match &event {
                WindowEvent::KeyboardInput { is_synthetic, .. } => {
                    told.push((*is_synthetic, line(&event)))
                },
                other => panic!("no modifier is held: {other:?}"),
            });
        };
        key(&mut keyboard, Down, false);
        key(&mut keyboard, Up, false);
        key(&mut keyboard, Down, false);
        if canceled_before {
            key(&mut keyboard, Up, true);
        }
        keyboard.focus_lost(&mut |event| panic!("no modifier was held: {event:?}"));
        if !canceled_before {
            key(&mut keyboard, Up, true);
        }
    }
    let told: Vec<_> = told.iter().map(|(synthetic, line)| (*synthetic, line.as_str())).collect();
    assert_eq!(told, [
        (false, r#""v" types "v""#),
        (false, r#"up "v""#),
        (false, r#""v" types "v""#),
        (true, r#"up "v""#),
        (false, r#""e" types "e""#),
        (false, r#"up "e""#),
        (false, r#""e" types "e""#),
        (true, r#"up "e""#),
    ]);
}

/// What was waiting or known before the user went away isn't after it.
#[test]
fn the_focus_takes_the_accent_and_the_layout_with_it() {
    let mut keyboard = Keyboard::default();
    let mut lines = Vec::new();
    let away = |keyboard: &mut Keyboard, lines: &mut Vec<String>| {
        keyboard.focus_lost(&mut |event| lines.push(line(&event)));
    };
    press(&mut keyboard, &GERMAN, (Down, Equals, 0), &mut lines);
    away(&mut keyboard, &mut lines);
    press(&mut keyboard, &GERMAN, (Down, E, 0), &mut lines);
    assert_eq!(lines.pop().unwrap(), r#""e" types "e""#);

    // Right Alt is held as the user comes back from the settings, with another layout.
    press(&mut keyboard, &US_ONLY, (Down, Q, R_ALT), &mut lines);
    assert_eq!(lines.pop().unwrap(), r#""q""#);
    away(&mut keyboard, &mut lines);
    press(&mut keyboard, &US_ONLY, (Up, AltRight, R_ALT), &mut lines); // Taken back.
    press(&mut keyboard, &GERMAN, (Down, Q, R_ALT), &mut lines);
    assert_eq!(lines.pop().unwrap(), r#""@" over "q" types "@""#);
}

/// The keys that wait are handed over before the news of the focus.
#[test]
fn a_shortcut_right_after_the_user_comes_back() {
    let mut keyboard = Keyboard::default();
    let mut lines = Vec::new();
    keyboard.focus_lost(&mut |event| lines.push(line(&event)));
    press(&mut keyboard, &GENERIC, (Down, CtrlLeft, L_CTRL), &mut lines);
    press(&mut keyboard, &GENERIC, (Down, V, L_CTRL), &mut lines);
    assert_eq!(lines, ["[Ctrl] by left Ctrl", "Control", r#""v""#]);

    // A click with Ctrl brings the user back, and Ctrl goes up.
    keyboard.focus_lost(&mut |_| ());
    lines.clear();
    let (action, meta) = (MotionAction::Down, MetaState(L_CTRL));
    keyboard.motion(action, false, meta, &mut |event| lines.push(line(&event)));
    press(&mut keyboard, &GENERIC, (Up, CtrlLeft, 0), &mut lines);
    assert_eq!(lines, ["[Ctrl] by left Ctrl", "[] by ", "up Control"]);
}

/// A keyboard that is pulled out while Ctrl is down: its keys are taken back without modifiers.
#[test]
fn a_keyboard_that_goes_lets_go() {
    assert_eq!(run(&GENERIC, &[(Down, CtrlLeft, L_CTRL), (Up, CtrlLeft, 0)])[2..], [
        "[] by ",
        "up Control"
    ]);
}

#[test]
fn a_click_and_a_wheel_tell_the_modifiers_too() {
    let mut keyboard = Keyboard::default();
    let mut lines = Vec::new();
    for (action, meta) in [
        (MotionAction::Down, 0),
        (MotionAction::HoverMove, L_CTRL),
        (MotionAction::Scroll, L_CTRL),
        (MotionAction::HoverExit, 0),
        (MotionAction::ButtonPress, L_CTRL),
        (MotionAction::Cancel, 0),
        (MotionAction::Down, S),
        (MotionAction::Move, 0),
    ] {
        keyboard.motion(action, false, MetaState(meta), &mut |event| lines.push(line(&event)));
    }
    // One finger of two is taken away.
    let action = MotionAction::PointerUp;
    keyboard.motion(action, true, MetaState(S), &mut |event| lines.push(line(&event)));
    assert_eq!(lines, ["[Ctrl] by left Ctrl", "[Shift] by left Shift", "[] by "]);
}

/// The lock keys are no modifiers.
#[test]
fn the_locks_say_nothing() {
    assert_eq!(run(&GENERIC, &[(Down, CapsLock, CAPS_LOCK), (Down, NumLock, NUM_LOCK)]), [
        "CapsLock", "NumLock"
    ]);
}

#[test]
fn a_key_event_has_the_time_of_the_key() {
    let mut keyboard = Keyboard::default();
    let mut times = Vec::new();
    for (action, millis) in [(Down, 3), (Up, 8)] {
        let time = EventTime(Duration::from_millis(millis));
        let sample = Sample { time, ..sample(action, V, 0) };
        keyboard.key(&sample, &GENERIC, &mut |event| times.push(event.event_time()));
    }
    assert_eq!(times, [3, 8].map(|millis| Some(EventTime(Duration::from_millis(millis)))));
}
