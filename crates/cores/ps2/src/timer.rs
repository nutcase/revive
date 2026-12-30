//! Four ungated EE timers. HBLANK cadence is an approximate NTSC line.
#[derive(Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) struct Timer {
    count: u16,
    mode: u16,
    compare: u16,
    hold: u16,
    phase: u32,
}

impl Timer {
    pub fn read(&self, reg: u32) -> Option<u32> {
        Some(match reg {
            0 => self.count,
            0x10 => self.mode,
            0x20 => self.compare,
            0x30 => self.hold,
            _ => return None,
        } as u32)
    }

    pub fn write(&mut self, reg: u32, value: u16) -> Result<(), String> {
        match reg {
            0 => self.count = value,
            0x10 => {
                if value & 4 != 0 {
                    return Err("gated EE timer is not implemented".into());
                }
                if (self.mode ^ value) & 0x83 != 0 {
                    self.phase = 0;
                }
                self.mode = (value & 0x3ff) | (self.mode & !value & 0xc00);
            }
            0x20 => self.compare = value,
            0x30 => self.hold = value,
            _ => return Err(format!("unknown timer register {reg:#x}")),
        }
        Ok(())
    }

    fn divisor(&self) -> u32 {
        [2, 32, 512, 18743][(self.mode & 3) as usize]
    }

    pub fn quiet_ticks(&self) -> u32 {
        if self.mode & 0x80 == 0 {
            return u32::MAX;
        }
        let compare = u32::from(self.compare.wrapping_sub(self.count).wrapping_sub(1)) + 1;
        let overflow = 65536 - u32::from(self.count);
        (compare.min(overflow) * self.divisor())
            .saturating_sub(self.phase)
            .saturating_sub(1)
    }

    pub fn advance_idle(&mut self, ticks: u32) {
        if self.mode & 0x80 != 0 {
            let elapsed = self.phase + ticks;
            self.count += (elapsed / self.divisor()) as u16;
            self.phase = elapsed % self.divisor();
        }
    }

    pub fn tick(&mut self) -> bool {
        if self.mode & 0x80 == 0 {
            return false;
        }
        self.phase += 1;
        if self.phase < self.divisor() {
            return false;
        }
        self.phase = 0;
        self.count = self.count.wrapping_add(1);
        let old = self.mode;
        if self.count == 0 && self.mode & 0x200 != 0 {
            self.mode |= 0x800;
        }
        if self.count == self.compare {
            if self.mode & 0x100 != 0 {
                self.mode |= 0x400;
            }
            if self.mode & 0x40 != 0 {
                self.count = 0;
            }
        }
        self.mode != old
    }
}
