//! Physical input assignments are applied before the system's button layout.
//! That keeps keypad diagonals, N64 modifiers and PlayStation shoulder chords intact.
use super::{button_label, gamepad, SystemKind, VirtualButton as V};
use sdl3::{
    gamepad::{Axis, Button as B, Gamepad},
    keyboard::Scancode as K,
};
use std::{collections::BTreeMap, fs, io, path::PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Key(K),
    Button(B),
    Trigger(Axis),
}

use Source::{Button, Key, Trigger};

const KEYS: &[(Source, &str)] = &[
    (Key(K::Kp8), "8"),
    (Key(K::Kp2), "2"),
    (Key(K::Kp4), "4"),
    (Key(K::Kp6), "6"),
    (Key(K::Kp7), "7"),
    (Key(K::Kp9), "9"),
    (Key(K::Kp1), "1"),
    (Key(K::Kp3), "3"),
    (Key(K::Kp5), "5"),
    (Key(K::Kp0), "0"),
    (Key(K::KpEnter), "Enter"),
    (Key(K::KpPeriod), "Decimal"),
    (Key(K::KpPlus), "+"),
    (Key(K::KpMinus), "-"),
    (Key(K::KpDivide), "/"),
    (Key(K::KpMultiply), "*"),
];
const PAD: &[(Source, &str)] = &[
    (Button(B::DPadUp), "D-pad up"),
    (Button(B::DPadDown), "D-pad down"),
    (Button(B::DPadLeft), "D-pad left"),
    (Button(B::DPadRight), "D-pad right"),
    (Button(B::South), "Bottom"),
    (Button(B::East), "Right"),
    (Button(B::West), "Left"),
    (Button(B::North), "Top"),
    (Button(B::Start), "Start"),
    (Button(B::Back), "Back"),
    (Button(B::LeftShoulder), "Left shoulder"),
    (Button(B::RightShoulder), "Right shoulder"),
    (Trigger(Axis::TriggerLeft), "Left trigger"),
    (Trigger(Axis::TriggerRight), "Right trigger"),
    (Button(B::LeftStick), "Left stick click"),
    (Button(B::RightStick), "Right stick click"),
];

impl Source {
    fn choices(self) -> &'static [(Self, &'static str)] {
        if matches!(self, Key(_)) {
            KEYS
        } else {
            PAD
        }
    }

    fn label(self) -> &'static str {
        self.choices()
            .iter()
            .find(|(source, _)| *source == self)
            .unwrap()
            .1
    }

    fn id(self) -> String {
        let device = if matches!(self, Key(_)) {
            "keypad"
        } else {
            "gamepad"
        };
        format!("{device}/{}", self.label())
    }

    fn pressed(self, down: &impl Fn(K) -> bool, pad: Option<&Gamepad>) -> bool {
        match self {
            Key(K::KpPeriod) => down(K::KpPeriod) || down(K::KpComma) || down(K::KpDecimal),
            Key(key) => down(key),
            Button(b) => pad.is_some_and(|p| p.button(b)),
            Trigger(axis) => pad.is_some_and(|p| p.axis(axis) > 8192),
        }
    }
}

#[derive(Default, Clone, PartialEq, Eq, Debug)]
pub(super) struct Assignments(Vec<(Source, Source)>);

impl Assignments {
    fn get(&self, slot: Source) -> Source {
        self.0
            .iter()
            .find(|(s, _)| *s == slot)
            .map_or(slot, |&(_, source)| source)
    }

    fn assign(&mut self, slot: Source, source: Source) {
        let old = self.get(slot);
        if old == source {
            return;
        }
        for (_, assigned) in &mut self.0 {
            if *assigned == source {
                *assigned = old;
            } else if *assigned == old {
                *assigned = source;
            }
        }
    }

    pub(super) fn key(&self, key: K, down: &impl Fn(K) -> bool) -> bool {
        self.get(Key(key)).pressed(down, None)
    }

