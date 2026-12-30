//! OHCI 1.0 register subset and two permanently disconnected root ports.
//! There is no host USB access or endpoint transaction processing.
use crate::memory::Memory;

const OPERATIONAL: u32 = 2 << 6;
const MASTER: u32 = 1 << 31;
const EVENTS: u32 = 0x4000007f;
const POWER: u32 = 1 << 8;
const IOP_HZ: u64 = 36_864_000;
const USB_HZ: u64 = 12_000_000;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Ohci {
    control: u32,
    status: u32,
    enabled: u32,
    hcca: u32,
    lists: [u32; 5],
    interval: u32,
    periodic: u32,
    threshold: u32,
    frame: u16,
    phase: u64,
    hub_a: u32,
    hub_b: u32,
    ports: [u32; 2],
}
impl Default for Ohci {
    fn default() -> Self {
        Self {
            control: 0,
            status: 0,
            enabled: 0,
            hcca: 0,
            lists: [0; 5],
            interval: 11999,
            periodic: 0,
            threshold: 0x628,
            frame: 0,
            phase: 0,
            hub_a: 0x01000202,
            hub_b: 0,
            ports: [POWER; 2],
        }
    }
}
impl Ohci {
    pub fn read(&self, off: u32) -> Result<u32, String> {
        Ok(match off {
            0 => 0x10,
            4 => self.control,
            8 => 0,
            0xc => self.status,
            0x10 | 0x14 => self.enabled,
            0x18 => self.hcca,
            0x1c..=0x2c => self.lists[((off - 0x1c) / 4) as usize],
            0x30 => 0,
            0x34 => self.interval,
            0x38 => {
                (self.interval & MASTER)
                    | (self.interval & 0x3fff).saturating_sub((self.phase / IOP_HZ) as u32)
            }
            0x3c => self.frame.into(),
            0x40 => self.periodic,
            0x44 => self.threshold,
            0x48 => self.hub_a,
            0x4c => self.hub_b,
            0x50 => 0,
            0x54 | 0x58 => self.ports[((off - 0x54) / 4) as usize],
            _ => return Err(format!("unsupported OHCI read {off:#x}")),
        })
    }

    pub fn write(&mut self, off: u32, v: u32) -> Result<(), String> {
        match off {
            4 => {
                self.control = v & 0x7ff;
                if v & 0xc0 != OPERATIONAL {
                    self.phase = 0;
                }
            }
            8 if v & 1 != 0 => {
                // Software reset completes synchronously, preserving root hub state.
                *self = Self {
                    control: 0xc0,
                    hub_a: self.hub_a,
                    hub_b: self.hub_b,
                    ports: self.ports,
                    ..Self::default()
                };
            }
            8 if v & 6 == 0 => (),
            0xc => self.status &= !v,
            0x10 => self.enabled |= v & (MASTER | EVENTS),
            0x14 => self.enabled &= !v,
            0x18 => self.hcca = v & !255,
            0x1c..=0x2c => self.lists[((off - 0x1c) / 4) as usize] = v & !15,
            0x34 => self.interval = v & 0xffff3fff,
            0x40 => self.periodic = v & 0x3fff,
            0x44 => self.threshold = v & 0xfff,
            0x48 => {
                self.hub_a = (v & 0xff001b00) | 2;
                if v & 0x200 != 0 {
                    self.ports = [POWER; 2];
                }
            }
            0x4c => self.hub_b = v & 0x00060006,
            0x50 => {
                if self.hub_a & 0x200 == 0 {
                    if v & 1 != 0 {
                        self.ports = [0; 2]
                    }
                    if v & 0x10000 != 0 {
                        self.ports = [POWER; 2]
                    }
                }
            }
            0x54 | 0x58 => {
                let port = &mut self.ports[((off - 0x54) / 4) as usize];
                if self.hub_a & 0x200 == 0 && v & 0x200 != 0 {
                    *port &= !POWER;
                }
                if v & POWER != 0 {
                    *port |= POWER;
                }
                *port &= !(v & 0x1f0000);
                // Enabling, suspending or resetting an empty port reports a change.
                if v & 0x16 != 0 {
                    *port |= 1 << 16;
                    self.status |= 1 << 6;
                }
            }
            _ => return Err(format!("unsupported OHCI write {off:#x}={v:#x}")),
        }
        Ok(())
    }

