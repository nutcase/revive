use revive_core::{CoreInstance, SystemKind, VirtualButton};
use sdl3::keyboard::{Keycode, Scancode};

mod controls;
use controls::Assignments;
pub(crate) use controls::Controls;
mod gamepad;
mod keypad;
use gamepad::Gamepads;
pub(crate) use keypad::polled_only;
use keypad::Keypad;

const INPUT_BUTTONS: [VirtualButton; 23] = [
    VirtualButton::Up,
    VirtualButton::Down,
    VirtualButton::Left,
    VirtualButton::Right,
    VirtualButton::A,
    VirtualButton::B,
    VirtualButton::X,
    VirtualButton::Y,
    VirtualButton::L,
    VirtualButton::R,
    VirtualButton::Start,
    VirtualButton::Select,
    VirtualButton::C,
    VirtualButton::Z,
    VirtualButton::Mode,
    VirtualButton::L2,
    VirtualButton::R2,
    VirtualButton::CUp,
    VirtualButton::CDown,
    VirtualButton::CLeft,
    VirtualButton::CRight,
    VirtualButton::L3,
    VirtualButton::R3,
];

#[derive(Debug, Default)]
pub(crate) struct InputState {
    pressed: [bool; INPUT_BUTTONS.len()],
    just_pressed: [bool; INPUT_BUTTONS.len()],
    keypad: Keypad,
    ps2_held: [bool; 8],
    ps2_taps: [bool; 8],
}

impl InputState {
    pub(crate) fn set(&mut self, button: VirtualButton, pressed: bool) {
        let index = button_index(button);
        self.just_pressed[index] |= pressed && !self.pressed[index];
        self.pressed[index] = pressed;
    }

    fn is_pressed(&self, button: VirtualButton) -> bool {
        self.pressed[button_index(button)]
    }

    pub(crate) fn clear(&mut self) {
        self.pressed.fill(false);
        self.ps2_held.fill(false);
        self.ps2_taps.fill(false);
        self.just_pressed.fill(false);
    }
}

pub(crate) struct GameInput {
    pads: Option<Gamepads>,
}

// A fresh frame prevents stale input when a device disconnects. Keyboard
// events and physical key positions are combined before applying the pad.
#[derive(Default)]
struct FrameInput {
    buttons: [bool; INPUT_BUTTONS.len()],
    stick: (i16, i16),
    right_stick: (i16, i16),
}

impl FrameInput {
    fn press(&mut self, button: VirtualButton) {
        self.buttons[button_index(button)] = true;
    }

    fn apply(&self, core: &mut CoreInstance) {
        if let CoreInstance::PlayStation2(ps2) = core {
            ps2.set_right_stick(self.right_stick.0, self.right_stick.1);
        }
        core.set_stick(1, self.stick.0, self.stick.1);
        for button in INPUT_BUTTONS {
            core.set_button(1, button, self.buttons[button_index(button)]);
        }
    }
}

impl GameInput {
    pub(crate) fn new(sdl: &sdl3::Sdl) -> Self {
        let pads = Gamepads::new(sdl)
            .map_err(|err| {
                eprintln!("warning: gamepad unavailable ({err}), continuing with keyboard input");
            })
            .ok();
        Self { pads }
    }

    pub(crate) fn preview(&mut self, controls: &mut Controls, pump: &sdl3::EventPump) {
        controls.preview(pump, self.pads.as_mut().and_then(Gamepads::connected));
    }

    pub(crate) fn sync(
        &mut self,
        core: &mut CoreInstance,
        pump: &sdl3::EventPump,
        events: &mut InputState,
        controls: &Controls,
    ) {
        let system = core.system();
        let keys = pump.keyboard_state();
        let mut frame =
            events.mapped_frame(system, |key| keys.is_scancode_pressed(key), &controls.saved);
        if let CoreInstance::PlayStation2(ps2) = core {
            events.ps2_keyboard_stick(&mut frame, ps2.at_field_start());
        }
        if let Some(pad) = self.pads.as_mut().and_then(Gamepads::connected) {
            frame.add_gamepad(system, pad, &controls.saved);
        }
        frame.apply(core);
    }
}

impl InputState {
    pub(crate) fn release_polled_key(&mut self, key: Scancode) {
        self.keypad.release(key);
    }

