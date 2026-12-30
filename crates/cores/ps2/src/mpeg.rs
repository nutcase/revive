//! MPEG-2 intra macroblocks for IPU IDEC (4:2:0).
// ITU-T H.262 tables B.14 and B.15. Each code is prefixed by a 1 to retain its length.
// (run, magnitude, intra_vlc_format=0, intra_vlc_format=1)
#[rustfmt::skip]
const AC: &[(u8,u8,u32,u32)] = &[
    (0,1,0b1_11,0b1_10),
    (0,2,0b1_0100,0b1_110),
    (0,3,0b1_00101,0b1_0111),
    (0,4,0b1_0000110,0b1_11100),
    (0,5,0b1_00100110,0b1_11101),
    (0,6,0b1_00100001,0b1_000101),
    (0,7,0b1_0000001010,0b1_000100),
    (0,8,0b1_000000011101,0b1_1111011),
    (0,9,0b1_000000011000,0b1_1111100),
    (0,10,0b1_000000010011,0b1_00100011),
    (0,11,0b1_000000010000,0b1_00100010),
    (0,12,0b1_0000000011010,0b1_11111010),
    (0,13,0b1_0000000011001,0b1_11111011),
    (0,14,0b1_0000000011000,0b1_11111110),
    (0,15,0b1_0000000010111,0b1_11111111),
    (0,16,0b1_00000000011111,0b1_00000000011111),
    (0,17,0b1_00000000011110,0b1_00000000011110),
    (0,18,0b1_00000000011101,0b1_00000000011101),
    (0,19,0b1_00000000011100,0b1_00000000011100),
    (0,20,0b1_00000000011011,0b1_00000000011011),
    (0,21,0b1_00000000011010,0b1_00000000011010),
    (0,22,0b1_00000000011001,0b1_00000000011001),
    (0,23,0b1_00000000011000,0b1_00000000011000),
    (0,24,0b1_00000000010111,0b1_00000000010111),
    (0,25,0b1_00000000010110,0b1_00000000010110),
    (0,26,0b1_00000000010101,0b1_00000000010101),
    (0,27,0b1_00000000010100,0b1_00000000010100),
    (0,28,0b1_00000000010011,0b1_00000000010011),
    (0,29,0b1_00000000010010,0b1_00000000010010),
    (0,30,0b1_00000000010001,0b1_00000000010001),
    (0,31,0b1_00000000010000,0b1_00000000010000),
    (0,32,0b1_000000000011000,0b1_000000000011000),
    (0,33,0b1_000000000010111,0b1_000000000010111),
    (0,34,0b1_000000000010110,0b1_000000000010110),
    (0,35,0b1_000000000010101,0b1_000000000010101),
    (0,36,0b1_000000000010100,0b1_000000000010100),
    (0,37,0b1_000000000010011,0b1_000000000010011),
    (0,38,0b1_000000000010010,0b1_000000000010010),
    (0,39,0b1_000000000010001,0b1_000000000010001),
    (0,40,0b1_000000000010000,0b1_000000000010000),
    (1,1,0b1_011,0b1_010),
    (1,2,0b1_000110,0b1_00110),
    (1,3,0b1_00100101,0b1_1111001),
    (1,4,0b1_0000001100,0b1_00100111),
    (1,5,0b1_000000011011,0b1_00100000),
    (1,6,0b1_0000000010110,0b1_0000000010110),
    (1,7,0b1_0000000010101,0b1_0000000010101),
    (1,8,0b1_000000000011111,0b1_000000000011111),
    (1,9,0b1_000000000011110,0b1_000000000011110),
    (1,10,0b1_000000000011101,0b1_000000000011101),
    (1,11,0b1_000000000011100,0b1_000000000011100),
    (1,12,0b1_000000000011011,0b1_000000000011011),
    (1,13,0b1_000000000011010,0b1_000000000011010),
    (1,14,0b1_000000000011001,0b1_000000000011001),
    (1,15,0b1_0000000000010011,0b1_0000000000010011),
    (1,16,0b1_0000000000010010,0b1_0000000000010010),
    (1,17,0b1_0000000000010001,0b1_0000000000010001),
    (1,18,0b1_0000000000010000,0b1_0000000000010000),
    (2,1,0b1_0101,0b1_00101),
    (2,2,0b1_0000100,0b1_0000111),
    (2,3,0b1_0000001011,0b1_11111100),
    (2,4,0b1_000000010100,0b1_0000001100),
    (2,5,0b1_0000000010100,0b1_0000000010100),
    (3,1,0b1_00111,0b1_00111),
    (3,2,0b1_00100100,0b1_00100110),
    (3,3,0b1_000000011100,0b1_000000011100),
    (3,4,0b1_0000000010011,0b1_0000000010011),
    (4,1,0b1_00110,0b1_000110),
    (4,2,0b1_0000001111,0b1_11111101),
    (4,3,0b1_000000010010,0b1_000000010010),
    (5,1,0b1_000111,0b1_000111),
    (5,2,0b1_0000001001,0b1_000000100),
    (5,3,0b1_0000000010010,0b1_0000000010010),
    (6,1,0b1_000101,0b1_0000110),
    (6,2,0b1_000000011110,0b1_000000011110),
    (6,3,0b1_0000000000010100,0b1_0000000000010100),
    (7,1,0b1_000100,0b1_0000100),
    (7,2,0b1_000000010101,0b1_000000010101),
    (8,1,0b1_0000111,0b1_0000101),
    (8,2,0b1_000000010001,0b1_000000010001),
    (9,1,0b1_0000101,0b1_1111000),
    (9,2,0b1_0000000010001,0b1_0000000010001),
    (10,1,0b1_00100111,0b1_1111010),
    (10,2,0b1_0000000010000,0b1_0000000010000),
    (11,1,0b1_00100011,0b1_00100001),
    (11,2,0b1_0000000000011010,0b1_0000000000011010),
    (12,1,0b1_00100010,0b1_00100101),
    (12,2,0b1_0000000000011001,0b1_0000000000011001),
    (13,1,0b1_00100000,0b1_00100100),
    (13,2,0b1_0000000000011000,0b1_0000000000011000),
    (14,1,0b1_0000001110,0b1_000000101),
    (14,2,0b1_0000000000010111,0b1_0000000000010111),
    (15,1,0b1_0000001101,0b1_000000111),
    (15,2,0b1_0000000000010110,0b1_0000000000010110),
    (16,1,0b1_0000001000,0b1_0000001101),
    (16,2,0b1_0000000000010101,0b1_0000000000010101),
    (17,1,0b1_000000011111,0b1_000000011111),
    (18,1,0b1_000000011010,0b1_000000011010),
    (19,1,0b1_000000011001,0b1_000000011001),
    (20,1,0b1_000000010111,0b1_000000010111),
    (21,1,0b1_000000010110,0b1_000000010110),
    (22,1,0b1_0000000011111,0b1_0000000011111),
    (23,1,0b1_0000000011110,0b1_0000000011110),
    (24,1,0b1_0000000011101,0b1_0000000011101),
    (25,1,0b1_0000000011100,0b1_0000000011100),
    (26,1,0b1_0000000011011,0b1_0000000011011),
    (27,1,0b1_0000000000011111,0b1_0000000000011111),
    (28,1,0b1_0000000000011110,0b1_0000000000011110),
    (29,1,0b1_0000000000011101,0b1_0000000000011101),
    (30,1,0b1_0000000000011100,0b1_0000000000011100),
    (31,1,0b1_0000000000011011,0b1_0000000000011011),
];