    pub(super) fn button(&self, button: B, pad: &Gamepad) -> bool {
        self.get(Button(button)).pressed(&|_| false, Some(pad))
    }

    pub(super) fn trigger(&self, axis: Axis, pad: &Gamepad) -> bool {
        self.get(Trigger(axis)).pressed(&|_| false, Some(pad))
    }

    fn load(&mut self, data: &[u8]) -> Result<(), String> {
        let entries: BTreeMap<String, String> =
            serde_json::from_slice(data).map_err(|e| e.to_string())?;
        let mut candidate = self.clone();
        // Older PS2 configs could use stick clicks as sources before L3/R3
        // became actions. Follow each reassignment to the vacated button.
        for click in [Button(B::LeftStick), Button(B::RightStick)] {
            if entries.contains_key(&click.id()) || !candidate.0.iter().any(|&(s, _)| s == click) {
                continue;
            }
            let mut free = click.id();
            for _ in 0..entries.len() {
                let Some((slot, _)) = entries.iter().find(|(_, source)| **source == free) else {
                    break;
                };
                free = slot.clone();
            }
            if let Some(&(source, _)) = PAD.iter().find(|(s, _)| s.id() == free) {
                candidate.assign(click, source);
            }
        }
        for (id, value) in entries {
            let Some((slot, assigned)) = candidate.0.iter_mut().find(|(s, _)| s.id() == id) else {
                return Err(format!("Unknown control {id}"));
            };
            *assigned = slot
                .choices()
                .iter()
                .find(|(source, _)| source.id() == value)
                .ok_or_else(|| format!("Unknown input {value}"))?
                .0;
        }
        for (i, &(_, source)) in candidate.0.iter().enumerate() {
            if candidate.0[..i].iter().any(|&(_, other)| source == other) {
                return Err(format!("Duplicate input {}", source.label()));
            }
        }
        *self = candidate;
        Ok(())
    }
}

