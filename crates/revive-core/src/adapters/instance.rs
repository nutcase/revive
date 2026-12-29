use std::path::Path;

use emulator_gb::GbModel;

use super::gameboy::{GameBoyAdapter, GameBoyAdvanceAdapter};
use super::megadrive::MegaDriveAdapter;
use super::n64::N64Adapter;
use super::nes::NesAdapter;
use super::pce::PceAdapter;
use super::ps1::Ps1Adapter;
use super::ps2::Ps2Adapter;
use super::sega8::{MasterSystemAdapter, Sg1000Adapter};
use super::snes::SnesAdapter;
use crate::system::{
    detect_system, AudioSpec, FrameView, MemoryRegion, Result, SystemKind, VirtualButton,
};

pub enum CoreInstance {
    Nes(Box<NesAdapter>),
    Snes(Box<SnesAdapter>),
    Sg1000(Box<Sg1000Adapter>),
    MasterSystem(Box<MasterSystemAdapter>),
    MegaDrive(Box<MegaDriveAdapter>),
    Pce(Box<PceAdapter>),
    PlayStation(Box<Ps1Adapter>),
    PlayStation2(Box<Ps2Adapter>),
    Nintendo64(Box<N64Adapter>),
    GameBoy(Box<GameBoyAdapter>),
    GameBoyAdvance(Box<GameBoyAdvanceAdapter>),
}

impl CoreInstance {
    pub fn load_rom(path: &Path, system: Option<SystemKind>) -> Result<Self> {
        Self::load_rom_with_audio(path, system, true)
    }

