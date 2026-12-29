//! SIO2 programmed I/O and DMA. Port 0 starts in digital mode.
use std::collections::VecDeque;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Sio2 {
    pub buttons: u16,
    #[serde(skip)]
    pub stick: [i16; 2],
    #[serde(skip)]
    pub right_stick: [i16; 2],
    #[serde(skip)]
    pub pad: Pad,
    #[serde(skip)]
    pub dma: [[u32; 3]; 2],
    send: [u32; 24],
    fifo: VecDeque<u8>,
    control: u32,
    status: u32,
    irq: u32,
}
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Pad {
    config: bool,
    analog: bool,
    pressure: bool,
    motors: Option<[u8; 6]>,
}

impl Pad {
    fn reply(
        &mut self,
        buttons: u16,
        stick: [i16; 2],
        right_stick: [i16; 2],
        request: &[u8],
    ) -> Option<[u8; 21]> {
        let [1, command, _, args @ ..] = request else {
            return None;
        };
        let arg = args.first().copied().unwrap_or(0);
        let mut result = [0; 21];
        let mode = if self.config {
            0xf3
        } else if !self.analog {
            0x41
        } else if self.pressure {
            0x79
        } else {
            0x73
        };
        result[..3].copy_from_slice(&[0xff, mode, 0x5a]);
        if !self.config || *command == 0x42 {
            if !matches!(command, 0x42 | 0x43) {
                return None;
            }
            result[3..5].copy_from_slice(&(!buttons).to_le_bytes());
            if self.analog {
                result[5..7].copy_from_slice(&right_stick.map(|v| ((v as i32 + 32768) >> 8) as u8));
                result[7..9].copy_from_slice(&stick.map(|v| ((v as i32 + 32768) >> 8) as u8));
            }
            if self.pressure && *command == 0x42 {
                for (dst, bit) in result[9..]
                    .iter_mut()
                    .zip([5, 7, 4, 6, 12, 13, 14, 15, 10, 11, 8, 9])
                {
                    *dst = if buttons & (1 << bit) != 0 { 255 } else { 0 };
                }
            }
            if *command == 0x43 {
                self.config = arg == 1;
            }
            return Some(result);
        }
        let response = match *command {
            0x40 => [0, 0, 2, 0, 0, 0x5a],
            0x41 if self.analog => [0xff, 0xff, 3, 0, 0, 0x5a],
            0x41 => [0; 6],
            0x43 => {
                self.config = arg == 1;
                [0; 6]
            }
            0x44 => {
                self.analog = arg == 1;
                self.pressure = false;
                [0; 6]
            }
            0x45 => [3, 2, u8::from(self.analog), 2, 1, 0],
            0x46 if arg == 0 => [0, 0, 1, 2, 0, 10],
            0x46 => [0, 0, 1, 1, 1, 20],
            0x47 => [0, 0, 2, 0, 1, 0],
            0x4c => [0, 0, 0, if arg == 0 { 4 } else { 7 }, 0, 0],
            0x4d => self
                .motors
                .replace(args.get(..6)?.try_into().ok()?)
                .unwrap_or([0xff; 6]),
            0x4f => {
                self.analog = true;
                self.pressure = args.get(2).is_some_and(|v| v & 2 != 0);
                [0, 0, 0, 0, 0, 0x5a]
            }
            _ => return None,
        };
        result[3..9].copy_from_slice(&response);
        Some(result)
    }
}

