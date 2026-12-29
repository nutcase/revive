//! SIO2 PIO subset. A single digital controller occupies port 0.
use std::collections::VecDeque;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Sio2 {
    pub buttons: u16,
    send: [u32; 24],
    fifo: VecDeque<u8>,
    control: u32,
    status: u32,
    irq: u32,
}
impl Sio2 {
    pub fn write(&mut self, off: u32, value: u32, size: usize) -> Result<bool, String> {
        match (off, size) {
            (0..=0x5c, 4) => self.send[off as usize / 4] = value,
            (0x60, 1) if self.fifo.len() < 0x100 => self.fifo.push_back(value as u8),
            (0x68, 4) => {
                self.control = value & !1;
                if value & 1 != 0 {
                    let len = ((self.send[0] >> 18) & 127) as usize;
                    if len != self.fifo.len() || self.send[1] != 0 {
                        return Err("unsupported SIO2 transfer length".into());
                    }
                    let poll = self.send[0] & 3 == 0
                        && self.fifo.front() == Some(&1)
                        && self.fifo.get(1) == Some(&0x42);
                    self.status = if poll { 0x1100 } else { 0x1d100 };
                    let [lo, hi] = (!self.buttons).to_le_bytes();
                    let reply = [0xff, 0x41, 0x5a, lo, hi];
                    for (i, b) in self.fifo.iter_mut().enumerate() {
                        *b = if poll && i < reply.len() {
                            reply[i]
                        } else {
                            0xff
                        };
                    }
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