    pub(crate) fn consume_shortcut(&mut self, scancode: Option<Scancode>) {
        self.keypad.consume_shortcut(scancode);
    }

    #[cfg(test)]
    fn keyboard_frame(
        &mut self,
        system: SystemKind,
        down: impl Fn(Scancode) -> bool,
    ) -> FrameInput {
        let mut frame = self.mapped_frame(system, down, &Assignments::default());
        if system == SystemKind::PlayStation2 {
            self.ps2_keyboard_stick(&mut frame, true);
        }
        frame
    }

    fn mapped_frame(
        &mut self,
        system: SystemKind,
        down: impl Fn(Scancode) -> bool,
        assignments: &Assignments,
    ) -> FrameInput {
        let mut frame = FrameInput::default();
        self.keypad.update(&down);
        for binding in bindings_for_system(system) {
            if self.is_pressed(binding.button)
                || (system == SystemKind::PlayStation2
                    && self.just_pressed[button_index(binding.button)])
                || binding
                    .scancodes
                    .iter()
                    .any(|&key| down(key) && !self.keypad.blocked(key))
            {
                frame.press(binding.button);
            }
        }
        self.just_pressed.fill(false);
        if system == SystemKind::PlayStation2 {
            let axis = |positive, negative| {
                (i16::from(down(positive)) - i16::from(down(negative))) * i16::MAX
            };
            frame.right_stick = (
                axis(Scancode::L, Scancode::J),
                axis(Scancode::K, Scancode::I),
            );
        }
        self.keypad.add_to(&mut frame, system, down, assignments);
        frame
    }

    // Poll before adding gamepad buttons. Preserve new keyboard presses across
    // slice yields, but do not extend releases of previously sampled holds.
    fn ps2_keyboard_stick(&mut self, frame: &mut FrameInput, field_start: bool) {
        use VirtualButton::{Down, Left, Right, Up};
        let [right, left, down, up] =
            [Right, Left, Down, Up].map(|b| frame.buttons[button_index(b)]);
        let (x, y) = frame.right_stick;
        let held = [right, left, down, up, x > 0, x < 0, y > 0, y < 0];
        for (i, &down) in held.iter().enumerate() {
            self.ps2_taps[i] |= down && !self.ps2_held[i];
        }
        self.ps2_held = held;
        let active = |i: usize| i16::from(held[i] || self.ps2_taps[i]);
        frame.stick = (
            (active(0) - active(1)) * i16::MAX,
            (active(2) - active(3)) * i16::MAX,
        );
        frame.right_stick = (
            (active(4) - active(5)) * i16::MAX,
            (active(6) - active(7)) * i16::MAX,
        );
        if field_start {
            self.ps2_taps.fill(false);
        }
    }
}

pub(crate) fn release_input(core: &mut CoreInstance) {
    if let CoreInstance::PlayStation2(ps2) = core {
        ps2.release_input();
    } else {
        FrameInput::default().apply(core);
    }
}

pub(crate) fn keycode_button(system: SystemKind, key: Keycode) -> Option<VirtualButton> {
    bindings_for_system(system)
        .iter()
        .find(|binding| binding.keycodes.contains(&key))
        .map(|binding| binding.button)
}

struct ButtonBinding {
    button: VirtualButton,
    keycodes: &'static [Keycode],
    scancodes: &'static [Scancode],
}

fn bindings_for_system(system: SystemKind) -> &'static [ButtonBinding] {
    match system {
        SystemKind::Nintendo64 => &N64_BINDINGS,
        SystemKind::PlayStation => &PS2_BINDINGS[..14],
        SystemKind::PlayStation2 => &PS2_BINDINGS,
        SystemKind::Nes => &NES_BINDINGS,
        SystemKind::Snes => &SNES_BINDINGS,
        SystemKind::Sg1000 | SystemKind::MasterSystem => &SEGA_8_BIT_BINDINGS,
        SystemKind::MegaDrive => &MEGA_DRIVE_BINDINGS,
        SystemKind::Pce => &PCE_BINDINGS,
        SystemKind::GameBoy | SystemKind::GameBoyColor => &GAME_BOY_BINDINGS,
        SystemKind::GameBoyAdvance => &GAME_BOY_ADVANCE_BINDINGS,
    }
}

