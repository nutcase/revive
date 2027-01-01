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
const STATE_V3: &[u8; 8] = b"RVPS2ST3";
const STATE_V4: &[u8; 8] = b"RVPS2ST4";
const STATE_V5: &[u8; 8] = b"RVPS2ST5";
const STATE_V6: &[u8; 8] = b"RVPS2ST6";
const STATE_V7: &[u8; 8] = b"RVPS2ST7";
const STATE_V8: &[u8; 8] = b"RVPS2ST8";
const STATE_V9: &[u8; 8] = b"RVPS2ST9";
const STATE_V10: &[u8; 8] = b"RVPS2STA";
const STATE_V11: &[u8; 8] = b"RVPS2STB";
const STATE_V12: &[u8; 8] = b"RVPS2STC";
const STATE: &[u8; 8] = b"RVPS2STD";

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

type StripData = [([u32; 3], u32); 2];

// Keep the v3 layout intact. The v4 suffix is serialized by reference
// above the compressor so that saving never clones large device buffers.
#[derive(serde::Deserialize)]
struct DevicesV4 {
    ipu: crate::ipu::Ipu,
    units: [(crate::vu1::Vu1, crate::vu0::Control); 2],
    control: crate::vu0::Control,
    gs: (u64, [u32; 3], bool, std::collections::BTreeMap<u16, u16>),
    stream: Option<[u32; 2]>,
    flags: (u16, [u16; 2]),
    raster: (u64, [u64; 2], crate::gs::Depth, StripData),
    stick: [i16; 2],
}

