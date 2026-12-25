//! Turns Android's key events into winit's.
//!
//! Android writes the modifiers that are held into every event, a key's from its own keyboard and a
//! motion's from all of them, also one whose key went down while another window had the focus. So
//! what an event says is believed, and a difference to what was said last is told before the event.

use android_activity::input::{KeyAction, KeyMapChar, Keycode, MetaState, MotionAction};
use smol_str::SmolStr;
use winit_core::event::{DeviceId, ElementState, EventTime, KeyEvent, Modifiers, WindowEvent};
use winit_core::keyboard::{Key, ModifiersKeys, ModifiersState, NamedKey};

use crate::keycodes;

#[cfg(test)]
mod tests;

/// `KeyEvent.META_*`. An event names a side, and with it the modifier.
const ALT: u32 = 0x2;
const LEFT_ALT: u32 = 0x10;
const RIGHT_ALT: u32 = 0x20;
const CTRL_ALT_META: u32 = 0x7000 | ALT | LEFT_ALT | RIGHT_ALT | 0x7_0000;
const NUM_LOCK: u32 = 0x20_0000;

/// What the `KeyCharacterMap` of a keyboard answers.
pub(crate) trait KeyMap {
    /// What the key types while `meta` is held. Android gives nothing under Ctrl or Meta, and under
    /// Alt only where the layout has a character for it.
    fn character(&self, keycode: Keycode, meta: MetaState) -> KeyMapChar;

    /// The dead key's accent on `character`, if there is such a character. On a space and on itself
    /// it is the accent.
    fn combine(&self, accent: char, character: char) -> Option<char>;

    /// Whether this is a computer's keyboard. A phone's has fewer keys, and the digits and signs
    /// under either Alt.
    fn is_full(&self) -> bool;
}

/// What a key event says.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sample {
    pub time: EventTime,
    pub device: i32,
    pub action: KeyAction,
    pub keycode: Keycode,
    pub meta: MetaState,
    pub repeat: bool,
    /// Android takes the key back: the window loses the focus, or the keyboard is gone.
    pub canceled: bool,
}

type Emit<'a> = &'a mut dyn FnMut(WindowEvent);

#[derive(Debug, Default)]
pub(crate) struct Keyboard {
    /// What was said last.
    modifiers: Modifiers,
    /// The Alt keys that choose a character on the keyboard with this device id, the last one that
    /// had an Alt held: `RIGHT_ALT` is AltGr, as on the desktops.
    alt_gr: Option<(i32, u32)>,
    /// A dead key's accent, which waits for its character.
    accent: Option<char>,
    /// The window has lost the focus, and nothing was pressed or moved in it since.
    away: bool,
}

impl Keyboard {
    pub(crate) fn key(&mut self, sample: &Sample, map: &dyn KeyMap, emit: Emit<'_>) {
        let Sample { time, device, action, keycode, meta, repeat, canceled } = *sample;
        let pressed = action == KeyAction::Down;

        // A release that Android makes when the focus goes names the modifiers of the press, and
        // may come behind the loss. A press comes with the focus, though maybe before the news of
        // it.
        self.away &= !pressed;

        // The user may have chosen another layout since the last time.
        if meta.alt_on()
            && !self.away
            && (self.alt_gr.map(|(device, _)| device) != Some(device)
                || matches!(keycode, Keycode::AltLeft | Keycode::AltRight) && pressed && !repeat)
        {
            self.alt_gr = Some((device, alt_gr(map)));
        }
        let alt_gr = self.alt_gr.filter(|(asked, _)| *asked == device).map_or(0, |(_, keys)| keys);
        if !self.away {
            self.say(modifiers(meta, alt_gr), emit);
        }

        // Without Ctrl, Meta and an Alt that is one, a key is what the layout names it.
        let character = |meta| match map.character(keycode, MetaState(meta)) {
            // Tab and Enter, which have names.
            KeyMapChar::Unicode(character) if character.is_control() => KeyMapChar::None,
            character => character,
        };
        let level = meta.0 & !CTRL_ALT_META;
        let mut typed = match meta.0 & alt_gr {
            0 => KeyMapChar::None,
            held => character(level | ALT | held),
        };
        if typed == KeyMapChar::None {
            typed = character(level);
        }

        let state = self.modifiers.state();
        let chord =
            state.intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::META);
        if pressed {
            typed = self.compose(typed, keycode, chord, map);
        }

        let name = |character| match keycode {
            Keycode::AltLeft if alt_gr & LEFT_ALT != 0 => Key::Named(NamedKey::AltGraph),
            Keycode::AltRight if alt_gr & RIGHT_ALT != 0 => Key::Named(NamedKey::AltGraph),
            _ if character == KeyMapChar::None && !meta.num_lock_on() => {
                keypad_without_num_lock(keycode)
                    .map(Key::Named)
                    .unwrap_or_else(|| keycodes::to_logical(None, keycode))
            },
            _ => keycodes::to_logical(Some(character), keycode),
        };
        let plain = match character(meta.0 & NUM_LOCK) {
            KeyMapChar::CombiningAccent(accent) => KeyMapChar::Unicode(accent),
            character => character,
        };
        let logical_key = name(typed);
        let text = match pressed && !chord {
            true => logical_key.to_text().map(SmolStr::new),
            false => None,
        };