static NES_BINDINGS: [ButtonBinding; 8] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(
        VirtualButton::A,
        &[Keycode::Z, Keycode::J],
        &[Scancode::Z, Scancode::J],
    ),
    binding(
        VirtualButton::B,
        &[Keycode::X, Keycode::K],
        &[Scancode::X, Scancode::K],
    ),
    binding(
        VirtualButton::Start,
        &[Keycode::Return, Keycode::Space],
        &[Scancode::Return, Scancode::Space],
    ),
    binding(
        VirtualButton::Select,
        &[Keycode::Backspace, Keycode::RShift, Keycode::LShift],
        &[Scancode::Backspace, Scancode::RShift, Scancode::LShift],
    ),
];

static SNES_BINDINGS: [ButtonBinding; 12] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(VirtualButton::A, &[Keycode::D], &[Scancode::D]),
    binding(VirtualButton::B, &[Keycode::S], &[Scancode::S]),
    binding(VirtualButton::X, &[Keycode::W], &[Scancode::W]),
    binding(VirtualButton::Y, &[Keycode::A], &[Scancode::A]),
    binding(VirtualButton::L, &[Keycode::E], &[Scancode::E]),
    binding(VirtualButton::R, &[Keycode::Q], &[Scancode::Q]),
    binding(
        VirtualButton::Start,
        &[Keycode::Return, Keycode::Space],
        &[Scancode::Return, Scancode::Space],
    ),
    binding(
        VirtualButton::Select,
        &[Keycode::Backspace, Keycode::RShift, Keycode::LShift],
        &[Scancode::Backspace, Scancode::RShift, Scancode::LShift],
    ),
];

static SEGA_8_BIT_BINDINGS: [ButtonBinding; 6] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(
        VirtualButton::A,
        &[Keycode::Z, Keycode::J],
        &[Scancode::Z, Scancode::J],
    ),
    binding(
        VirtualButton::B,
        &[Keycode::X, Keycode::K],
        &[Scancode::X, Scancode::K],
    ),
];

static MEGA_DRIVE_BINDINGS: [ButtonBinding; 12] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(VirtualButton::A, &[Keycode::A], &[Scancode::A]),
    binding(VirtualButton::B, &[Keycode::Z], &[Scancode::Z]),
    binding(VirtualButton::C, &[Keycode::X], &[Scancode::X]),
    binding(VirtualButton::X, &[Keycode::S], &[Scancode::S]),
    binding(VirtualButton::Y, &[Keycode::D], &[Scancode::D]),
    binding(VirtualButton::Z, &[Keycode::F], &[Scancode::F]),
    binding(VirtualButton::Mode, &[Keycode::Q], &[Scancode::Q]),
    binding(
        VirtualButton::Start,
        &[Keycode::Return, Keycode::Space],
        &[Scancode::Return, Scancode::Space],
    ),
];

static PCE_BINDINGS: [ButtonBinding; 8] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(
        VirtualButton::A,
        &[Keycode::Z, Keycode::J],
        &[Scancode::Z, Scancode::J],
    ),
    binding(
        VirtualButton::B,
        &[Keycode::X, Keycode::K],
        &[Scancode::X, Scancode::K],
    ),
    binding(
        VirtualButton::Start,
        &[Keycode::Return, Keycode::Space],
        &[Scancode::Return, Scancode::Space],
    ),
    binding(
        VirtualButton::Select,
        &[Keycode::Backspace, Keycode::RShift, Keycode::LShift],
        &[Scancode::Backspace, Scancode::RShift, Scancode::LShift],
    ),
];

static GAME_BOY_BINDINGS: [ButtonBinding; 8] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(
        VirtualButton::A,
        &[Keycode::X, Keycode::J],
        &[Scancode::X, Scancode::J],
    ),
    binding(
        VirtualButton::B,
        &[Keycode::Z, Keycode::K],
        &[Scancode::Z, Scancode::K],
    ),
    binding(
        VirtualButton::Start,
        &[Keycode::Return, Keycode::Space],
        &[Scancode::Return, Scancode::Space],
    ),
    binding(
        VirtualButton::Select,
        &[Keycode::Backspace, Keycode::RShift, Keycode::LShift],
        &[Scancode::Backspace, Scancode::RShift, Scancode::LShift],
    ),
];