fn action(system: SystemKind, source: Source) -> Option<&'static str> {
    use SystemKind::*;
    let sega = matches!(system, Sg1000 | MasterSystem);
    let button = match source {
        Button(b) => {
            gamepad::DPAD
                .iter()
                .chain(gamepad::layout(system))
                .find(|&&(k, _)| k == b)?
                .1
        }
        Trigger(Axis::TriggerLeft) if system == Nintendo64 => V::Z,
        Trigger(Axis::TriggerLeft) if matches!(system, PlayStation | PlayStation2) => V::L2,
        Trigger(Axis::TriggerRight) if matches!(system, PlayStation | PlayStation2) => V::R2,
        Key(K::Kp8) => return Some("Up"),
        Key(K::Kp2) => return Some("Down"),
        Key(K::Kp4) => return Some("Left"),
        Key(K::Kp6) => return Some("Right"),
        Key(K::Kp7) => return Some("Up-left"),
        Key(K::Kp9) => return Some("Up-right"),
        Key(K::Kp1) => return Some("Down-left"),
        Key(K::Kp3) => return Some("Down-right"),
        Key(K::Kp5) => V::A,
        Key(K::Kp0) => V::B,
        Key(K::KpEnter) if !sega => V::Start,
        Key(K::KpPeriod) if !sega => match system {
            MegaDrive => V::Mode,
            Nintendo64 => V::Z,
            _ => V::Select,
        },
        Key(K::KpPlus) => match system {
            Nintendo64 => return Some("Hold for C"),
            MegaDrive => V::C,
            PlayStation2 => return Some("Triangle / Alt R3"),
            Snes | PlayStation => V::X,
            _ => return None,
        },
        Key(K::KpMinus) => match system {
            Nintendo64 => return Some("Hold for D-pad"),
            PlayStation2 => return Some("Square / Alt L3"),
            Snes | PlayStation | MegaDrive => V::Y,
            _ => return None,
        },
        Key(K::KpDivide | K::KpMultiply) => {
            let left = source == Key(K::KpDivide);
            match system {
                MegaDrive => {
                    if left {
                        V::X
                    } else {
                        V::Z
                    }
                }
                PlayStation | PlayStation2 => {
                    return Some(if left { "L1 / Alt L2" } else { "R1 / Alt R2" })
                }
                GameBoyAdvance | Snes | Nintendo64 => {
                    if left {
                        V::L
                    } else {
                        V::R
                    }
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(match (system, button) {
        (PlayStation | PlayStation2, V::A) => "Circle",
        (PlayStation | PlayStation2, V::B) => "Cross",
        (PlayStation | PlayStation2, V::X) => "Triangle",
        (PlayStation | PlayStation2, V::Y) => "Square",
        (PlayStation | PlayStation2, V::L) => "L1",
        (PlayStation | PlayStation2, V::R) => "R1",
        (Pce, V::A) => "I",
        (Pce, V::B) => "II",
        (Pce, V::Start) => "Run",
        (Sg1000 | MasterSystem, V::A) => "Button 1",
        (Sg1000 | MasterSystem, V::B) => "Button 2",
        _ => button_label(button),
    })
}

pub(crate) struct Controls {
    system: SystemKind,
    path: PathBuf,
    pub(super) saved: Assignments,
    draft: Assignments,
    gamepad: bool,
    connected: Option<String>,
    pressed: Vec<Source>,
    sticks: Option<[(i16, i16); 2]>,
    error: Option<String>,
    message: &'static str,
}

impl Controls {
    pub(crate) fn new(system: SystemKind) -> Self {
        Self::open(
            system,
            PathBuf::from("config/controls").join(format!("{}.json", system.storage_dir())),
        )
    }

    pub(super) fn open(system: SystemKind, path: PathBuf) -> Self {
        let mut saved = Assignments(
            KEYS.iter()
                .chain(PAD)
                .filter(|&&(s, _)| action(system, s).is_some())
                .map(|&(s, _)| (s, s))
                .collect(),
        );
        let error = match fs::read(&path) {
            Ok(data) => saved.load(&data).err(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => Some(e.to_string()),
        };
        if let Some(err) = &error {
            eprintln!("Cannot load {}: {err}", path.display());
        }
        Self {
            system,
            path,
            draft: saved.clone(),
            saved,
            gamepad: false,
            connected: None,
            pressed: Vec::new(),
            sticks: None,
            error,
            message: "",
        }
    }

    pub(crate) fn revert(&mut self) {
        self.draft = self.saved.clone();
        self.message = "";
    }

    fn reset_device(&mut self) {
        for (slot, value) in &mut self.draft.0 {
            if matches!(slot, Key(_)) != self.gamepad {
                *value = *slot;
            }
        }
        self.message = "";
    }

    fn save(&mut self) -> io::Result<()> {
        let dir = self.path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let entries: BTreeMap<_, _> = self
            .draft
            .0
            .iter()
            .map(|&(s, v)| (s.id(), v.id()))
            .collect();
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(file.as_file(), &entries)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        self.saved = self.draft.clone();
        self.error = None;
        self.message = "Saved";
        Ok(())
    }
}

impl Controls {
    pub(crate) fn preview(&mut self, pump: &sdl3::EventPump, pad: Option<&Gamepad>) {
        let keys = pump.keyboard_state();
        self.connected = pad.map(|p| p.name().unwrap_or_else(|| "Gamepad".into()));
        self.sticks = pad
            .filter(|_| self.system == SystemKind::PlayStation2)
            .map(|pad| {
                // Preview the same deadzone and response curve used in gameplay.
                let mut frame = super::FrameInput::default();
                frame.add_gamepad(self.system, pad, &self.saved);
                [frame.stick, frame.right_stick]
            });
        self.pressed.clear();
        for &(source, _) in KEYS.iter().chain(PAD) {
            if source.pressed(&|key| keys.is_scancode_pressed(key), pad) {
                self.pressed.push(source);
            }
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(200));
        let accent = egui::Color32::from_rgb(110, 216, 183);
        ui.add_space(5.);
        ui.horizontal_wrapped(|ui| {
            ui.heading(self.system.label());
            ui.label(egui::RichText::new("1P   /   PAUSED").small().color(accent));
        });
        if self.system == SystemKind::PlayStation2 {
            ui.label("Keyboard");
            ui.small("Arrows move. I/J/K/L control the right stick.");
            ui.small("Enter or Space starts. Shift or Backspace selects.");
            ui.small("Z Cross    X Circle    A Square    S Triangle");
            ui.small("Q / W   L1 / R1       E / R   L2 / R2     C / V   L3 / R3");
        }
        ui.add_space(4.);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.gamepad, false, "Numeric keypad");
            ui.selectable_value(&mut self.gamepad, true, "Gamepad");
        });
        let choices = if self.gamepad { PAD } else { KEYS };
        if self.gamepad {
            ui.label(self.connected.as_deref().unwrap_or("No gamepad connected"));
            ui.small(if self.system == SystemKind::Nintendo64 {
                "Left stick moves. Right stick controls C buttons."
            } else if self.system == SystemKind::PlayStation2 {
                "Both sticks and the D-pad operate independently."
            } else {
                "The left stick also moves the D-pad."
            });
        } else if self.system == SystemKind::Nintendo64 {
            ui.small("Directions move the stick. Hold a modifier for C or D-pad.");
        } else if matches!(
            self.system,
            SystemKind::PlayStation | SystemKind::PlayStation2
        ) {
            ui.small("Hold Option / Alt with L1 or R1 for L2 or R2.");
        }
        ui.add_space(4.);
        ui.horizontal_wrapped(|ui| {
            ui.weak("Input test");
            let mut idle = true;
            for &source in &self.pressed {
                if matches!(source, Key(_)) != self.gamepad {
                    ui.colored_label(accent, source.label());
                    idle = false;
                }
            }
            if idle {
                ui.weak("Press a key or button");
            }
        });
        ui.add_space(4.);
        if self.gamepad {
            if let Some(sticks) = self.sticks {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(33));
                ui.horizontal_wrapped(|ui| {
                    for (name, (x, y)) in ["Left", "Right"].into_iter().zip(sticks) {
                        let color = if (x, y) == (0, 0) {
                            ui.visuals().weak_text_color()
                        } else {
                            accent
                        };
                        ui.colored_label(
                            color,
                            egui::RichText::new(format!("{name} X{:+4} Y{:+4}", x >> 8, y >> 8))
                                .monospace(),
                        );
                    }
                });
            }
        }
        let dirty = self.draft != self.saved;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(dirty || self.error.is_some(), egui::Button::new("Save"))
                .clicked()
            {
                if let Err(e) = self.save() {
                    self.error = Some(e.to_string());
                }
            }
            if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
                self.revert();
            }
            if ui.button("Reset device").clicked() {
                self.reset_device();
            }
            if self.saved != self.draft {
                ui.weak("Unsaved");
            } else {
                ui.colored_label(accent, self.message);
            }
        });
        if let Some(err) = &self.error {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("{} — {err}", self.path.display()),
            );
        }
        ui.separator();
        ui.small("Selecting an assigned input swaps the two actions.");
        ui.add_space(4.);
        let mut change = None;
        let width = (ui.available_width() - 124.).clamp(122., 205.);
        egui::Grid::new(("controls", self.gamepad))
            .striped(true)
            .min_row_height(25.)
            .spacing([12., 4.])
            .show(ui, |ui| {
                ui.strong("Action");
                ui.strong("Assigned input");
                ui.end_row();
                for &(slot, assigned) in &self.draft.0 {
                    if matches!(slot, Key(_)) == self.gamepad {
                        continue;
                    }
                    let name = action(self.system, slot).unwrap();
                    if self.pressed.contains(&assigned) {
                        ui.colored_label(accent, name);
                    } else {
                        ui.label(name);
                    }
                    egui::ComboBox::from_id_salt(slot.id())
                        .width(width)
                        .selected_text(assigned.label())
                        .show_ui(ui, |ui| {
                            for &(source, label) in choices {
                                if ui.selectable_label(source == assigned, label).clicked() {
                                    change = Some((slot, source));
                                }
                            }
                        });
                    ui.end_row();
                }
            });
        if let Some((slot, source)) = change {
            self.draft.assign(slot, source);
            self.message = "";
            ui.ctx().request_repaint();
        }
        ui.add_space(6.);
        ui.weak("Save before switching tabs or closing with F2 / Esc.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{button_index, InputState};

    #[test]
    fn ps2_legacy_stick_click_bindings_keep_their_actions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ps2.json");
        fs::write(
            &path,
            r#"{"gamepad/Bottom":"gamepad/Left stick click","gamepad/Right":"gamepad/Bottom"}"#,
        )
        .unwrap();
        let c = Controls::open(SystemKind::PlayStation2, path);
        assert!(c.error.is_none());
        assert_eq!(c.saved.get(Button(B::South)), Button(B::LeftStick));
        assert_eq!(c.saved.get(Button(B::LeftStick)), Button(B::East));
        assert_eq!(c.saved.get(Button(B::RightStick)), Button(B::RightStick));
    }

    #[test]
    fn changes_are_per_system_and_only_applied_on_save() {
        let dir = tempfile::tempdir().unwrap();
        for system in revive_core::ALL_SYSTEMS {
            let path = dir.path().join(format!("{}.json", system.storage_dir()));
            let mut c = Controls::open(system, path.clone());
            assert!(!path.exists());
            c.draft.assign(Key(K::Kp5), Key(K::Kp0));
            c.draft.assign(Button(B::South), Button(B::LeftStick));
            assert_eq!(c.saved.get(Key(K::Kp5)), Key(K::Kp5));
            assert_eq!(c.draft.get(Key(K::Kp0)), Key(K::Kp5));
            c.save().unwrap();
            let mut c = Controls::open(system, path);
            assert!(c.error.is_none());
            let f = InputState::default().mapped_frame(system, |key| key == K::Kp0, &c.saved);
            assert!(f.buttons[button_index(V::A)] && !f.buttons[button_index(V::B)]);
            c.reset_device();
            assert_eq!(c.draft.get(Key(K::Kp0)), Key(K::Kp0));
            assert_eq!(c.draft.get(Button(B::South)), Button(B::LeftStick));
            c.revert();
            assert_eq!(c.draft, c.saved);
            c.gamepad = true;
            c.reset_device();
            c.save().unwrap();
            assert_eq!(c.saved.get(Button(B::South)), Button(B::South));
            assert_eq!(c.saved.get(Key(K::Kp0)), Key(K::Kp5));
        }
    }

    #[test]
    fn invalid_or_unwritable_settings_keep_working_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        for bad in [
            "bad",
            r#"{"keypad/5":"keypad/0"}"#,
            r#"{"keypad/5":"gamepad/Right"}"#,
        ] {
            fs::write(&path, bad).unwrap();
            let c = Controls::open(SystemKind::Nes, path.clone());
            assert!(c.error.is_some());
            assert_eq!(c.saved.get(Key(K::Kp5)), Key(K::Kp5));
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
        let mut c = Controls::open(SystemKind::Nes, path.join("blocked.json"));
        c.draft.assign(Key(K::Kp5), Key(K::Kp0));
        assert!(c.save().is_err());
        assert_ne!(c.draft, c.saved);
    }

    #[test]
    #[allow(deprecated)]
    fn both_device_pages_render_for_all_systems() {
        let dir = tempfile::tempdir().unwrap();
        for system in revive_core::ALL_SYSTEMS {
            let mut c = Controls::open(system, dir.path().join("test.json"));
            let ctx = egui::Context::default();
            for gamepad in [false, true] {
                c.gamepad = gamepad;
                let output = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::SidePanel::right("test")
                        .exact_width(300.)
                        .show(ctx, |ui| {
                            c.show(ui);
                        });
                });
                assert!(!output.shapes.is_empty());
            }
        }
    }
}