        emit(WindowEvent::KeyboardInput {
            device_id: Some(DeviceId::from_raw(device as i64)),
            event_time: Some(time),
            event: KeyEvent {
                state: if pressed { ElementState::Pressed } else { ElementState::Released },
                physical_key: keycodes::to_physical_key(keycode),
                logical_key,
                location: keycodes::to_location(keycode),
                repeat,
                text: text.clone(),
                text_with_all_modifiers: text,
                key_without_modifiers: name(plain),
            },
            is_synthetic: canceled,
        });
    }

    /// A motion event names the modifiers too: a click's or a wheel's, whose key went down unseen.
    pub(crate) fn motion(
        &mut self,
        action: MotionAction,
        canceled: bool,
        meta: MetaState,
        emit: Emit<'_>,
    ) {
        // Android makes these itself when it takes a pointer away, without the modifiers.
        if !canceled && !matches!(action, MotionAction::Cancel | MotionAction::HoverExit) {
            self.away = false;
            self.say(modifiers(meta, self.alt_gr.map_or(0, |(_, keys)| keys)), emit);
        }
    }

    /// Nothing is heard of the keyboard until the window has the focus again.
    pub(crate) fn focus_lost(&mut self, emit: Emit<'_>) {
        self.away = true;
        self.accent = None;
        self.alt_gr = None;
        self.say(Modifiers::default(), emit);
    }

    fn say(&mut self, modifiers: Modifiers, emit: Emit<'_>) {
        if self.modifiers != modifiers {
            self.modifiers = modifiers;
            emit(WindowEvent::ModifiersChanged(modifiers));
        }
    }

    /// A press puts a waiting accent on its character, or waits with one of its own. Any other key
    /// ends the waiting, but for a modifier's and a lock's.
    fn compose(
        &mut self,
        typed: KeyMapChar,
        keycode: Keycode,
        chord: bool,
        map: &dyn KeyMap,
    ) -> KeyMapChar {
        if typed == KeyMapChar::None && chooses(keycode) {
            return typed;
        }
        let waiting = self.accent.take();
        let combined = |character| waiting.and_then(|accent| map.combine(accent, character));
        match typed {
            _ if chord => typed,
            KeyMapChar::None => typed,
            KeyMapChar::Unicode(character) => {
                KeyMapChar::Unicode(combined(character).unwrap_or(character))
            },
            KeyMapChar::CombiningAccent(accent) => match combined(accent) {
                Some(character) => KeyMapChar::Unicode(character),
                None => {
                    self.accent = Some(accent);
                    typed
                },
            },
        }
    }
}

/// The keys that only change what another one types.
fn chooses(keycode: Keycode) -> bool {
    use Keycode::*;
    matches!(
        keycode,
        ShiftLeft
            | ShiftRight
            | CtrlLeft
            | CtrlRight
            | AltLeft
            | AltRight
            | MetaLeft
            | MetaRight
            | Sym
            | Num
            | Function
            | CapsLock
            | NumLock
            | ScrollLock
    )
}

/// The Alt keys in `alt_gr` choose a character, so they are none, as on the desktops.
fn modifiers(meta: MetaState, alt_gr: u32) -> Modifiers {
    // An event that is made by hand may name no side.
    let alt = match meta.0 & (LEFT_ALT | RIGHT_ALT) {
        0 => meta.0 & ALT & !alt_gr != 0,
        sides => sides & !alt_gr != 0,
    };

    let mut state = ModifiersState::empty();
    state.set(ModifiersState::SHIFT, meta.shift_on());
    state.set(ModifiersState::CONTROL, meta.ctrl_on());
    state.set(ModifiersState::ALT, alt);
    state.set(ModifiersState::META, meta.meta_on());

    let mut keys = ModifiersKeys::empty();
    keys.set(ModifiersKeys::LSHIFT, meta.shift_left_on());
    keys.set(ModifiersKeys::RSHIFT, meta.shift_right_on());
    keys.set(ModifiersKeys::LCONTROL, meta.ctrl_left_on());
    keys.set(ModifiersKeys::RCONTROL, meta.ctrl_right_on());
    keys.set(ModifiersKeys::LALT, meta.alt_left_on());
    keys.set(ModifiersKeys::RALT, meta.alt_right_on());
    keys.set(ModifiersKeys::LMETA, meta.meta_left_on());
    keys.set(ModifiersKeys::RMETA, meta.meta_right_on());

    Modifiers::new(state, keys)
}

/// The Alt keys that choose a character: either one on a phone's keyboard, the right one where the
/// layout has characters under it.
fn alt_gr(map: &dyn KeyMap) -> u32 {
    use Keycode::*;
    if !map.is_full() {
        return ALT | LEFT_ALT | RIGHT_ALT;
    }
    let keys = [
        A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z, Keycode0,
        Keycode1, Keycode2, Keycode3, Keycode4, Keycode5, Keycode6, Keycode7, Keycode8, Keycode9,
    ];
    let types = |keycode| map.character(keycode, MetaState(ALT | RIGHT_ALT)) != KeyMapChar::None;
    if keys.into_iter().any(types) { RIGHT_ALT } else { 0 }
}

/// The keypad without Num Lock: what Android falls back to when an application leaves the key, but
/// for the 5, which is a click there and Clear on the desktops.
fn keypad_without_num_lock(keycode: Keycode) -> Option<NamedKey> {
    Some(match keycode {
        Keycode::Numpad0 => NamedKey::Insert,
        Keycode::Numpad1 => NamedKey::End,
        Keycode::Numpad2 => NamedKey::ArrowDown,
        Keycode::Numpad3 => NamedKey::PageDown,
        Keycode::Numpad4 => NamedKey::ArrowLeft,
        Keycode::Numpad5 => NamedKey::Clear,
        Keycode::Numpad6 => NamedKey::ArrowRight,
        Keycode::Numpad7 => NamedKey::Home,
        Keycode::Numpad8 => NamedKey::ArrowUp,
        Keycode::Numpad9 => NamedKey::PageUp,
        Keycode::NumpadDot => NamedKey::Delete,
        _ => return None,
    })
}