static GAME_BOY_ADVANCE_BINDINGS: [ButtonBinding; 10] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(
        VirtualButton::A,
        &[Keycode::X, Keycode::J],
        &[Scancode::X, Scancode::J],
    ),
    binding(
        VirtualButton::B,
        &[Keycode::Z, Keycode::K],
        &[Scancode::Z, Scancode::K],
    ),
    binding(VirtualButton::L, &[Keycode::A], &[Scancode::A]),
    binding(VirtualButton::R, &[Keycode::S], &[Scancode::S]),
    binding(
        VirtualButton::Start,
        &[Keycode::Return, Keycode::Space],
        &[Scancode::Return, Scancode::Space],
    ),
    binding(
        VirtualButton::Select,
        &[Keycode::Backspace, Keycode::RShift, Keycode::LShift],
        &[Scancode::Backspace, Scancode::RShift, Scancode::LShift],
    ),
];

const fn binding(
    button: VirtualButton,
    keycodes: &'static [Keycode],
    scancodes: &'static [Scancode],
) -> ButtonBinding {
    ButtonBinding {
        button,
        keycodes,
        scancodes,
    }
}

fn button_index(button: VirtualButton) -> usize {
    match button {
        VirtualButton::Up => 0,
        VirtualButton::Down => 1,
        VirtualButton::Left => 2,
        VirtualButton::Right => 3,
        VirtualButton::A => 4,
        VirtualButton::B => 5,
        VirtualButton::X => 6,
        VirtualButton::Y => 7,
        VirtualButton::L => 8,
        VirtualButton::R => 9,
        VirtualButton::Start => 10,
        VirtualButton::Select => 11,
        VirtualButton::C => 12,
        VirtualButton::Z => 13,
        VirtualButton::Mode => 14,
        VirtualButton::L2 => 15,
        VirtualButton::R2 => 16,
        VirtualButton::CUp => 17,
        VirtualButton::CDown => 18,
        VirtualButton::CLeft => 19,
        VirtualButton::CRight => 20,
        VirtualButton::L3 => 21,
        VirtualButton::R3 => 22,
    }
}

pub(crate) fn button_label(button: VirtualButton) -> &'static str {
    match button {
        VirtualButton::Up => "Up",
        VirtualButton::Down => "Down",
        VirtualButton::Left => "Left",
        VirtualButton::Right => "Right",
        VirtualButton::A => "A",
        VirtualButton::B => "B",
        VirtualButton::X => "X",
        VirtualButton::Y => "Y",
        VirtualButton::L => "L",
        VirtualButton::R => "R",
        VirtualButton::Start => "Start",
        VirtualButton::Select => "Select",
        VirtualButton::C => "C",
        VirtualButton::Z => "Z",
        VirtualButton::Mode => "Mode",
        VirtualButton::L2 => "L2",
        VirtualButton::R2 => "R2",
        VirtualButton::CUp => "C Up",
        VirtualButton::CDown => "C Down",
        VirtualButton::CLeft => "C Left",
        VirtualButton::CRight => "C Right",
        VirtualButton::L3 => "L3",
        VirtualButton::R3 => "R3",
    }
}