    pub fn quiet_ticks(&self) -> u32 {
        if self.enabled & MASTER != 0 && self.status & self.enabled & EVENTS != 0 {
            return 0;
        }
        if self.control & 0xc0 != OPERATIONAL {
            return u32::MAX;
        }
        let period = u64::from((self.interval & 0x3fff) + 1) * IOP_HZ;
        ((period - 1).saturating_sub(self.phase) / USB_HZ) as u32
    }

    pub fn advance_idle(&mut self, ticks: u32) {
        if self.control & 0xc0 == OPERATIONAL {
            self.phase += u64::from(ticks) * USB_HZ;
        }
    }

    pub fn tick(&mut self, mem: &mut Memory) -> Result<bool, String> {
        if self.control & 0xc0 == OPERATIONAL {
            let period = u64::from((self.interval & 0x3fff) + 1) * IOP_HZ;
            self.phase += USB_HZ;
            if self.phase >= period {
                self.phase -= period;
                self.frame = self.frame.wrapping_add(1);
                self.status |= 4; // start of frame
                if self.frame & 0x7fff == 0 {
                    self.status |= 1 << 5
                }
                if self.hcca != 0 {
                    if self.hcca >= 0x200000 {
                        return Err(format!("OHCI HCCA outside IOP RAM: {:#x}", self.hcca));
                    }
                    mem.write(0x1c000080 + self.hcca, &self.frame.to_le_bytes())?;
                }
            }
        }
        Ok(self.enabled & MASTER != 0 && self.status & self.enabled & EVENTS != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_update_hcca_and_interrupts_are_masked_until_enabled() {
        let mut usb = Ohci::default();
        let mut mem = Memory::new(vec![], vec![]);
        usb.write(0x18, 0x12ff).unwrap();
        assert_eq!(usb.read(0x18).unwrap(), 0x1200);
        usb.write(4, OPERATIONAL).unwrap();
        usb.write(0x10, 4).unwrap();
        for _ in 0..36863 {
            assert!(!usb.tick(&mut mem).unwrap());
        }
        assert_eq!(usb.read(0x3c).unwrap(), 0);
        assert!(!usb.tick(&mut mem).unwrap());
        assert_eq!(mem.read::<2>(0x1c001280).unwrap(), [1, 0]);
        assert_eq!(usb.read(0xc).unwrap(), 4);
        usb.write(0x10, MASTER).unwrap();
        assert!(usb.tick(&mut mem).unwrap());
        usb.write(0x14, 4).unwrap();
        assert!(!usb.tick(&mut mem).unwrap());
        usb.write(0x10, 4).unwrap();
        assert!(usb.tick(&mut mem).unwrap());
        usb.write(0xc, 4).unwrap();
        assert!(!usb.tick(&mut mem).unwrap());
        usb.write(8, 1).unwrap();
        assert_eq!(usb.read(0x10).unwrap(), 0);
        assert_eq!(usb.read(0x3c).unwrap(), 0);
        assert_eq!(usb.read(4).unwrap(), 0xc0);
    }

    #[test]
    fn empty_ports_can_switch_power_and_report_failed_reset() {
        let mut usb = Ohci::default();
        usb.write(0x48, 0x100).unwrap();
        usb.write(0x54, 0x200).unwrap();
        assert_eq!(usb.read(0x54).unwrap(), 0);
        assert_eq!(usb.read(0x58).unwrap(), POWER);
        usb.write(0x54, POWER | 16).unwrap();
        assert_eq!(usb.read(0x54).unwrap(), POWER | 0x10000);
        assert_eq!(usb.read(0xc).unwrap(), 64);
        usb.write(0x54, 0x10000).unwrap();
        assert_eq!(usb.read(0x54).unwrap(), POWER);
    }

    #[test]
    fn hcca_cannot_address_ee_or_unmapped_memory() {
        let mut usb = Ohci::default();
        usb.write(0x18, 0xffff_ff00).unwrap();
        usb.write(4, OPERATIONAL).unwrap();
        usb.write(0x34, 0).unwrap();
        let mut mem = Memory::new(vec![], vec![]);
        for _ in 0..3 {
            usb.tick(&mut mem).unwrap();
        }
        assert!(usb.tick(&mut mem).unwrap_err().contains("outside IOP RAM"));
    }
}
