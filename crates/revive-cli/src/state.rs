use revive_core::{CoreInstance, SystemKind};
use sdl3::keyboard::{Keycode, Mod, Scancode};

use crate::hud::HudToast;

#[cfg(target_os = "macos")]
pub(crate) const RECOVERY_KEY: &str = "Cmd+0";
#[cfg(not(target_os = "macos"))]
pub(crate) const RECOVERY_KEY: &str = "Ctrl+0";

pub(crate) fn handle_state_key(
    core: &mut CoreInstance,
    key: Keycode,
    scancode: Option<Scancode>,
    keymod: Mod,
    hud_toast: &mut HudToast,
) -> bool {
    let Some((slot, save)) = state_key_binding(core.system(), key, scancode, keymod) else {
        return false;
    };
    if slot == 0 {
        let CoreInstance::PlayStation2(ps2) = core else {
            return false;
        };
        match ps2.load_recovery_state() {
            Ok(()) => {
                println!("Loaded PS2 recovery state");
                hud_toast.show("Loaded recovery state");
            }
            Err(err) => {
                eprintln!("Failed to load PS2 recovery state: {err}");
                hud_toast.show(if err.starts_with("no saved state file found") {
                    "No recovery state"
                } else {
                    "Recovery load failed"
                });
            }
        }
        return true;
    }
    if !core.system().supports_save_state() {
        let system = core.system().label();
        eprintln!("save states are not available for {system}");
        hud_toast.show(format!("{system} states unavailable"));
        return true;
    }
    if save {
        match core.save_state_to_slot(slot) {
            Ok(()) => {
                println!("Saved state slot {slot}");
                hud_toast.show(format!("Saved slot {slot}"));
            }
            Err(err) => {
                eprintln!("failed to save state slot {slot}: {err}");
                hud_toast.show(format!("Save slot {slot} failed"));
            }
        }
    } else {
        match core.load_state_from_slot(slot) {
            Ok(()) => {
                println!("Loaded state slot {slot}");
                hud_toast.show(format!("Loaded slot {slot}"));
            }
            Err(err) if err.starts_with("no saved state file found") => {
                eprintln!("state slot {slot} is empty: {err}");
                hud_toast.show(format!("Slot {slot} empty"));
            }
            Err(err) => {
                eprintln!("failed to load state slot {slot}: {err}");
                hud_toast.show(format!("Load slot {slot} failed"));
            }
        }
    }
    true
}

fn state_key_binding(
    system: SystemKind,
    key: Keycode,
    scancode: Option<Scancode>,
    keymod: Mod,
) -> Option<(u8, bool)> {
    if !state_command_modifier(keymod) {
        return None;
    }

    let slot = match scancode {
        Some(Scancode::_0 | Scancode::Kp0) => 0,
        Some(Scancode::_1 | Scancode::Kp1) => 1,
        Some(Scancode::_2 | Scancode::Kp2) => 2,
        Some(Scancode::_3 | Scancode::Kp3) => 3,
        Some(Scancode::_4 | Scancode::Kp4) => 4,
        Some(Scancode::_5 | Scancode::Kp5) => 5,
        Some(Scancode::_6 | Scancode::Kp6) => 6,
        Some(Scancode::_7 | Scancode::Kp7) => 7,
        Some(Scancode::_8 | Scancode::Kp8) => 8,
        Some(Scancode::_9 | Scancode::Kp9) => 9,
        _ => match key {
            Keycode::_0 | Keycode::Kp0 => 0,
            Keycode::_1 | Keycode::Kp1 => 1,
            Keycode::_2 | Keycode::Kp2 => 2,
            Keycode::_3 | Keycode::Kp3 => 3,
            Keycode::_4 | Keycode::Kp4 => 4,
            Keycode::_5 | Keycode::Kp5 => 5,
            Keycode::_6 | Keycode::Kp6 => 6,
            Keycode::_7 | Keycode::Kp7 => 7,
            Keycode::_8 | Keycode::Kp8 => 8,
            Keycode::_9 | Keycode::Kp9 => 9,
            _ => return None,
        },
    };
    let save = state_save_modifier(keymod);
    if slot == 0 && (system != SystemKind::PlayStation2 || save) {
        return None;
    }
    Some((slot, save))
}

fn state_command_modifier(keymod: Mod) -> bool {
    state_primary_modifier(keymod)
}

#[cfg(target_os = "macos")]
fn state_primary_modifier(keymod: Mod) -> bool {
    keymod.intersects(Mod::LGUIMOD | Mod::RGUIMOD)
}

#[cfg(not(target_os = "macos"))]
fn state_primary_modifier(keymod: Mod) -> bool {
    keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
}

fn state_save_modifier(keymod: Mod) -> bool {
    keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD)
}

#[cfg(target_os = "macos")]
pub(crate) fn state_key_help(system: SystemKind) -> &'static str {
    if system.supports_save_state() {
        "Cmd+1..9 load, Cmd+Shift+1..9 save"
    } else {
        "not available for this system"
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn state_key_help(system: SystemKind) -> &'static str {
    if system.supports_save_state() {
        "Ctrl+1..9 load, Ctrl+Shift+1..9 save"
    } else {
        "not available for this system"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_is_ps2_only_and_load_only() {
        let command = if cfg!(target_os = "macos") {
            Mod::LGUIMOD
        } else {
            Mod::LCTRLMOD
        };
        for (key, code) in [
            (Keycode::_0, None),
            (Keycode::Insert, Some(Scancode::Kp0)),
            (Keycode::Kp0, None),
        ] {
            let bind = |system, mods| state_key_binding(system, key, code, mods);
            assert_eq!(bind(SystemKind::PlayStation2, command), Some((0, false)));
            assert_eq!(
                bind(SystemKind::PlayStation2, command | Mod::LSHIFTMOD),
                None
            );
            assert_eq!(bind(SystemKind::PlayStation2, Mod::NOMOD), None);
            assert_eq!(bind(SystemKind::PlayStation, command), None);
        }
    }

    #[test]
    fn keypad_numbers_only_select_slots_with_command() {
        #[cfg(target_os = "macos")]
        let command = Mod::LGUIMOD;
        #[cfg(not(target_os = "macos"))]
        let command = Mod::LCTRLMOD;
        for (i, code) in [
            Scancode::Kp1,
            Scancode::Kp2,
            Scancode::Kp3,
            Scancode::Kp4,
            Scancode::Kp5,
            Scancode::Kp6,
            Scancode::Kp7,
            Scancode::Kp8,
            Scancode::Kp9,
        ]
        .into_iter()
        .enumerate()
        {
            let slot = i as u8 + 1;
            // A transformed SDL keycode must not override the physical key.
            let binding =
                |mods| state_key_binding(SystemKind::PlayStation2, Keycode::Down, Some(code), mods);
            assert_eq!(binding(Mod::NOMOD), None);
            assert_eq!(binding(command), Some((slot, false)));
            assert_eq!(binding(command | Mod::RSHIFTMOD), Some((slot, true)));
        }
    }
}
