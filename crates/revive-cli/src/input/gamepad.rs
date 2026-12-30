use super::{deadzone, FrameInput, SystemKind, VirtualButton as V};
use sdl3::gamepad::{Axis, Button as B, Gamepad};
use std::time::{Duration, Instant};

pub(super) struct Gamepads {
    pad: Option<Gamepad>,
    subsystem: sdl3::GamepadSubsystem,
    next_scan: Instant,
}

impl Gamepads {
    pub(super) fn new(sdl: &sdl3::Sdl) -> Result<Self, sdl3::Error> {
        Ok(Self {
            pad: None,
            subsystem: sdl.gamepad()?,
            next_scan: Instant::now(),
        })
    }

    pub(super) fn connected(&mut self) -> Option<&Gamepad> {
        if self.pad.as_ref().is_some_and(|pad| !pad.connected()) {
            self.pad = None;
            self.next_scan = Instant::now();
        }
        if self.pad.is_none() && Instant::now() >= self.next_scan {
            self.next_scan = Instant::now() + Duration::from_secs(1);
            if let Ok(ids) = self.subsystem.gamepads() {
                self.pad = ids.into_iter().find_map(|id| self.subsystem.open(id).ok());
            }
        }
        self.pad.as_ref()
    }
}

const PS2_BUTTONS: [(B, V); 10] = [
    (B::East, V::A),
    (B::South, V::B),
    (B::North, V::X),
    (B::West, V::Y),
    (B::Start, V::Start),
    (B::Back, V::Select),
    (B::LeftShoulder, V::L),
    (B::RightShoulder, V::R),
    (B::LeftStick, V::L3),
    (B::RightStick, V::R3),
];

// SDL names buttons by position, regardless of the printed labels.
pub(super) fn layout(system: SystemKind) -> &'static [(B, V)] {
    use SystemKind::*;
    match system {
        Nes | Pce | GameBoy | GameBoyColor => &[
            (B::East, V::A),
            (B::South, V::B),
            (B::Start, V::Start),
            (B::Back, V::Select),
        ],
        GameBoyAdvance => &[
            (B::East, V::A),
            (B::South, V::B),
            (B::Start, V::Start),
            (B::Back, V::Select),
            (B::LeftShoulder, V::L),
            (B::RightShoulder, V::R),
        ],
        Snes | PlayStation => &PS2_BUTTONS[..8],
        PlayStation2 => &PS2_BUTTONS,
        Sg1000 | MasterSystem => &[(B::South, V::A), (B::East, V::B)],
        MegaDrive => &[
            (B::West, V::A),
            (B::South, V::B),
            (B::East, V::C),
            (B::LeftShoulder, V::X),
            (B::North, V::Y),
            (B::RightShoulder, V::Z),
            (B::Start, V::Start),
            (B::Back, V::Mode),
        ],
        Nintendo64 => &[
            (B::South, V::A),
            (B::West, V::B),
            (B::Start, V::Start),
            (B::LeftShoulder, V::L),
            (B::RightShoulder, V::R),
        ],
    }
}

pub(super) const DPAD: [(B, V); 4] = [
    (B::DPadUp, V::Up),
    (B::DPadDown, V::Down),
    (B::DPadLeft, V::Left),
    (B::DPadRight, V::Right),
];

// SDL sticks commonly reach a circular rim. The PS2 pad exposes two
// independent axes. Keep walking speeds intact and expand only the outer
// half of travel towards the square boundary, preserving the direction.
fn ps2_stick(x: i16, y: i16) -> (i16, i16) {
    let (x, y) = deadzone(x, y);
    let (x, y) = (f64::from(x), f64::from(y));
    let peak = x.abs().max(y.abs());
    let max = f64::from(i16::MAX);
    let radius = x.hypot(y);
    let travel = radius / max;
    if travel <= 0.5 {
        return (x as i16, y as i16);
    }
    let blend = ((travel - 0.5) * 2.0).min(1.0);
    let scale = 1.0 + blend * (radius / peak - 1.0);
    ((x * scale).round() as i16, (y * scale).round() as i16)
}