impl Sio2 {
    pub fn transfer(&mut self, ram: &mut [u8], channel: usize) -> Result<bool, String> {
        let [addr, bcr, ctrl] = self.dma[channel];
        if ctrl & (1 << 24) == 0 {
            return Ok(false);
        }
        let start = (addr & 0x1ffffc) as usize;
        let len = (bcr & 65535) as usize * (bcr >> 16) as usize * 4;
        if len == 0 || len > 2048 || start + len > ram.len() || ctrl & 1 == channel as u32 {
            return Err("invalid SIO2 DMA request".into());
        }
        let data = &mut ram[start..start + len];
        if channel == 0 {
            if self.fifo.len() + len > 2048 {
                return Err("SIO2 DMA overflow".into());
            }
            self.fifo.extend(data.iter().copied());
        } else {
            for b in data {
                *b = self.fifo.pop_front().unwrap_or(0xff);
            }
        }
        self.dma[channel][0] = (start + len) as u32;
        self.dma[channel][2] &= !(1 << 24);
        Ok(true)
    }
    pub fn write(&mut self, off: u32, value: u32, size: usize) -> Result<bool, String> {
        match (off, size) {
            (0..=0x5c, 4) => self.send[off as usize / 4] = value,
            (0x60, 1) if self.fifo.len() < 0x100 => self.fifo.push_back(value as u8),
            (0x68, 4) => {
                self.control = value & !1;
                if value & 1 != 0 {
                    let mut data = std::mem::take(&mut self.fifo);
                    let mut ok = true;
                    let mut transactions = 0;
                    for &desc in &self.send[..16] {
                        if desc == 0 {
                            break;
                        }
                        let tx = ((desc >> 8) & 0x1ff) as usize;
                        let rx = ((desc >> 18) & 0x1ff) as usize;
                        if tx == 0 || tx > data.len() || rx + self.fifo.len() > 2048 {
                            return Err(format!(
                                "unsupported SIO2 descriptor {desc:x} tx {tx} rx {rx} data {}",
                                data.len()
                            ));
                        }
                        let reply = if desc & 3 == 0 {
                            self.pad.reply(
                                self.buttons,
                                self.stick,
                                self.right_stick,
                                &data.make_contiguous()[..tx],
                            )
                        } else {
                            None
                        };
                        ok &= reply.is_some();
                        data.drain(..tx);
                        for i in 0..rx {
                            self.fifo.push_back(
                                reply
                                    .as_ref()
                                    .and_then(|r| r.get(i))
                                    .copied()
                                    .unwrap_or(0xff),
                            );
                        }
                        transactions += 1;
                    }
                    if transactions == 0 {
                        return Err("missing SIO2 descriptor".into());
                    }
                    self.status = if ok { 0x1100 } else { 0x1d100 };
                    self.irq = 1;
                    return Ok(true);
                } else if value & 12 != 0 {
                    self.fifo.clear();
                }
            }
            (0x80, 4) => self.irq &= !value,
            _ => return Err(format!("unsupported SIO2 write {off:#x}")),
        }
        Ok(false)
    }
    pub fn read(&mut self, off: u32, size: usize) -> Result<u32, String> {
        Ok(match (off, size) {
            (0..=0x5c, 4) => self.send[off as usize / 4],
            (0x64, 1) => self.fifo.pop_front().ok_or("empty SIO2 FIFO")? as u32,
            (0x68, 4) => self.control,
            (0x6c, 4) => self.status,
            (0x70, 4) => 15,
            (0x74, 4) => 0,
            (0x80, 4) => self.irq,
            _ => return Err(format!("unsupported SIO2 read {off:#x}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn analog_poll_maps_signed_left_stick_and_centers_right() {
        let mut pad = Pad {
            analog: true,
            ..Pad::default()
        };
        for (axes, expected) in [([i16::MIN, i16::MAX], [0, 255]), ([0, -16384], [128, 64])] {
            let reply = pad.reply(0, axes, [0; 2], &[1, 0x42, 0]).unwrap();
            assert_eq!(reply[1], 0x73);
            assert_eq!(reply[5..7], [128; 2]);
            assert_eq!(reply[7..9], expected);
        }
    }
    #[test]
    fn configure_pressure_mode_then_poll_through_padded_dma() {
        let mut s = Sio2::default();
        let mut ram = [0; 128];
        s.buttons = (1 << 14) | (1 << 1) | (1 << 2);
        s.stick = [16384, -16384];
        s.right_stick = [i16::MIN, i16::MAX];
        let mut send = |cmd: u8, args: [u8; 3]| {
            ram[..6].copy_from_slice(&[1, cmd, 0, args[0], args[1], args[2]]);
            s.write(0x68, 0x3bc, 4).unwrap();
            s.write(0, (21 << 18) | (21 << 8), 4).unwrap();
            s.dma[0] = [0, 0x10008, 0x1000201];
            assert!(s.transfer(&mut ram, 0).unwrap());
            assert!(s.write(0x68, 1, 4).unwrap());
            s.dma[1] = [64, 0x10008, 0x1000200];
            assert!(s.transfer(&mut ram, 1).unwrap());
            <[u8; 32]>::try_from(&ram[64..96]).unwrap()
        };
        assert_eq!(send(0x43, [1, 0, 0])[1], 0x41);
        assert_eq!(&send(0x45, [0; 3])[1..4], &[0xf3, 0x5a, 3]);
        send(0x44, [1, 3, 0]);
        send(0x4f, [255, 255, 3]);
        send(0x43, [0; 3]);
        let reply = send(0x42, [0; 3]);
        assert_eq!(&reply[..9], &[255, 0x79, 0x5a, 0xf9, 0xbf, 0, 255, 192, 64]);
        assert_eq!(reply[15], 255);
        assert_eq!(reply[16], 0);
        assert_eq!(reply[21], 255);
    }
    fn poll(s: &mut Sio2, port: u32) -> [u32; 5] {
        s.write(0x68, 0x3bc, 4).unwrap();
        s.write(0, port | (5 << 18) | (5 << 8), 4).unwrap();
        for b in [1, 0x42, 0, 0, 0] {
            s.write(0x60, b, 1).unwrap();
        }
        assert!(s.write(0x68, 0x3b1, 4).unwrap());
        assert_eq!(s.read(0x80, 4).unwrap(), 1);
        s.write(0x80, 1, 4).unwrap();
        assert_eq!(s.read(0x80, 4).unwrap(), 0);
        std::array::from_fn(|_| s.read(0x64, 1).unwrap())
    }
    #[test]
    fn digital_buttons_are_active_low_only_on_the_connected_port() {
        let mut s = Sio2::default();
        assert_eq!(poll(&mut s, 0), [255, 0x41, 0x5a, 255, 255]);
        s.buttons = 0x4008;
        assert_eq!(poll(&mut s, 0), [255, 0x41, 0x5a, 0xf7, 0xbf]);
        assert_eq!(s.read(0x6c, 4).unwrap(), 0x1100);
        assert_eq!(poll(&mut s, 1), [255; 5]);
        assert_eq!(s.read(0x6c, 4).unwrap(), 0x1d100);
        assert!(s.read(0x64, 1).is_err());
        assert!(s.write(0x68, 1, 4).is_err());
    }
}