use std::sync::OnceLock;

const SCAN: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];
const ALT: [usize; 64] = [
    0, 8, 16, 24, 1, 9, 2, 10, 17, 25, 32, 40, 48, 56, 57, 49, 41, 33, 26, 18, 3, 11, 4, 12, 19,
    27, 34, 42, 50, 58, 35, 43, 51, 59, 20, 28, 5, 13, 6, 14, 21, 29, 36, 44, 52, 60, 37, 45, 53,
    61, 22, 30, 7, 15, 23, 31, 38, 46, 54, 62, 39, 47, 55, 63,
];

type Entry = (u8, u8, u8);
fn vlc(one: bool) -> &'static [Entry] {
    static TABLE: [OnceLock<Vec<Entry>>; 2] = [OnceLock::new(), OnceLock::new()];
    TABLE[one as usize].get_or_init(|| {
        let mut table = vec![(0, 0, 0); 65536];
        let mut add = |code: u32, run, level| {
            let n = code.ilog2();
            let first = (code ^ (1 << n)) << (16 - n);
            table[first as usize..(first + (1 << (16 - n))) as usize].fill((n as u8, run, level));
        };
        for &(r, l, a, b) in AC {
            add(if one { b } else { a }, r, l);
        }
        add(if one { 0b1_0110 } else { 0b1_10 }, 0, 0);
        add(0b1_000001, 1, 0);
        table
    })
}
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}
impl Bits<'_> {
    fn peek(&self, n: usize) -> u32 {
        let at = self.pos / 8;
        let word = self.data.get(at..at + 4).map_or_else(
            || {
                let mut b = [0; 4];
                if let Some(rem) = self.data.get(at..) {
                    b[..rem.len()].copy_from_slice(rem);
                }
                u32::from_be_bytes(b)
            },
            |b| u32::from_be_bytes(b.try_into().unwrap()),
        );
        (word << (self.pos % 8)) >> (32 - n)
    }
    fn take(&mut self, n: usize) -> Result<u32, String> {
        let v = self.peek(n);
        self.pos += n;
        if self.pos > self.data.len() * 8 {
            return Err("truncated IDEC data".into());
        }
        Ok(v)
    }
    fn dc(&mut self, y: bool) -> Result<i32, String> {
        let code = self.take(2)?;
        let n = match (y, code) {
            (true, 0 | 1) => code + 1,
            (true, 2) => self.take(1)? * 3,
            (false, 0..=2) => code,
            _ => {
                let mut n = if y { 4 } else { 3 };
                while n < 11 && self.take(1)? != 0 {
                    n += 1;
                }
                n
            }
        };
        if n == 0 {
            return Ok(0);
        }
        let diff = self.take(n as usize)? as i32;
        Ok(if diff < 1 << (n - 1) {
            diff + 1 - (1 << n)
        } else {
            diff
        })
    }
}