impl FrameInput {
    pub(super) fn add_gamepad(
        &mut self,
        system: SystemKind,
        pad: &Gamepad,
        assignments: &super::Assignments,
    ) {
        for &(physical, button) in DPAD.iter().chain(layout(system)) {
            if assignments.button(physical, pad) {
                self.press(button);
            }
        }
        let x = pad.axis(Axis::LeftX);
        let y = pad.axis(Axis::LeftY);
        if system == SystemKind::Nintendo64 {
            let stick = deadzone(x, y);
            if stick != (0, 0) {
                self.stick = stick;
            }
            self.digital_axes(
                pad.axis(Axis::RightX),
                pad.axis(Axis::RightY),
                [V::CLeft, V::CRight, V::CUp, V::CDown],
            );
            if assignments.trigger(Axis::TriggerLeft, pad) {
                self.press(V::Z);
            }
        } else {
            if system == SystemKind::PlayStation2 {
                let right = ps2_stick(pad.axis(Axis::RightX), pad.axis(Axis::RightY));
                if right != (0, 0) {
                    self.right_stick = right;
                }
                let stick = ps2_stick(x, y);
                if stick != (0, 0) {
                    self.stick = stick;
                }
            } else {
                self.digital_axes(x, y, [V::Left, V::Right, V::Up, V::Down]);
            }
            if matches!(system, SystemKind::PlayStation | SystemKind::PlayStation2) {
                if assignments.trigger(Axis::TriggerLeft, pad) {
                    self.press(V::L2);
                }
                if assignments.trigger(Axis::TriggerRight, pad) {
                    self.press(V::R2);
                }
            }
        }
    }

