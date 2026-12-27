use crate::slots::Slots;
use std::path::Path;

use nes_emulator::Nes;

use super::common::write_byte;
use crate::paths::rom_stem;
use crate::system::{AudioSpec, FrameView, MemoryRegion, PixelFormat, Result, VirtualButton};
use crate::SystemKind;

pub struct NesAdapter {
    nes: Nes,
    slots: Slots,
    audio_output_enabled: bool,
    title: String,
    controllers: [u8; 2],
    audio_sample_rate_hz: u32,
    audio_scratch: Vec<f32>,
}

impl NesAdapter {
    pub fn load(path: &Path) -> Result<Self> {
        let path_str = path
            .to_str()
            .ok_or_else(|| format!("ROM path is not valid UTF-8: {}", path.display()))?;
        let mut nes = Nes::new();
        let rom = std::fs::read(path).map_err(|e| e.to_string())?;
        let slots = Slots::new(SystemKind::Nes, path, &rom);
        nes.load_rom_bytes(path_str, &rom)
            .map_err(|e| e.to_string())?;
        if let Some(size) = nes.battery_size() {
            if let Some(data) = slots.read_battery("sav", &[size])? {
                nes.load_battery(data).map_err(|e| e.to_string())?;
            }
        }
        Ok(Self {
            nes,
            slots,
            audio_output_enabled: true,
            title: rom_stem(path),
            controllers: [0, 0],
            audio_sample_rate_hz: 44_100,
            audio_scratch: Vec::new(),
        })
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn set_audio_output_enabled(&mut self, enabled: bool) {
        self.audio_output_enabled = enabled;
        self.nes.set_audio_output_enabled(enabled);
    }

    pub fn step_frame(&mut self) -> Result<()> {
        self.nes.set_audio_output_enabled(self.audio_output_enabled);
        const MAX_STEPS_PER_FRAME: usize = 50_000;
        for _ in 0..MAX_STEPS_PER_FRAME {
            if self.nes.step() {
                self.slots.frame_advanced();
                return Ok(());
            }
        }
        Err("NES frame did not complete before step limit".to_string())
    }

    pub fn frame(&self) -> FrameView<'_> {
        if let Some(frame) = self.slots.restored_frame() {
            return frame;
        }
        FrameView {
            width: 256,
            height: 240,
            format: PixelFormat::Rgb24,
            data: self.nes.get_frame_buffer(),
        }
    }

    pub fn audio_spec(&self) -> AudioSpec {
        AudioSpec {
            sample_rate_hz: self.audio_sample_rate_hz,
            channels: 2,
        }
    }

    pub fn configure_audio_output(&mut self, sample_rate_hz: u32) {
        self.audio_sample_rate_hz = sample_rate_hz;
    }

    pub fn drain_audio_i16(&mut self, out: &mut Vec<i16>) {
        out.clear();
        self.nes.get_audio_buffer_into(&mut self.audio_scratch);
        out.reserve(self.audio_scratch.len() * 2);
        for sample in self.audio_scratch.drain(..) {
            let value = f32_to_i16(sample);
            out.push(value);
            out.push(value);
        }
    }

    pub fn set_stick(&mut self, _player: u8, _x: i16, _y: i16) {}

    pub fn set_button(&mut self, player: u8, button: VirtualButton, pressed: bool) {
        let Some(mask) = nes_button_mask(button) else {
            return;
        };
        let index = match player {
            1 => 0,
            2 => 1,
            _ => return,
        };
        if pressed {
            self.controllers[index] |= mask;
        } else {
            self.controllers[index] &= !mask;
        }
        self.nes.set_controller(self.controllers[0]);
        self.nes.set_controller2(self.controllers[1]);
    }

    pub fn memory_regions(&self) -> Vec<MemoryRegion> {
        let mut regions = vec![MemoryRegion {
            id: "cpu_ram",
            label: "CPU RAM",
            len: self.nes.ram().len(),
            writable: true,
        }];
        if let Some(prg_ram) = self.nes.prg_ram() {
            regions.push(MemoryRegion {
                id: "prg_ram",
                label: "PRG RAM / SRAM",
                len: prg_ram.len(),
                writable: true,
            });
        }
        regions
    }

    pub fn read_memory(&self, region_id: &str) -> Option<&[u8]> {
        match region_id {
            "cpu_ram" => Some(self.nes.ram()),
            "prg_ram" => self.nes.prg_ram(),
            _ => None,
        }
    }

    pub fn write_memory_byte(&mut self, region_id: &str, offset: usize, value: u8) -> bool {
        match region_id {
            "cpu_ram" => write_byte(self.nes.ram_mut(), offset, value),
            "prg_ram" => self
                .nes
                .prg_ram_mut()
                .map(|ram| write_byte(ram, offset, value))
                .unwrap_or(false),
            _ => false,
        }
    }

    pub fn save_state_to_slot(&mut self, slot: u8) -> Result<()> {
        let data = self.nes.save_state_bytes().map_err(|e| e.to_string())?;
        self.slots.save(slot, &data, Some(self.frame()))
    }

    pub fn load_state_from_slot(&mut self, slot: u8) -> Result<()> {
        self.slots.load(slot, |data| {
            self.nes.load_state_bytes(data).map_err(|e| e.to_string())
        })
    }

    pub fn flush_persistent_save(&mut self) -> Result<()> {
        self.slots
            .write_battery("sav", self.nes.battery_data().as_deref())
    }
}
fn f32_to_i16(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
}

fn nes_button_mask(button: VirtualButton) -> Option<u8> {
    match button {
        VirtualButton::A => Some(0x01),
        VirtualButton::B => Some(0x02),
        VirtualButton::Select => Some(0x04),
        VirtualButton::Start => Some(0x08),
        VirtualButton::Up => Some(0x10),
        VirtualButton::Down => Some(0x20),
        VirtualButton::Left => Some(0x40),
        VirtualButton::Right => Some(0x80),
        _ => None,
    }
}