fn idct(block: &[i32; 64]) -> [u8; 64] {
    static BASIS: OnceLock<[[f32; 8]; 8]> = OnceLock::new();
    let basis = BASIS.get_or_init(|| {
        std::array::from_fn(|x| {
            std::array::from_fn(|u| {
                if u == 0 {
                    std::f32::consts::FRAC_1_SQRT_2 * 0.5
                } else {
                    0.5 * ((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI / 16.).cos()
                }
            })
        })
    });
    let mut tmp = [[0.; 8]; 8];
    for (y, row) in block.as_chunks::<8>().0.iter().enumerate() {
        if row.iter().all(|&v| v == 0) {
            continue;
        }
        for (x, weights) in basis.iter().enumerate() {
            for u in 0..8 {
                tmp[y][x] += row[u] as f32 * weights[u];
            }
        }
    }
    std::array::from_fn(|i| {
        let mut a = 0.;
        for u in 0..8 {
            a += tmp[u][i % 8] * basis[i / 8][u];
        }
        a.round() as u8
    })
}

struct Decoder<'a> {
    table: &'static [Entry],
    scan: &'static [usize; 64],
    matrix: &'a [[u8; 16]; 8],
    shift: u32,
    scale: i32,
}
impl Decoder<'_> {
    fn block(&self, b: &mut Bits, dc: &mut i32, luma: bool) -> Result<[i32; 64], String> {
        *dc += b.dc(luma)?;
        let mut coeff = [0; 64];
        coeff[0] = (*dc << self.shift).clamp(-2048, 2047);
        let mut index = 0;
        loop {
            let (len, run, level) = self.table[b.peek(16) as usize];
            if len == 0 {
                return Err(format!("invalid IDEC AC code at bit {}", b.pos));
            }
            b.take(len as usize)?;
            if level == 0 && run == 0 {
                break;
            }
            let (run, level) = if level == 0 {
                (b.take(6)? as usize, (b.take(12)? as i32) << 20 >> 20)
            } else {
                (
                    run as usize,
                    if b.take(1)? == 0 {
                        level as i32
                    } else {
                        -(level as i32)
                    },
                )
            };
            index += 1 + run;
            if index >= 64 {
                return Err(format!("invalid IDEC run at bit {}", b.pos));
            }
            let q = self.matrix[index / 16][index % 16] as i32;
            coeff[self.scan[index]] = (level * self.scale * q / 16).clamp(-2048, 2047);
        }
        if index == 0 {
            return Ok(coeff);
        }
        if coeff.iter().sum::<i32>() & 1 == 0 {
            coeff[63] ^= 1;
        }
        Ok(coeff)
    }
}