impl Machine {
    pub fn save_state(&mut self) -> Result<Vec<u8>, String> {
        self.sync_graphics()?;
        if let Some(iop) = &mut self.iop {
            iop.sound.sync_mixer();
        }
        let mut header = STATE.to_vec();
        header.extend_from_slice(&Sha256::digest(&self.mem.rom));
        let mut stream = ZlibEncoder::new(header, Compression::fast());
        let mut vertices = StripData::default();
        let mut fog_vertices = [0; 2];
        for (i, v) in self.gs.strip.iter().take(2).enumerate() {
            vertices[i] = (v.stq, v.z);
            fog_vertices[i] = v.fog;
        }
        bincode::options()
            .with_limit(LIMIT)
            .serialize_into(
                &mut stream,
                &(
                    (
                        (
                            &*self,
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
                    (
                        &self.io.ipu,
                        self.io.setup.each_ref().map(|s| (&s.vu, s.vu.vf.control())),
                        self.vu0.control(),
                        (
                            self.gs.trxpos,
                            self.gs.stq,
                            false, // Legacy per-field scan flag in DevicesV4.
                            &self.gs.state.pitches,
                        ),
                        self.iop.as_ref().map(|i| i.sound.stream0),
                        (
                            self.vu0.status,
                            self.io.setup.each_ref().map(|s| s.vu.vf.status),
                        ),
                        (
                            self.gs.state.tex1,
                            self.gs.state.clamp,
                            &self.gs.state.depth,
                            vertices,
                        ),
                        self.iop.as_ref().map(|i| i.sio2.stick).unwrap_or_default(),
                    ),
                    self.iop.as_ref().map(|i| &i.sound.voices),
                    self.iop
                        .as_ref()
                        .map(|i| i.card.write_targets())
                        .unwrap_or_default(),
                    self.gs.state.filter,
                    (self.gs.state.fog_color, self.gs.state.fog, fog_vertices),
                    self.iop.as_ref().map(|i| &i.sound.voices.effects),
                    self.iop
                        .as_ref()
                        .map(|i| i.sio2.right_stick)
                        .unwrap_or_default(),
                    self.iop.as_ref().map_or(&[][..], |i| i.card.cwd.as_slice()),
                    self.iop.as_ref().map_or(0, |i| i.drive.sector_wait),
                    (
                        [self.io.vif0.stack, self.io.vif1.stack],
                        self.io.setup.each_ref().map(|s| &s.registers),
                    ),
                ),
            )
            .map_err(|e| e.to_string())?;
        stream.finish().map_err(|e| e.to_string())
    }

    /// Best effort after an execution fault. A failed instruction can leave
    /// incomplete device state. Never publish a snapshot our loader rejects.
    pub fn save_recovery_state(&mut self) -> Result<Vec<u8>, String> {
        let data = self.save_state()?;
        self.decode_state(&data)?;
        Ok(data)
    }

    fn decode_state(&self, data: &[u8]) -> Result<(Self, crate::card::WriteTargets), String> {
        let has_stacks = data.starts_with(STATE);
        let has_wait = has_stacks || data.starts_with(STATE_V12);
        let has_cwd = has_wait || data.starts_with(STATE_V11);
        let has_axes = has_cwd || data.starts_with(STATE_V10);
        let has_effects = has_axes || data.starts_with(STATE_V9);
        let has_targets = has_effects
            || data.starts_with(STATE_V8)
            || data.starts_with(STATE_V7)
            || data.starts_with(STATE_V6);
        let has_voices = has_targets || data.starts_with(STATE_V5);
        if data.len() < 40
            || !(has_voices
                || data.starts_with(STATE_V4)
                || data.starts_with(STATE_V3)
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
        let mut write_targets = Default::default();
        let mut next: Self = if data.starts_with(STATE_V1) {
            codec.deserialize(&raw).map_err(|e| e.to_string())?
        } else {
            // Version 3 extends the v2 body without changing any embedded
            // layouts, so older snapshots restore with reset peripheral state.
            let mut extra: Option<DevicesV4> = None;
            let mut filter = [0; 2];
            let mut fog = ([0u8; 3], 0u8, [0u8; 2]);
            let mut voices = None;
            let mut effects = None;
            let mut right_stick = [0; 2];
            let mut sector_wait = 0;
            let mut stacks = [[0; 2]; 2];
            let mut vif_registers = Default::default();
            let mut cwd: &[u8] = &[];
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
                } else if has_targets {
                    let (body, ext, audio, targets) = if has_effects {
                        let (body, ext, audio, targets, tex1, gs_fog, dsp) = if has_axes {
                            let (v9, axes) = if has_cwd {
                                let (v10, path) = if has_wait {
                                    let (v11, wait) = if has_stacks {
                                        let (v12, addresses) =
                                            codec.deserialize(&raw).map_err(|e| e.to_string())?;
                                        (stacks, vif_registers) = addresses;
                                        v12
                                    } else {
                                        codec.deserialize(&raw).map_err(|e| e.to_string())?
                                    };
                                    sector_wait = wait;
                                    v11
                                } else {
                                    codec.deserialize(&raw).map_err(|e| e.to_string())?
                                };
                                cwd = path;
                                v10
                            } else {
                                codec.deserialize(&raw).map_err(|e| e.to_string())?
                            };
                            right_stick = axes;
                            v9
                        } else {
                            codec.deserialize(&raw).map_err(|e| e.to_string())?
                        };
                        effects = dsp;
                        filter = tex1;
                        fog = gs_fog;
                        (body, ext, audio, targets)
                    } else if data.starts_with(STATE_V8) {
                        let (body, ext, audio, targets, tex1, gs_fog) =
                            codec.deserialize(&raw).map_err(|e| e.to_string())?;
                        filter = tex1;
                        fog = gs_fog;
                        (body, ext, audio, targets)
                    } else if data.starts_with(STATE_V7) {
                        let (body, ext, audio, targets, tex1) =
                            codec.deserialize(&raw).map_err(|e| e.to_string())?;
                        filter = tex1;
                        (body, ext, audio, targets)
                    } else {
                        codec.deserialize(&raw).map_err(|e| e.to_string())?
                    };
                    extra = Some(ext);
                    voices = audio;
                    write_targets = targets;
                    body
                } else if data.starts_with(STATE_V5) {
                    let (body, ext, audio) = codec.deserialize(&raw).map_err(|e| e.to_string())?;
                    extra = Some(ext);
                    voices = audio;
                    body
                } else if data.starts_with(STATE_V4) {
                    let (body, ext) = codec.deserialize(&raw).map_err(|e| e.to_string())?;
                    extra = Some(ext);
                    body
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
            if has_voices {
                match (&mut machine.iop, voices) {
                    (Some(iop), Some(state)) => iop.sound.voices = state,
                    (None, None) => (),
                    _ => return Err("Invalid SPU2 voices".into()),
                }
            }
            if has_effects {
                match (&mut machine.iop, effects) {
                    (Some(iop), Some(state)) => iop.sound.voices.effects = state,
                    (None, None) => (),
                    _ => return Err("Invalid SPU2 effect state".into()),
                }
            }
            machine.fpu_acc = acc;
            (machine.io.setup, machine.io.vif0) = setup;
            machine.cop0.counters = counters;
            machine.vu0 = vu0;
            machine.vu0.random = random;
            machine.vu0.acc = vu_acc;
            machine.vu0.q = q;
            machine.gs.strip = strip;
            machine.gs.set_blend(blend);
            machine.gs.state.filter = filter;
            machine.gs.state.fog_color = fog.0;
            machine.gs.state.fog = fog.1;
            for (v, f) in machine.gs.strip.iter_mut().zip(fog.2) {
                v.fog = f;
            }
            if let Some(DevicesV4 {
                ipu,
                units,
                control,
                gs,
                stream,
                flags: (status, vu_status),
                raster: (tex1, clamp, depth, vertices),
                stick,
            }) = extra
            {
                machine.vu0.status = status;
                machine.gs.state.tex1 = tex1;
                machine.gs.state.clamp = clamp;
                machine.gs.state.depth = depth;
                for (v, (stq, z)) in machine.gs.strip.iter_mut().zip(vertices) {
                    v.stq = stq;
                    v.z = z;
                }
                machine.io.ipu = ipu;
                for ((s, (vu, regs)), status) in
                    machine.io.setup.iter_mut().zip(units).zip(vu_status)
                {
                    s.vu = vu;
                    s.vu.vf.set_control(regs);
                    s.vu.vf.status = status;
                }
                machine.vu0.set_control(control);
                (
                    machine.gs.trxpos,
                    machine.gs.stq,
                    _,
                    machine.gs.state.pitches,
                ) = gs;
                match (&mut machine.iop, stream) {
                    (Some(iop), Some(s)) => {
                        iop.sound.stream0 = s;
                        iop.sio2.stick = stick;
                        iop.sio2.right_stick = right_stick;
                        iop.card.cwd = cwd.to_vec();
                    }
                    (None, None) => (),
                    _ => return Err("Invalid SPU2 stream state".into()),
                }
            }
            if has_voices || data.starts_with(STATE_V4) || data.starts_with(STATE_V3) {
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
            [machine.io.vif0.stack, machine.io.vif1.stack] = stacks;
            [machine.io.setup[0].registers, machine.io.setup[1].registers] = vif_registers;
            machine.gs.busdir = busdir;
            machine.gs.frame = frame;
            match (&mut machine.iop, sub) {
                (Some(iop), Some(sub)) => {
                    iop.drive.sub = sub;
                    iop.drive.sector_wait = sector_wait;
                }
                (None, None) if sector_wait == 0 => (),
                _ => return Err("Invalid CDVD state".into()),
            }
            machine
        };
        if !has_voices && !data.starts_with(STATE_V4) {
            next.gs.stq[2] = 1.0f32.to_bits();
        }
        if next.mem.ram.len() != RAM_BYTES
            || next.mem.iop_ram.len() != 0x200000
            || next.mem.scratch.len() != 0x4000
            || next.phase >= 8
            || !next.io.setup.iter().enumerate().all(|(i, v)| v.valid(i))
            || !next.io.ipu.valid()
            || !next.gs.valid()
            || !next.cop0.valid()
            || next.iop.is_some() != self.iop.is_some()
            || next.iop.as_ref().is_some_and(|i| !i.valid())
        {
            return Err("Invalid PS2 machine state".into());
        }
        Ok((next, write_targets))
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        self.sync_graphics()?;
        let (mut next, write_targets) = self.decode_state(data)?;
        next.mem.rom = std::mem::take(&mut self.mem.rom);
        if let (Some(old), Some(new)) = (&mut self.iop, &mut next.iop) {
            new.drive.disc = old.drive.disc.take();
            new.sound.set_muted(old.sound.muted());
            new.card.volume = std::mem::take(&mut old.card.volume);
            new.card.check_write_targets(write_targets);
        }
        if self.gs.feed.is_some() || self.io.setup[1].worker.is_some() {
            next.set_render_scale(self.render_scale())?;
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