    pub fn load_rom_with_audio(
        path: &Path,
        system: Option<SystemKind>,
        audio_enabled: bool,
    ) -> Result<Self> {
        let system = match system {
            Some(system) => system,
            None => detect_system(path)?,
        };

        let mut core = match system {
            SystemKind::PlayStation => Ps1Adapter::load(path).map(Box::new).map(Self::PlayStation),
            SystemKind::PlayStation2 => {
                Ps2Adapter::load(path).map(Box::new).map(Self::PlayStation2)
            }
            SystemKind::Nintendo64 => N64Adapter::load(path).map(Box::new).map(Self::Nintendo64),
            SystemKind::Nes => NesAdapter::load(path).map(Box::new).map(Self::Nes),
            SystemKind::Snes => SnesAdapter::load_with_audio(path, audio_enabled)
                .map(|adapter| Self::Snes(Box::new(adapter))),
            SystemKind::Sg1000 => Sg1000Adapter::load(path).map(Box::new).map(Self::Sg1000),
            SystemKind::MasterSystem => MasterSystemAdapter::load(path)
                .map(Box::new)
                .map(Self::MasterSystem),
            SystemKind::MegaDrive => MegaDriveAdapter::load(path)
                .map(Box::new)
                .map(Self::MegaDrive),
            SystemKind::Pce => PceAdapter::load(path).map(|adapter| Self::Pce(Box::new(adapter))),
            SystemKind::GameBoy => GameBoyAdapter::load(path, GbModel::Dmg, SystemKind::GameBoy)
                .map(Box::new)
                .map(Self::GameBoy),
            SystemKind::GameBoyColor => {
                GameBoyAdapter::load(path, GbModel::Cgb, SystemKind::GameBoyColor)
                    .map(Box::new)
                    .map(Self::GameBoy)
            }
            SystemKind::GameBoyAdvance => GameBoyAdvanceAdapter::load(path)
                .map(|adapter| Self::GameBoyAdvance(Box::new(adapter))),
        }?;
        match &mut core {
            Self::Nes(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::Sg1000(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::MasterSystem(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::MegaDrive(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::Pce(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::PlayStation(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::PlayStation2(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::Nintendo64(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::GameBoy(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::GameBoyAdvance(adapter) => adapter.set_audio_output_enabled(audio_enabled),
            Self::Snes(_) => {} // configured during construction
        }
        Ok(core)
    }

    pub fn system(&self) -> SystemKind {
        match self {
            Self::Nes(_) => SystemKind::Nes,
            Self::Snes(_) => SystemKind::Snes,
            Self::Sg1000(_) => SystemKind::Sg1000,
            Self::MasterSystem(_) => SystemKind::MasterSystem,
            Self::MegaDrive(_) => SystemKind::MegaDrive,
            Self::Pce(_) => SystemKind::Pce,
            Self::PlayStation(_) => SystemKind::PlayStation,
            Self::PlayStation2(_) => SystemKind::PlayStation2,
            Self::Nintendo64(_) => SystemKind::Nintendo64,
            Self::GameBoy(adapter) => adapter.system(),
            Self::GameBoyAdvance(_) => SystemKind::GameBoyAdvance,
        }
    }

    pub fn frame_rate_hz(&self) -> f64 {
        match self {
            Self::PlayStation(adapter) => adapter.frame_rate_hz(),
            Self::Nintendo64(adapter) => adapter.frame_rate_hz(),
            _ => self.system().frame_rate_hz(),
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Nes(adapter) => adapter.title(),
            Self::Snes(adapter) => adapter.title(),
            Self::Sg1000(adapter) => adapter.title(),
            Self::MasterSystem(adapter) => adapter.title(),
            Self::MegaDrive(adapter) => adapter.title(),
            Self::Pce(adapter) => adapter.title(),
            Self::PlayStation(adapter) => adapter.title(),
            Self::PlayStation2(adapter) => adapter.title(),
            Self::Nintendo64(adapter) => adapter.title(),
            Self::GameBoy(adapter) => adapter.title(),
            Self::GameBoyAdvance(adapter) => adapter.title(),
        }
    }

    pub fn step_frame(&mut self) -> Result<()> {
        match self {
            Self::Nes(adapter) => adapter.step_frame(),
            Self::Snes(adapter) => adapter.step_frame(),
            Self::Sg1000(adapter) => adapter.step_frame(),
            Self::MasterSystem(adapter) => adapter.step_frame(),
            Self::MegaDrive(adapter) => adapter.step_frame(),
            Self::Pce(adapter) => adapter.step_frame(),
            Self::PlayStation(adapter) => adapter.step_frame(),
            Self::PlayStation2(adapter) => adapter.step_frame(),
            Self::Nintendo64(adapter) => adapter.step_frame(),
            Self::GameBoy(adapter) => adapter.step_frame(),
            Self::GameBoyAdvance(adapter) => adapter.step_frame(),
        }
    }

    pub fn frame(&mut self) -> FrameView<'_> {
        match self {
            Self::Nes(adapter) => adapter.frame(),
            Self::Snes(adapter) => adapter.frame(),
            Self::Sg1000(adapter) => adapter.frame(),
            Self::MasterSystem(adapter) => adapter.frame(),
            Self::MegaDrive(adapter) => adapter.frame(),
            Self::Pce(adapter) => adapter.frame(),
            Self::PlayStation(adapter) => adapter.frame(),
            Self::PlayStation2(adapter) => adapter.frame(),
            Self::Nintendo64(adapter) => adapter.frame(),
            Self::GameBoy(adapter) => adapter.frame(),
            Self::GameBoyAdvance(adapter) => adapter.frame(),
        }
    }

    pub fn audio_spec(&self) -> AudioSpec {
        match self {
            Self::Nes(adapter) => adapter.audio_spec(),
            Self::Snes(adapter) => adapter.audio_spec(),
            Self::Sg1000(adapter) => adapter.audio_spec(),
            Self::MasterSystem(adapter) => adapter.audio_spec(),
            Self::MegaDrive(adapter) => adapter.audio_spec(),
            Self::Pce(adapter) => adapter.audio_spec(),
            Self::PlayStation(adapter) => adapter.audio_spec(),
            Self::PlayStation2(_) => super::common::fixed_audio_spec(48_000, 2),
            Self::Nintendo64(adapter) => adapter.audio_spec(),
            Self::GameBoy(adapter) => adapter.audio_spec(),
            Self::GameBoyAdvance(adapter) => adapter.audio_spec(),
        }
    }

    pub fn configure_audio_output(&mut self, sample_rate_hz: u32) {
        match self {
            Self::Nes(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::Snes(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::Sg1000(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::MasterSystem(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::MegaDrive(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::Pce(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::PlayStation(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::PlayStation2(_) => {}
            Self::Nintendo64(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::GameBoy(adapter) => adapter.configure_audio_output(sample_rate_hz),
            Self::GameBoyAdvance(adapter) => adapter.configure_audio_output(sample_rate_hz),
        }
    }

    pub fn drain_audio_i16(&mut self, out: &mut Vec<i16>) {
        match self {
            Self::Nes(adapter) => adapter.drain_audio_i16(out),
            Self::Snes(adapter) => adapter.drain_audio_i16(out),
            Self::Sg1000(adapter) => adapter.drain_audio_i16(out),
            Self::MasterSystem(adapter) => adapter.drain_audio_i16(out),
            Self::MegaDrive(adapter) => adapter.drain_audio_i16(out),
            Self::Pce(adapter) => adapter.drain_audio_i16(out),
            Self::PlayStation(adapter) => adapter.drain_audio_i16(out),
            Self::PlayStation2(adapter) => adapter.drain_audio_i16(out),
            Self::Nintendo64(adapter) => adapter.drain_audio_i16(out),
            Self::GameBoy(adapter) => adapter.drain_audio_i16(out),
            Self::GameBoyAdvance(adapter) => adapter.drain_audio_i16(out),
        }
    }

    pub fn set_button(&mut self, player: u8, button: VirtualButton, pressed: bool) {
        match self {
            Self::Nes(adapter) => adapter.set_button(player, button, pressed),
            Self::Snes(adapter) => adapter.set_button(player, button, pressed),
            Self::Sg1000(adapter) => adapter.set_button(player, button, pressed),
            Self::MasterSystem(adapter) => adapter.set_button(player, button, pressed),
            Self::MegaDrive(adapter) => adapter.set_button(player, button, pressed),
            Self::Pce(adapter) => adapter.set_button(player, button, pressed),
            Self::PlayStation(adapter) => adapter.set_button(player, button, pressed),
            Self::PlayStation2(adapter) => adapter.set_button(player, button, pressed),
            Self::Nintendo64(adapter) => adapter.set_button(player, button, pressed),
            Self::GameBoy(adapter) => adapter.set_button(player, button, pressed),
            Self::GameBoyAdvance(adapter) => adapter.set_button(player, button, pressed),
        }
    }

    pub fn set_stick(&mut self, player: u8, x: i16, y: i16) {
        match self {
            Self::Nes(adapter) => adapter.set_stick(player, x, y),
            Self::Snes(adapter) => adapter.set_stick(player, x, y),
            Self::Sg1000(adapter) => adapter.set_stick(player, x, y),
            Self::MasterSystem(adapter) => adapter.set_stick(player, x, y),
            Self::MegaDrive(adapter) => adapter.set_stick(player, x, y),
            Self::Pce(adapter) => adapter.set_stick(player, x, y),
            Self::PlayStation(adapter) => adapter.set_stick(player, x, y),
            Self::PlayStation2(adapter) => adapter.set_stick(player, x, y),
            Self::Nintendo64(adapter) => adapter.set_stick(player, x, y),
            Self::GameBoy(adapter) => adapter.set_stick(player, x, y),
            Self::GameBoyAdvance(adapter) => adapter.set_stick(player, x, y),
        }
    }

    pub fn memory_regions(&self) -> Vec<MemoryRegion> {
        match self {
            Self::Nes(adapter) => adapter.memory_regions(),
            Self::Snes(adapter) => adapter.memory_regions(),
            Self::Sg1000(adapter) => adapter.memory_regions(),
            Self::MasterSystem(adapter) => adapter.memory_regions(),
            Self::MegaDrive(adapter) => adapter.memory_regions(),
            Self::Pce(adapter) => adapter.memory_regions(),
            Self::PlayStation(adapter) => adapter.memory_regions(),
            Self::PlayStation2(adapter) => adapter.memory_regions(),
            Self::Nintendo64(adapter) => adapter.memory_regions(),
            Self::GameBoy(adapter) => adapter.memory_regions(),
            Self::GameBoyAdvance(adapter) => adapter.memory_regions(),
        }
    }

    pub fn read_memory(&self, region_id: &str) -> Option<&[u8]> {
        match self {
            Self::Nes(adapter) => adapter.read_memory(region_id),
            Self::Snes(adapter) => adapter.read_memory(region_id),
            Self::Sg1000(adapter) => adapter.read_memory(region_id),
            Self::MasterSystem(adapter) => adapter.read_memory(region_id),
            Self::MegaDrive(adapter) => adapter.read_memory(region_id),
            Self::Pce(adapter) => adapter.read_memory(region_id),
            Self::PlayStation(adapter) => adapter.read_memory(region_id),
            Self::PlayStation2(adapter) => adapter.read_memory(region_id),
            Self::Nintendo64(adapter) => adapter.read_memory(region_id),
            Self::GameBoy(adapter) => adapter.read_memory(region_id),
            Self::GameBoyAdvance(adapter) => adapter.read_memory(region_id),
        }
    }

    pub fn write_memory_byte(&mut self, region_id: &str, offset: usize, value: u8) -> bool {
        match self {
            Self::Nes(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::Snes(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::Sg1000(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::MasterSystem(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::MegaDrive(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::Pce(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::PlayStation(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::PlayStation2(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::Nintendo64(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::GameBoy(adapter) => adapter.write_memory_byte(region_id, offset, value),
            Self::GameBoyAdvance(adapter) => adapter.write_memory_byte(region_id, offset, value),
        }
    }

    pub fn save_state_to_slot(&mut self, slot: u8) -> Result<()> {
        match self {
            Self::Nes(adapter) => adapter.save_state_to_slot(slot),
            Self::Snes(adapter) => adapter.save_state_to_slot(slot),
            Self::Sg1000(adapter) => adapter.save_state_to_slot(slot),
            Self::MasterSystem(adapter) => adapter.save_state_to_slot(slot),
            Self::MegaDrive(adapter) => adapter.save_state_to_slot(slot),
            Self::Pce(adapter) => adapter.save_state_to_slot(slot),
            Self::PlayStation(adapter) => adapter.save_state_to_slot(slot),
            Self::PlayStation2(adapter) => adapter.save_state_to_slot(slot),
            Self::Nintendo64(adapter) => adapter.save_state_to_slot(slot),
            Self::GameBoy(adapter) => adapter.save_state_to_slot(slot),
            Self::GameBoyAdvance(adapter) => adapter.save_state_to_slot(slot),
        }
    }

    pub fn load_state_from_slot(&mut self, slot: u8) -> Result<()> {
        match self {
            Self::Nes(adapter) => adapter.load_state_from_slot(slot),
            Self::Snes(adapter) => adapter.load_state_from_slot(slot),
            Self::Sg1000(adapter) => adapter.load_state_from_slot(slot),
            Self::MasterSystem(adapter) => adapter.load_state_from_slot(slot),
            Self::MegaDrive(adapter) => adapter.load_state_from_slot(slot),
            Self::Pce(adapter) => adapter.load_state_from_slot(slot),
            Self::PlayStation(adapter) => adapter.load_state_from_slot(slot),
            Self::PlayStation2(adapter) => adapter.load_state_from_slot(slot),
            Self::Nintendo64(adapter) => adapter.load_state_from_slot(slot),
            Self::GameBoy(adapter) => adapter.load_state_from_slot(slot),
            Self::GameBoyAdvance(adapter) => adapter.load_state_from_slot(slot),
        }
    }

    pub fn flush_persistent_save(&mut self) -> Result<()> {
        match self {
            Self::Nes(adapter) => adapter.flush_persistent_save(),
            Self::Snes(adapter) => adapter.flush_persistent_save(),
            Self::Sg1000(adapter) => adapter.flush_persistent_save(),
            Self::MasterSystem(adapter) => adapter.flush_persistent_save(),
            Self::MegaDrive(adapter) => adapter.flush_persistent_save(),
            Self::Pce(adapter) => adapter.flush_persistent_save(),
            Self::PlayStation(adapter) => adapter.flush_persistent_save(),
            Self::PlayStation2(adapter) => adapter.flush_persistent_save(),
            Self::Nintendo64(adapter) => adapter.flush_persistent_save(),
            Self::GameBoy(adapter) => adapter.flush_persistent_save(),
            Self::GameBoyAdvance(adapter) => adapter.flush_persistent_save(),
        }
    }
}