pub fn intra(
    data: &[u8],
    pos: usize,
    cmd: u32,
    ctrl: u32,
    matrix: &[[u8; 16]; 8],
    thresholds: u32,
) -> Result<(usize, Vec<u8>), String> {
    if cmd & 0x0d000000 != 0 || ctrl & 0x00800000 != 0 {
        return Err(format!("unsupported IDEC mode {cmd:#x} {ctrl:#x}"));
    }
    let mut bits = Bits {
        data,
        pos: pos + (cmd & 63) as usize,
    };
    let precision = (ctrl >> 16 & 3).min(2);
    let mut pred = [128 << precision; 3];
    let mut decoder = Decoder {
        table: vlc(ctrl & (1 << 21) != 0),
        scan: if ctrl & (1 << 20) == 0 { &SCAN } else { &ALT },
        matrix,
        shift: 3 - precision,
        scale: 0,
    };
    let mut qsc = (cmd >> 16 & 31) as usize;
    let mut blocks = Vec::new();
    loop {
        if !blocks.is_empty() {
            if bits.peek(8) == 0 {
                bits.pos = bits.pos.next_multiple_of(8);
                if bits.peek(24) == 1 {
                    break;
                }
            }
            if bits.take(1)? != 1 {
                return Err(format!("invalid IDEC increment at bit {}", bits.pos));
            }
        }
        if bits.take(1)? == 0 {
            if bits.take(1)? == 0 {
                return Err(format!("invalid IDEC macroblock at bit {}", bits.pos));
            }
            qsc = bits.take(5)? as usize;
        }
        decoder.scale = if ctrl & (1 << 22) == 0 {
            2 * qsc as i32
        } else {
            [
                0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 18, 20, 22, 24, 28, 32, 36, 40, 44, 48,
                52, 56, 64, 72, 80, 88, 96, 104, 112,
            ][qsc]
        };
        let mut mb = [[0; 64]; 6];
        for (i, block) in mb.iter_mut().enumerate() {
            *block = decoder.block(&mut bits, &mut pred[i.saturating_sub(3)], i < 4)?;
        }
        if blocks.len() >= 4096 {
            return Err("IPU slice too large".into());
        }
        blocks.push(mb);
    }
    Ok((bits.pos, reconstruct(&blocks, cmd, thresholds)))
}

type Macroblock = [[i32; 64]; 6];

fn pixels(block: [i32; 64]) -> [u8; 64] {
    if block[1..].iter().all(|&v| v == 0) {
        [((block[0] + 4) >> 3).clamp(0, 255) as u8; 64]
    } else {
        idct(&block)
    }
}