// Face buttons follow physical positions: Z=Cross, X=Circle, A=Square, S=Triangle.
static PS2_BINDINGS: [ButtonBinding; 16] = [
    binding(VirtualButton::Up, &[Keycode::Up], &[Scancode::Up]),
    binding(VirtualButton::Down, &[Keycode::Down], &[Scancode::Down]),
    binding(VirtualButton::Left, &[Keycode::Left], &[Scancode::Left]),
    binding(VirtualButton::Right, &[Keycode::Right], &[Scancode::Right]),
    binding(VirtualButton::B, &[Keycode::Z], &[Scancode::Z]),
    binding(VirtualButton::A, &[Keycode::X], &[Scancode::X]),
    binding(VirtualButton::Y, &[Keycode::A], &[Scancode::A]),
    binding(VirtualButton::X, &[Keycode::S], &[Scancode::S]),
    binding(VirtualButton::L, &[Keycode::Q], &[Scancode::Q]),
    binding(VirtualButton::R, &[Keycode::W], &[Scancode::W]),
    binding(VirtualButton::L2, &[Keycode::E], &[Scancode::E]),
    binding(VirtualButton::R2, &[Keycode::R], &[Scancode::R]),
    binding(
        VirtualButton::Start,
        &[Keycode::Return, Keycode::Space],
        &[Scancode::Return, Scancode::Space],
    ),
    binding(
        VirtualButton::Select,
        &[Keycode::Backspace, Keycode::RShift, Keycode::LShift],
        &[Scancode::Backspace, Scancode::RShift, Scancode::LShift],
    ),
    // PS2 only.
    binding(VirtualButton::L3, &[Keycode::C], &[Scancode::C]),
    binding(VirtualButton::R3, &[Keycode::V], &[Scancode::V]),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keycode_bindings_cover_shared_system_controls() {
        assert_eq!(
            keycode_button(SystemKind::MegaDrive, Keycode::Return),
            Some(VirtualButton::Start)
        );
        assert_eq!(
            keycode_button(SystemKind::MasterSystem, Keycode::Z),
            Some(VirtualButton::A)
        );
        assert_eq!(
            keycode_button(SystemKind::GameBoyAdvance, Keycode::A),
            Some(VirtualButton::L)
        );
    }

    #[test]
    fn playstation_keys_include_face_buttons_and_both_shoulders() {
        for (key, button) in [
            (Keycode::Z, VirtualButton::B),
            (Keycode::X, VirtualButton::A),
            (Keycode::A, VirtualButton::Y),
            (Keycode::S, VirtualButton::X),
            (Keycode::Q, VirtualButton::L),
            (Keycode::W, VirtualButton::R),
            (Keycode::E, VirtualButton::L2),
            (Keycode::R, VirtualButton::R2),
        ] {
            for system in [SystemKind::PlayStation, SystemKind::PlayStation2] {
                assert_eq!(keycode_button(system, key), Some(button));
            }
        }
        let mut state = InputState::default();
        state.set(VirtualButton::L2, true);
        state.set(VirtualButton::R2, true);
        state.clear();
        assert!(!state.is_pressed(VirtualButton::L2) && !state.is_pressed(VirtualButton::R2));
    }

    #[test]
    fn ps2_right_stick_and_clicks_leave_movement_neutral() {
        let mut keys = InputState::default();
        let frame = keys.keyboard_frame(SystemKind::PlayStation2, |k| {
            matches!(k, Scancode::J | Scancode::I | Scancode::C | Scancode::V)
        });
        assert_eq!(frame.right_stick, (-32767, -32767));
        assert_eq!(frame.stick, (0, 0));
        assert!(frame.buttons[button_index(VirtualButton::L3)]);
        assert!(frame.buttons[button_index(VirtualButton::R3)]);
        assert_eq!(frame.buttons.iter().filter(|&&b| b).count(), 2);
    }

    #[test]
    fn ps2_keyboard_stick_buffers_only_new_presses_until_field_start() {
        for key in [Scancode::Right, Scancode::Kp6, Scancode::L] {
            let mut state = InputState::default();
            let mut poll = |down, start| {
                let mut frame = state.mapped_frame(
                    SystemKind::PlayStation2,
                    |k| down && k == key,
                    &Assignments::default(),
                );
                state.ps2_keyboard_stick(&mut frame, start);
                if key == Scancode::L {
                    frame.right_stick
                } else {
                    frame.stick
                }
            };
            poll(true, false);
            poll(false, false);
            assert_eq!(poll(false, true), (32767, 0));
            assert_eq!(poll(false, true), (0, 0));
            assert_eq!(poll(true, true), (32767, 0));
            poll(true, false);
            assert_eq!(poll(false, true), (0, 0));
        }
    }

    #[test]
    fn ps2_taps_survive_one_event_batch_and_clear_on_blur() {
        let mut state = InputState::default();
        let system = SystemKind::PlayStation2;
        for key in [Keycode::Return, Keycode::Space, Keycode::Down, Keycode::Z] {
            let button = keycode_button(system, key).unwrap();
            let i = button_index(button);
            state.set(button, true);
            state.set(button, false);
            assert!(state.keyboard_frame(system, |_| false).buttons[i]);
            assert!(!state.keyboard_frame(system, |_| false).buttons[i]);
            state.set(button, true);
            state.clear();
            assert!(!state.keyboard_frame(system, |_| false).buttons[i]);
        }
    }

    #[test]
    fn every_keycode_binding_has_scancode_coverage() {
        for system in revive_core::ALL_SYSTEMS {
            for binding in bindings_for_system(system) {
                assert!(
                    !binding.keycodes.is_empty() && !binding.scancodes.is_empty(),
                    "{system:?} {:?} should map both event and keyboard-state input",
                    binding.button
                );
            }
        }
    }
}