    fn digital_axes(&mut self, x: i16, y: i16, [left, right, up, down]: [V; 4]) {
        for (axis, negative, positive) in [(x, left, right), (y, up, down)] {
            if axis < -16384 {
                self.press(negative);
            } else if axis > 16384 {
                self.press(positive);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{bindings_for_system, button_index, INPUT_BUTTONS};
    use sdl3::joystick::{JoystickType, VirtualJoystickDescription};

    fn attach_controller(
        joysticks: &sdl3::JoystickSubsystem,
    ) -> sdl3::joystick::VirtualJoystickConnection {
        joysticks
            .attach_virtual_joystick(
                VirtualJoystickDescription::new()
                    .name("Revive test controller")
                    .joystick_type(JoystickType::Gamepad)
                    .with_axes([
                        Axis::LeftX,
                        Axis::LeftY,
                        Axis::RightX,
                        Axis::RightY,
                        Axis::TriggerLeft,
                        Axis::TriggerRight,
                    ])
                    .with_buttons([
                        B::South,
                        B::East,
                        B::West,
                        B::North,
                        B::Back,
                        B::Guide,
                        B::Start,
                        B::LeftStick,
                        B::RightStick,
                        B::LeftShoulder,
                        B::RightShoulder,
                        B::DPadUp,
                        B::DPadDown,
                        B::DPadLeft,
                        B::DPadRight,
                    ]),
            )
            .unwrap()
    }

    #[test]
    fn ps2_stick_reaches_all_corners_without_boosting_walk_input() {
        assert_eq!(ps2_stick(3000, 3000), (0, 0));
        assert_eq!(ps2_stick(12000, -12000), deadzone(12000, -12000));
        assert_eq!(ps2_stick(25000, 0), deadzone(25000, 0));
        assert_eq!(ps2_stick(0, i16::MIN), (0, -32767));
        for x in [-1, 1] {
            for y in [-1, 1] {
                let (a, b) = ps2_stick(x * 23170, y * 23170);
                assert_eq!(((a * x) >> 8, (b * y) >> 8), (127, 127));
            }
        }
        let (x, y) = ps2_stick(30000, -15000);
        assert!((i32::from(x) + 2 * i32::from(y)).abs() <= 2);
    }

    #[test]
    fn virtual_gamepad_covers_every_system_and_disconnects() {
        let sdl = sdl3::init().unwrap();
        let joysticks = sdl.joystick().unwrap();
        let mut pads = Gamepads::new(&sdl).unwrap();
        let attach = || attach_controller(&joysticks);
        let connection = attach();
        let joystick = joysticks.open(connection.id()).unwrap();
        // Avoid using an unrelated controller on developers' machines.
        if pads.connected().unwrap().id().unwrap() != connection.id() {
            pads.pad = Some(pads.subsystem.open(connection.id()).unwrap());
        }
        let pad = pads.connected().unwrap();
        let sample = |system| {
            joysticks.update();
            let mut frame = FrameInput::default();
            frame.add_gamepad(system, pad, &Default::default());
            frame
        };
        for system in revive_core::ALL_SYSTEMS {
            if system == SystemKind::PlayStation2 {
                joystick
                    .set_virtual_axis(Axis::RightY as u32, i16::MAX)
                    .unwrap();
                let down = sample(system);
                assert_eq!(down.right_stick, (0, i16::MAX));
                assert_eq!(down.stick, (0, 0));
                assert_eq!(down.buttons, [false; INPUT_BUTTONS.len()]);
                joystick.set_virtual_axis(Axis::RightY as u32, 0).unwrap();
                assert_eq!(sample(system).right_stick, (0, 0));

                use crate::input::InputState;
                use sdl3::keyboard::Scancode;
                let mut keys = InputState::default();
                for (key, expected) in [
                    (Scancode::Right, (32767, 0)),
                    (Scancode::Kp7, (-32767, -32767)),
                ] {
                    let mut frame = keys.keyboard_frame(system, |k| k == key);
                    frame.add_gamepad(system, pad, &Default::default());
                    assert_eq!(frame.stick, expected);
                }
            }
            let mut covered = Vec::new();
            for &(physical, button) in DPAD.iter().chain(layout(system)) {
                joystick.set_virtual_button(physical as u32, true).unwrap();
                let frame = sample(system);
                assert!(frame.buttons[button_index(button)], "{system:?} {button:?}");
                assert_eq!(frame.buttons.iter().filter(|&&v| v).count(), 1);
                if system == SystemKind::PlayStation2 {
                    assert_eq!(frame.stick, (0, 0), "{physical:?} moved the stick");
                }
                joystick.set_virtual_button(physical as u32, false).unwrap();
                covered.push(button);
            }
            let axes: &[(Axis, i16, V)] = match system {
                SystemKind::Nintendo64 => &[
                    (Axis::TriggerLeft, i16::MAX, V::Z),
                    (Axis::RightX, i16::MIN, V::CLeft),
                    (Axis::RightX, i16::MAX, V::CRight),
                    (Axis::RightY, i16::MIN, V::CUp),
                    (Axis::RightY, i16::MAX, V::CDown),
                ],
                SystemKind::PlayStation | SystemKind::PlayStation2 => &[
                    (Axis::TriggerLeft, i16::MAX, V::L2),
                    (Axis::TriggerRight, i16::MAX, V::R2),
                ],
                _ => &[],
            };
            for &(axis, value, button) in axes {
                joystick.set_virtual_axis(axis as u32, value).unwrap();
                assert!(
                    sample(system).buttons[button_index(button)],
                    "{system:?} {button:?}"
                );
                joystick
                    .set_virtual_axis(
                        axis as u32,
                        if matches!(axis, Axis::TriggerLeft | Axis::TriggerRight) {
                            i16::MIN
                        } else {
                            0
                        },
                    )
                    .unwrap();
                covered.push(button);
            }
            for binding in bindings_for_system(system) {
                assert!(
                    covered.contains(&binding.button),
                    "{system:?} {:?}",
                    binding.button
                );
            }
            joystick
                .set_virtual_axis(Axis::LeftX as u32, 25000)
                .unwrap();
            joystick
                .set_virtual_axis(Axis::LeftY as u32, -25000)
                .unwrap();
            let frame = sample(system);
            if system == SystemKind::Nintendo64 {
                assert!(frame.stick.0 > 0 && frame.stick.1 < 0);
                assert_eq!(frame.buttons, [false; INPUT_BUTTONS.len()]);
            } else if system == SystemKind::PlayStation2 {
                assert_eq!((frame.stick.0 >> 8, frame.stick.1 >> 8), (127, -128));
                assert_eq!(frame.buttons, [false; INPUT_BUTTONS.len()]);

                joystick
                    .set_virtual_axis(Axis::RightX as u32, -25000)
                    .unwrap();
                joystick
                    .set_virtual_axis(Axis::RightY as u32, 25000)
                    .unwrap();
                let both = sample(system);
                assert_eq!(both.right_stick, ps2_stick(-25000, 25000));
                assert_eq!(both.stick, frame.stick);
                assert_eq!(both.buttons, frame.buttons);
                joystick.set_virtual_axis(Axis::RightX as u32, 0).unwrap();
                joystick.set_virtual_axis(Axis::RightY as u32, 0).unwrap();
                assert_eq!(sample(system).right_stick, (0, 0));

                // A physical D-pad press stays independent of analog movement.
                joystick
                    .set_virtual_button(B::DPadDown as u32, true)
                    .unwrap();
                let combined = sample(system);
                assert_eq!(combined.stick, frame.stick);
                let mut expected = [false; INPUT_BUTTONS.len()];
                expected[button_index(V::Down)] = true;
                assert_eq!(combined.buttons, expected);
                joystick
                    .set_virtual_button(B::DPadDown as u32, false)
                    .unwrap();
                assert_eq!(sample(system).buttons, frame.buttons);
            } else {
                assert!(
                    frame.buttons[button_index(V::Right)] && frame.buttons[button_index(V::Up)]
                );
            }
            joystick.set_virtual_axis(Axis::LeftX as u32, 1000).unwrap();
            joystick.set_virtual_axis(Axis::LeftY as u32, 0).unwrap();
            let frame = sample(system);
            assert_eq!(frame.buttons, [false; INPUT_BUTTONS.len()]);
            assert_eq!(frame.stick, (0, 0));
        }
        // A remapped trigger must activate only its new action.
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("ps1.json");
        std::fs::write(
            &config,
            r#"{"gamepad/Right":"gamepad/Left trigger","gamepad/Left trigger":"gamepad/Right"}"#,
        )
        .unwrap();
        let controls = crate::input::Controls::open(SystemKind::PlayStation, config);
        joystick
            .set_virtual_axis(Axis::TriggerLeft as u32, i16::MAX)
            .unwrap();
        joysticks.update();
        let mut frame = FrameInput::default();
        frame.add_gamepad(SystemKind::PlayStation, pad, &controls.saved);
        assert!(frame.buttons[button_index(V::A)]);
        assert!(!frame.buttons[button_index(V::L2)]);
        joystick
            .set_virtual_axis(Axis::TriggerLeft as u32, i16::MIN)
            .unwrap();
        // SG-1000 program loops over IN A,($DC) / LD ($C000),A / JP 0.
        // Inspect the actual port from the guest, including release on blur.
        let path = tmp.path().join("input.sg");
        std::fs::write(&path, [0xdb, 0xdc, 0x32, 0x00, 0xc0, 0xc3, 0, 0]).unwrap();
        let mut core =
            revive_core::CoreInstance::load_rom(&path, Some(SystemKind::Sg1000)).unwrap();
        std::fs::remove_file(path).unwrap();
        joystick.set_virtual_button(B::South as u32, true).unwrap();
        joysticks.update();
        let mut events = crate::input::InputState::default();
        events.set(V::B, true);
        let mut frame =
            events.keyboard_frame(core.system(), |key| key == sdl3::keyboard::Scancode::Kp7);
        frame.add_gamepad(core.system(), pad, &Default::default());
        frame.apply(&mut core);
        core.step_frame().unwrap();
        assert_eq!(core.read_memory("wram").unwrap()[0] & 0x3f, 0b001010);
        crate::input::release_input(&mut core);
        core.step_frame().unwrap();
        assert_eq!(core.read_memory("wram").unwrap()[0] & 0x3f, 0x3f);

        drop(joystick);
        let old = connection.id();
        drop(connection);
        let replacement = attach();
        assert!(pads.connected().unwrap().id().unwrap() != old);
        drop(replacement);
    }

    #[test]
    #[ignore = "requires local RetroRegen 0.1.10 ISO, pad BIOS and no other connected gamepad"]
    fn ps2_local_menu_with_keyboard_and_virtual_pad() {
        use crate::input::{Controls, GameInput, InputState};
        use revive_core::CoreInstance;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../roms/ps2/RetroRegen-0.1.10.iso");
        let mut core = CoreInstance::load_rom(&path, None).unwrap();
        assert_eq!(core.system(), SystemKind::PlayStation2);

        let sdl = sdl3::init().unwrap();
        let joysticks = sdl.joystick().unwrap();
        let connection = attach_controller(&joysticks);
        let joystick = joysticks.open(connection.id()).unwrap();
        let mut input = GameInput::new(&sdl);
        let mut pump = sdl.event_pump().unwrap();
        let mut events = InputState::default();
        let tmp = tempfile::tempdir().unwrap();
        let controls = Controls::open(core.system(), tmp.path().join("ps2.json"));

        // Timings in emulated fields for this local BIOS and disc. A round
        // trip checks the pixels produced by the guest, including release.
        let mut menu = Vec::new();
        let mut info = Vec::new();
        for field in 1..=330 {
            events.set(V::Start, field == 268);
            events.set(V::Up, field == 300);
            events.set(V::A, field == 321);
            joystick
                .set_virtual_button(B::DPadDown as u32, matches!(field, 281 | 307))
                .unwrap();
            joystick
                .set_virtual_button(B::South as u32, field == 313)
                .unwrap();
            pump.pump_events();
            input.sync(&mut core, &pump, &mut events, &controls);
            if field == 1 {
                let pad = input.pads.as_mut().unwrap().connected().unwrap();
                assert!(
                    pad.id().unwrap() == connection.id(),
                    "disconnect other gamepads for this test"
                );
            }
            core.step_frame().unwrap();
            let pixels = core.frame().data;
            match field {
                278 => menu = pixels.to_vec(),
                287 => {
                    assert!(pixels != menu, "D-pad down did not move selection");
                    info = pixels.to_vec();
                }
                305 => assert!(pixels == menu, "Up did not restore selection"),
                311 | 330 => assert!(
                    pixels == info,
                    "expected System Info selection at field {field}"
                ),
                319 => assert!(pixels != info, "Cross did not open System Info"),
                _ => {}
            }
        }
    }
}