// The entropy stream and DC predictors are serial. After inverse quantization
// every macroblock owns exactly 1024 output bytes, in bitstream order.
fn reconstruct(blocks: &[Macroblock], cmd: u32, thresholds: u32) -> Vec<u8> {
    let mut output = vec![0; blocks.len() * 1024];
    let chunk = blocks.len().div_ceil(crate::parallel::LANES).max(8);
    let mut jobs: Vec<_> = blocks
        .chunks(chunk)
        .zip(output.chunks_mut(chunk * 1024))
        .collect();
    crate::parallel::run(&mut jobs, |(input, out)| {
        for (coeff, dst) in input.iter().zip(out.as_chunks_mut::<1024>().0) {
            let mb = coeff.map(pixels);
            for y in 0..16 {
                for x in 0..16 {
                    let l = 298 * (mb[y / 8 * 2 + x / 8][(y % 8) * 8 + x % 8] as i32 - 16).max(0);
                    let cb = mb[4][y / 2 * 8 + x / 2] as i32 - 128;
                    let cr = mb[5][y / 2 * 8 + x / 2] as i32 - 128;
                    let [r, g, b] = [409 * cr, -100 * cb - 208 * cr, 516 * cb]
                        .map(|c| ((l + c + 128) >> 8).clamp(0, 255) as u8);
                    let max = r.max(g).max(b) as u32;
                    let sign = if cmd & (1 << 25) != 0 { 128 } else { 0 };
                    let at = (16 * y + x) * 4;
                    dst[at..at + 4].copy_from_slice(&if max < thresholds & 511 {
                        [0; 4]
                    } else {
                        [
                            r ^ sign,
                            g ^ sign,
                            b ^ sign,
                            if max < thresholds >> 16 { 64 } else { 128 },
                        ]
                    });
                }
            }
        }
    });
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parallel_slice_keeps_predictor_order_and_partial_last_job() {
        let mut bytes = Vec::new();
        let mut stream = String::new();
        for i in 0..35 {
            if i > 0 {
                stream.push('1');
            }
            stream.push('1');
            stream.push_str(&"00110".repeat(4)); // four Y blocks, DC +1
            stream.push_str("00100010"); // Cb and Cr, DC unchanged
        }
        for bits in stream.as_bytes().chunks(8) {
            bytes.push(
                bits.iter()
                    .enumerate()
                    .fold(0u8, |a, (i, b)| a | ((b - b'0') << (7 - i))),
            );
        }
        let end = bytes.len() * 8;
        bytes.extend([0, 0, 1, 0]);
        let (pos, out) = intra(&bytes, 0, 0, 0, &[[0; 16]; 8], 0).unwrap();
        assert_eq!(pos, end);
        assert_eq!(out.len(), 35 * 1024);
        for (i, block) in out.as_chunks::<1024>().0.iter().enumerate() {
            let y = (129 + 4 * i).min(255);
            let v = ((298 * (y - 16) + 128) >> 8).min(255) as u8;
            assert_eq!(&block[..4], &[v, v, v, 128]);
        }
    }
    #[test]
    fn ac_tables_cover_both_formats_and_escape_coefficients() {
        for one in [false, true] {
            let decoder = Decoder {
                table: vlc(one),
                scan: &SCAN,
                matrix: &[[16; 16]; 8],
                shift: 3,
                scale: 16,
            };
            for &(r, l, a, b) in AC {
                let code = if one { b } else { a };
                let n = code.ilog2();
                assert_eq!(
                    decoder.table[((code << (16 - n)) & 65535) as usize],
                    (n as u8, r, l)
                );
            }
            let eob = if one { "0110" } else { "10" };
            let unit = if one { "10" } else { "11" };
            // DC size zero, one AC coefficient, sign bit, EOB.
            let decode = |ac: &str| {
                let mut bytes = [0u8; 4];
                for (i, v) in format!("100{ac}{eob}").bytes().enumerate() {
                    bytes[i / 8] |= (v - b'0') << (7 - i % 8);
                }
                pixels(
                    decoder
                        .block(
                            &mut Bits {
                                data: &bytes,
                                pos: 0,
                            },
                            &mut 128,
                            true,
                        )
                        .unwrap(),
                )
            };
            let plus = decode(&format!("{unit}0"));
            assert!(plus[0] > plus[7]);
            assert_eq!(plus, decode("000001000000000000000001"));
            assert!(decode(&format!("{unit}1"))[0] < 128);
        }
        assert!(intra(&[0; 4], 0, 0, 0, &[[0; 16]; 8], 0).is_err());
    }
}
