//! Versioned snapshots. Mounted media and pending host audio live outside
//! the snapshot. Only commit a decoded candidate after all validation.
use super::{Machine, RAM_BYTES, card::Volume};
use bincode::Options;
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use sha2::{Digest, Sha256};
use std::io::Read;

const LIMIT: u64 = 80 * 1024 * 1024;
pub const CARD_LIMIT: u64 = 10 * 1024 * 1024;
const CARD: &[u8; 8] = b"RVPS2MC1";
const STATE_V1: &[u8; 8] = b"RVPS2ST1";
const STATE_V2: &[u8; 8] = b"RVPS2ST2";
const STATE: &[u8; 8] = b"RVPS2ST3";

// Serde treats a Vec<u8> as millions of single-value writes. Pass large
// memory windows to the compressor as contiguous slices instead.
pub(super) mod bytes {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(data)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        <&[u8]>::deserialize(d).map(<[u8]>::to_vec)
    }
}

impl Machine {
    pub fn save_state(&self) -> Result<Vec<u8>, String> {
        let mut header = STATE.to_vec();
        header.extend_from_slice(&Sha256::digest(&self.mem.rom));
        let mut stream = ZlibEncoder::new(header, Compression::fast());
        bincode::options()
            .with_limit(LIMIT)
            .serialize_into(
                &mut stream,
                &(
                    (
                        self,
                        &self.vu0,
                        &self.io.spr,
                        &self.io.vif1,
                        self.gs.busdir,
                        self.gs.frame,
                        self.iop.as_ref().map(|i| &i.drive.sub),
                    ),
                    self.fpu_acc,
                    (&self.io.setup, &self.io.vif0),
                    self.cop0.counters,
                    self.vu0.random,
                    self.vu0.acc,
                    self.vu0.q,
                    &self.gs.strip,
                    self.gs.blend(),
                    self.iop
                        .as_ref()
                        .map(|i| (&i.sound.spu, i.timer4, &i.sio2.pad, i.sio2.dma)),
                ),
            )
            .map_err(|e| e.to_string())?;
        stream.finish().map_err(|e| e.to_string())
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() < 40
            || !(data.starts_with(STATE)
                || data.starts_with(STATE_V2)
                || data.starts_with(STATE_V1))
            || data[8..40] != Sha256::digest(&self.mem.rom)[..]
        {
            return Err("Incompatible PS2 state or BIOS".into());
        }
        let mut stream = ZlibDecoder::new(&data[40..]);
        let mut raw = Vec::new();
        (&mut stream)
            .take(LIMIT + 1)
            .read_to_end(&mut raw)
            .map_err(|e| e.to_string())?;
        if raw.len() > LIMIT as usize || stream.total_in() != data.len() as u64 - 40 {
            return Err("Invalid PS2 state length".into());
        }
        let codec = bincode::options().with_limit(LIMIT);
        let mut next: Self = if data.starts_with(STATE_V1) {
            codec.deserialize(&raw).map_err(|e| e.to_string())?
        } else {
            // Version 3 extends the v2 body without changing any embedded
            // layouts, so older snapshots restore with reset peripheral state.
            let (body, acc, setup, counters, random, vu_acc, q, strip, blend, devices) =
                if data.starts_with(STATE_V2) {
                    let body = codec.deserialize(&raw).map_err(|e| e.to_string())?;
                    (
                        body,
                        0,
                        Default::default(),
                        [0; 2],
                        0,
                        0,
                        0,
                        Vec::new(),
                        [0; 2],
                        None,
                    )
                } else {
                    codec.deserialize(&raw).map_err(|e| e.to_string())?
                };
            let (mut machine, vu0, spr, vif1, busdir, frame, sub): (
                Self,
                _,
                _,
                _,
                _,
                _,
                Option<_>,
            ) = body;
            machine.fpu_acc = acc;
            (machine.io.setup, machine.io.vif0) = setup;
            machine.cop0.counters = counters;
            machine.vu0 = vu0;
            machine.vu0.random = random;
            machine.vu0.acc = vu_acc;
            machine.vu0.q = q;
            machine.gs.strip = strip;
            machine.gs.set_blend(blend);
            if data.starts_with(STATE) {
                match (&mut machine.iop, devices) {
                    (Some(iop), Some((spu, timer, pad, dma))) => {
                        iop.sound.spu = spu;
                        iop.timer4 = timer;
                        iop.sio2.pad = pad;
                        iop.sio2.dma = dma;
                    }
                    (None, None) => (),
                    _ => return Err("Invalid IOP state".into()),
                }
            }
            machine.io.spr = spr;
            machine.io.vif1 = vif1;
            machine.gs.busdir = busdir;
            machine.gs.frame = frame;
            match (&mut machine.iop, sub) {
                (Some(iop), Some(sub)) => iop.drive.sub = sub,
                (None, None) => (),
                _ => return Err("Invalid CDVD state".into()),
            }
            machine
        };
        if next.mem.ram.len() != RAM_BYTES
            || next.mem.iop_ram.len() != 0x200000
            || next.mem.scratch.len() != 0x4000
            || next.phase >= 8
            || !next.io.setup.iter().enumerate().all(|(i, v)| v.valid(i))
            || !next.gs.valid()
            || !next.cop0.valid()
            || next.iop.is_some() != self.iop.is_some()
            || next.iop.as_ref().is_some_and(|i| !i.valid())
        {
            return Err("Invalid PS2 machine state".into());
        }
        next.mem.rom = std::mem::take(&mut self.mem.rom);
        if let (Some(old), Some(new)) = (&mut self.iop, &mut next.iop) {
            new.drive.disc = old.drive.disc.take();
            new.sound.set_muted(old.sound.muted());
            new.card.volume = std::mem::take(&mut old.card.volume);
        }
        *self = next;
        Ok(())
    }
    pub fn card_dirty(&self) -> bool {
        self.iop.as_ref().is_some_and(|i| i.card.volume.dirty)
    }
    pub fn card_flushed(&mut self) {
        if let Some(i) = &mut self.iop {
            i.card.volume.dirty = false;
        }
    }
    pub fn export_card(&self) -> Result<Vec<u8>, String> {
        let volume = &self.iop.as_ref().ok_or("IOP is not running")?.card.volume;
        let payload = bincode::options()
            .with_limit(CARD_LIMIT - 40)
            .serialize(volume)
            .map_err(|e| e.to_string())?;
        let mut data = CARD.to_vec();
        data.extend_from_slice(&Sha256::digest(&payload));
        data.extend(payload);
        Ok(data)
    }
    pub fn import_card(&mut self, data: &[u8]) -> Result<(), String> {
        if !(40..=CARD_LIMIT as usize).contains(&data.len())
            || !data.starts_with(CARD)
            || data[8..40] != Sha256::digest(&data[40..])[..]
        {
            return Err("Damaged or unsupported PS2 card".into());
        }
        let volume: Volume = bincode::options()
            .with_limit(CARD_LIMIT)
            .deserialize(&data[40..])
            .map_err(|e| e.to_string())?;
        if !volume.valid() {
            return Err("Invalid PS2 card contents".into());
        }
        let iop = self.iop.as_mut().ok_or("IOP is not running")?;
        iop.card = Default::default();
        iop.card.volume = volume;
        Ok(())
    }
}
