use super::{keyboard_stick, FrameInput, Scancode as K, SystemKind, VirtualButton as V};

const DIGITS: [K; 9] = [
    K::Kp1,
    K::Kp2,
    K::Kp3,
    K::Kp4,
    K::Kp5,
    K::Kp6,
    K::Kp7,
    K::Kp8,
    K::Kp9,
];

pub(crate) fn polled_only(key: K) -> bool {
    DIGITS.contains(&key)
        || matches!(
            key,
            K::Kp0
                | K::KpPeriod
                | K::KpComma
                | K::KpDecimal
                | K::KpEnter
                | K::KpPlus
                | K::KpMinus
                | K::KpDivide
                | K::KpMultiply
                | K::LShift
                | K::RShift
        )
}

// SDL still reports a shortcut's physical keys after the event was handled.
// Suppress each consumed key until its own release, even if Cmd goes up first.
#[derive(Debug, Default)]
pub(super) struct Keypad {
    consumed: Vec<K>,
    held_digits: [bool; 9],
}

impl Keypad {
    pub(super) fn consume_shortcut(&mut self, key: Option<K>) {
        for code in key.into_iter().chain([K::LShift, K::RShift]) {
            if polled_only(code) && !self.blocked(code) {
                self.consumed.push(code);
            }
        }
    }

    pub(super) fn release(&mut self, key: K) {
        self.consumed.retain(|&held| held != key);
        if let Some(i) = DIGITS.iter().position(|&digit| digit == key) {
            self.held_digits[i] = false;
        }
    }

    pub(super) fn blocked(&self, key: K) -> bool {
        self.consumed.contains(&key)
    }

    pub(super) fn update(&mut self, down: impl Fn(K) -> bool) {
        self.consumed.retain(|&key| down(key));
        #[cfg(target_os = "macos")]
        let command = down(K::LGui) || down(K::RGui);
        #[cfg(not(target_os = "macos"))]
        let command = down(K::LCtrl) || down(K::RCtrl);
        for (i, key) in DIGITS.into_iter().enumerate() {
            let pressed = down(key);
            if command && pressed && !self.held_digits[i] && !self.blocked(key) {
                self.consumed.push(key);
            }
            self.held_digits[i] = pressed;
        }
        for shift in [K::LShift, K::RShift] {
            if command && down(shift) && !self.blocked(shift) {
                self.consumed.push(shift);
            }
        }
    }