static N64_BINDINGS: [ButtonBinding; 14] = [
    binding(VirtualButton::Up, &[Keycode::W], &[Scancode::W]),
    binding(VirtualButton::Down, &[Keycode::S], &[Scancode::S]),
    binding(VirtualButton::Left, &[Keycode::A], &[Scancode::A]),
    binding(VirtualButton::Right, &[Keycode::D], &[Scancode::D]),
    binding(VirtualButton::A, &[Keycode::Z], &[Scancode::Z]),
    binding(VirtualButton::B, &[Keycode::X], &[Scancode::X]),
    binding(
        VirtualButton::Z,
        &[Keycode::LShift, Keycode::RShift],
        &[Scancode::LShift, Scancode::RShift],
    ),
    binding(VirtualButton::L, &[Keycode::Q], &[Scancode::Q]),
    binding(VirtualButton::R, &[Keycode::E], &[Scancode::E]),
    binding(
        VirtualButton::Start,
        &[Keycode::Return],
        &[Scancode::Return],
    ),
    binding(VirtualButton::CUp, &[Keycode::I], &[Scancode::I]),
    binding(VirtualButton::CDown, &[Keycode::K], &[Scancode::K]),
    binding(VirtualButton::CLeft, &[Keycode::J], &[Scancode::J]),
    binding(VirtualButton::CRight, &[Keycode::L], &[Scancode::L]),
];

fn keyboard_stick(left: bool, right: bool, up: bool, down: bool) -> (i16, i16) {
    let x = i16::from(right) - i16::from(left);
    let y = i16::from(down) - i16::from(up);
    let scale = if x != 0 && y != 0 { 23170 } else { 32767 };
    (x * scale, y * scale)
}
fn deadzone(x: i16, y: i16) -> (i16, i16) {
    let radius = (f64::from(x).powi(2) + f64::from(y).powi(2)).sqrt();
    if radius <= 6000.0 {
        return (0, 0);
    }
    let magnitude = ((radius - 6000.0) / (32767.0 - 6000.0)).min(1.0) * 32767.0;
    (
        (f64::from(x) / radius * magnitude) as i16,
        (f64::from(y) / radius * magnitude) as i16,
    )
}

#[cfg(test)]
mod n64_tests {
    use super::*;
    #[test]
    fn keyboard_stick_cancels_opposites_and_limits_diagonals() {
        assert_eq!(keyboard_stick(true, true, true, true), (0, 0));
        assert_eq!(keyboard_stick(false, false, true, false), (0, -32767));
        assert_eq!(keyboard_stick(false, true, true, false), (23170, -23170));
    }
    #[test]
    fn analog_deadzone_preserves_direction_and_saturates() {
        assert_eq!(deadzone(3000, -3000), (0, 0));
        assert_eq!(deadzone(0, -32768), (0, -32767));
        let (x, y) = deadzone(32767, 32767);
        assert!((x as f64).hypot(y as f64) <= 32767.0);
    }
    #[test]
    fn c_buttons_are_distinct_from_dpad_and_face_buttons() {
        for (key, button) in [
            (Keycode::I, VirtualButton::CUp),
            (Keycode::K, VirtualButton::CDown),
            (Keycode::J, VirtualButton::CLeft),
            (Keycode::L, VirtualButton::CRight),
            (Keycode::Z, VirtualButton::A),
            (Keycode::X, VirtualButton::B),
        ] {
            assert_eq!(keycode_button(SystemKind::Nintendo64, key), Some(button));
        }
        assert_eq!(keycode_button(SystemKind::Nintendo64, Keycode::Up), None);
    }
}