    pub(super) fn add_to(
        &self,
        frame: &mut FrameInput,
        system: SystemKind,
        down: impl Fn(K) -> bool,
        assignments: &super::Assignments,
    ) {
        let held = |k| assignments.key(k, &|key| down(key) && !self.blocked(key));
        let left = held(K::Kp4) || held(K::Kp7) || held(K::Kp1);
        let right = held(K::Kp6) || held(K::Kp9) || held(K::Kp3);
        let up = held(K::Kp8) || held(K::Kp7) || held(K::Kp9);
        let down_key = held(K::Kp2) || held(K::Kp1) || held(K::Kp3);
        let n64 = system == SystemKind::Nintendo64;
        let c_buttons = n64 && held(K::KpPlus);
        let use_stick = n64 && !c_buttons && !held(K::KpMinus);
        if n64 {
            frame.stick = keyboard_stick(
                down(K::Left) || (use_stick && left),
                down(K::Right) || (use_stick && right),
                down(K::Up) || (use_stick && up),
                down(K::Down) || (use_stick && down_key),
            );
        }
        if !use_stick {
            let directions = if c_buttons {
                [V::CLeft, V::CRight, V::CUp, V::CDown]
            } else {
                [V::Left, V::Right, V::Up, V::Down]
            };
            for (pressed, button) in [left, right, up, down_key].into_iter().zip(directions) {
                if pressed {
                    frame.press(button);
                }
            }
        }

        if held(K::Kp5) {
            frame.press(V::A);
        }
        if held(K::Kp0) {
            frame.press(V::B);
        }
        if matches!(system, SystemKind::Sg1000 | SystemKind::MasterSystem) {
            return;
        }
        if held(K::KpEnter) {
            frame.press(V::Start);
        }
        if held(K::KpPeriod) {
            frame.press(match system {
                SystemKind::MegaDrive => V::Mode,
                SystemKind::Nintendo64 => V::Z,
                _ => V::Select,
            });
        }
        let extra = match system {
            SystemKind::MegaDrive => [V::C, V::Y, V::X, V::Z],
            SystemKind::PlayStation2 if down(K::LAlt) || down(K::RAlt) => {
                [V::R3, V::L3, V::L2, V::R2]
            }
            SystemKind::PlayStation if down(K::LAlt) || down(K::RAlt) => [V::X, V::Y, V::L2, V::R2],
            SystemKind::PlayStation | SystemKind::PlayStation2 | SystemKind::Snes => {
                [V::X, V::Y, V::L, V::R]
            }
            SystemKind::GameBoyAdvance | SystemKind::Nintendo64 => {
                if held(K::KpDivide) {
                    frame.press(V::L);
                }
                if held(K::KpMultiply) {
                    frame.press(V::R);
                }
                return;
            }
            _ => return,
        };
        for (key, button) in [K::KpPlus, K::KpMinus, K::KpDivide, K::KpMultiply]
            .into_iter()
            .zip(extra)
        {
            if held(key) {
                frame.press(button);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{bindings_for_system, button_index, InputState, INPUT_BUTTONS};

    fn sample(system: SystemKind, keys: &[K]) -> FrameInput {
        InputState::default().keyboard_frame(system, |key| keys.contains(&key))
    }

    #[test]
    fn keypad_reaches_each_systems_controls() {
        for system in revive_core::ALL_SYSTEMS {
            let mut covered = [false; INPUT_BUTTONS.len()];
            for key in DIGITS.into_iter().chain([
                K::Kp0,
                K::KpPeriod,
                K::KpEnter,
                K::KpPlus,
                K::KpMinus,
                K::KpDivide,
                K::KpMultiply,
            ]) {
                for modifier in [K::Unknown, K::KpMinus, K::KpPlus, K::LAlt] {
                    let frame = sample(system, &[key, modifier]);
                    for (found, pressed) in covered.iter_mut().zip(frame.buttons) {
                        *found |= pressed;
                    }
                }
            }
            for button in INPUT_BUTTONS {
                assert_eq!(
                    covered[button_index(button)],
                    bindings_for_system(system)
                        .iter()
                        .any(|b| b.button == button),
                    "{system:?} {button:?}"
                );
            }
            let frame = sample(system, &[K::Kp7, K::Kp5, K::Kp0]);
            assert!(frame.buttons[button_index(V::A)] && frame.buttons[button_index(V::B)]);
            if system == SystemKind::Nintendo64 {
                assert_eq!(frame.stick, (-23170, -23170));
                assert!(!frame.buttons[button_index(V::Left)]);
            } else {
                assert!(frame.buttons[button_index(V::Up)] && frame.buttons[button_index(V::Left)]);
            }
        }
    }

    #[test]
    fn alternate_controls_do_not_also_press_the_default() {
        for (system, keys, expected) in [
            (SystemKind::Nintendo64, [K::KpPlus, K::Kp8], V::CUp),
            (SystemKind::Nintendo64, [K::KpMinus, K::Kp6], V::Right),
            (SystemKind::PlayStation, [K::LAlt, K::KpDivide], V::L2),
            (SystemKind::PlayStation2, [K::RAlt, K::KpMultiply], V::R2),
            (SystemKind::PlayStation2, [K::LAlt, K::KpMinus], V::L3),
            (SystemKind::PlayStation2, [K::RAlt, K::KpPlus], V::R3),
            (SystemKind::MegaDrive, [K::KpComma, K::Unknown], V::Mode),
        ] {
            let frame = sample(system, &keys);
            assert_eq!(frame.stick, (0, 0));
            assert_eq!(frame.buttons.iter().filter(|&&v| v).count(), 1);
            assert!(frame.buttons[button_index(expected)]);
        }
    }

    #[test]
    fn number_row_shortcut_keeps_existing_keypad_movement() {
        #[cfg(target_os = "macos")]
        let command = K::LGui;
        #[cfg(not(target_os = "macos"))]
        let command = K::LCtrl;
        let mut state = InputState::default();
        state.keyboard_frame(SystemKind::Nes, |k| k == K::Kp8);
        state.consume_shortcut(Some(K::_1));
        let frame = state.keyboard_frame(SystemKind::Nes, |k| {
            [command, K::LShift, K::_1, K::Kp8].contains(&k)
        });
        assert!(frame.buttons[button_index(V::Up)]);
        assert!(!frame.buttons[button_index(V::Select)]);
        assert!(
            state
                .keyboard_frame(SystemKind::Nes, |k| k == K::Kp8)
                .buttons[button_index(V::Up)]
        );
    }

    #[test]
    fn shortcut_keys_stay_consumed_when_command_is_released_first() {
        #[cfg(target_os = "macos")]
        let command = K::LGui;
        #[cfg(not(target_os = "macos"))]
        let command = K::LCtrl;
        for system in revive_core::ALL_SYSTEMS {
            let mut state = InputState::default();
            for key in DIGITS {
                let frame =
                    state.keyboard_frame(system, |k| [command, key, K::LShift].contains(&k));
                assert_eq!(frame.buttons, [false; INPUT_BUTTONS.len()]);
                assert_eq!(frame.stick, (0, 0));
                let frame = state.keyboard_frame(system, |k| [key, K::LShift].contains(&k));
                assert_eq!(frame.buttons, [false; INPUT_BUTTONS.len()]);
                assert_eq!(frame.stick, (0, 0));
                state.keyboard_frame(system, |_| false);
            }
            // The entire Cmd press/release can occur between two frame polls.
            state.consume_shortcut(Some(K::Kp5));
            let frame = state.keyboard_frame(system, |k| k == K::Kp5);
            assert!(!frame.buttons[button_index(V::A)]);
            // A release and a new press can also fall in the same frame.
            state.keypad.release(K::Kp5);
            assert!(state.keyboard_frame(system, |k| k == K::Kp5).buttons[button_index(V::A)]);
        }
    }
}
