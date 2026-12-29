//! Four single-precision lanes shared by VU0 macro and VU1 micro mode.
use super::Vu0;
use std::arch::aarch64::*;

#[target_feature(enable = "neon")]
fn finite(bits: uint32x4_t) -> uint32x4_t {
    // Match super::finite, including negative zero and signed overflow.
    let mask = vdupq_n_u32(0x7f80_0000);
    let exp = vandq_u32(bits, mask);
    let sign = vandq_u32(bits, vdupq_n_u32(0x8000_0000));
    let normal = vbslq_u32(vceqzq_u32(exp), sign, bits);
    let largest = vorrq_u32(sign, vdupq_n_u32(0x7f7f_ffff));
    vbslq_u32(vceqq_u32(exp, mask), largest, normal)
}

#[target_feature(enable = "neon")]
fn lanes(bits: u128) -> uint32x4_t {
    vreinterpretq_u32_u64(vcombine_u64(
        vcreate_u64(bits as u64),
        vcreate_u64((bits >> 64) as u64),
    ))
}

impl Vu0 {
    #[target_feature(enable = "neon")]
    pub(super) fn convert(&self, ext: u32, op: u32, fs: u128, old: u128) -> u128 {
        let scale = [1., 16., 4096., 32768.][(ext & 3) as usize];
        let src = lanes(fs);
        let value = if ext < 0x14 {
            // All four divisors are powers of two. Nonzero results are normal.
            vreinterpretq_u32_f32(vmulq_n_f32(
                vcvtq_f32_s32(vreinterpretq_s32_u32(src)),
                1. / scale,
            ))
        } else {
            let scaled = vmulq_n_f32(vreinterpretq_f32_u32(finite(src)), scale);
            vreinterpretq_u32_s32(vcvtq_s32_f32(scaled))
        };
        masked(value, op, old)
    }

    #[target_feature(enable = "neon")]
    pub(super) fn arithmetic(&self, function: u32, op: u32, fs: u128, ft: u128, old: u128) -> u128 {
        let a = vreinterpretq_f32_u32(finite(lanes(fs)));
        let rhs = match function {
            0x1c | 0x20 | 0x21 | 0x24 | 0x25 => vdupq_n_u32(self.q),
            0x1e | 0x22 | 0x23 | 0x26 | 0x27 => vdupq_n_u32(self.i),
            0..=0x1b => vdupq_n_u32((ft >> (32 * (function & 3))) as u32),
            _ => lanes(ft),
        };
        let b = vreinterpretq_f32_u32(finite(rhs));
        let acc = vreinterpretq_f32_u32(finite(lanes(self.acc)));
        // Round the product separately, as in the scalar interpreter.
        let result = match function {
            0..=3 | 0x20 | 0x22 | 0x28 => vaddq_f32(a, b),
            4..=7 | 0x24 | 0x26 | 0x2c => vsubq_f32(a, b),
            8..=11 | 0x21 | 0x23 | 0x29 => vaddq_f32(acc, vmulq_f32(a, b)),
            12..=15 | 0x25 | 0x27 | 0x2d => vsubq_f32(acc, vmulq_f32(a, b)),
            0x18..=0x1c | 0x1e | 0x2a => vmulq_f32(a, b),
            0x2e => {
                // VOPMULA and VOPMSUB rotate xyz in opposite directions.
                let rotate = |v, idx| {
                    vreinterpretq_f32_u8(vqtbl1q_u8(
                        vreinterpretq_u8_f32(v),
                        vreinterpretq_u8_u32(lanes(idx)),
                    ))
                };
                let product = vmulq_f32(
                    rotate(a, 0x0f0e0d0c_03020100_0b0a0908_07060504),
                    rotate(b, 0x0f0e0d0c_07060504_03020100_0b0a0908),
                );
                let value = if op & 63 == 0x2e {
                    vsubq_f32(acc, product)
                } else {
                    product
                };
                return masked(finite(vreinterpretq_u32_f32(value)), op & !(1 << 21), old);
            }
            _ => unreachable!(),
        };
        masked(finite(vreinterpretq_u32_f32(result)), op, old)
    }
}

#[target_feature(enable = "neon")]
fn masked(value: uint32x4_t, op: u32, old: u128) -> u128 {
    let mask = vtstq_u32(
        vdupq_n_u32(op >> 21),
        lanes(0x00000001_00000002_00000004_00000008),
    );
    let bits = vbslq_u32(mask, value, lanes(old));
    let halves = vreinterpretq_u64_u32(bits);
    u128::from(vgetq_lane_u64::<0>(halves)) | (u128::from(vgetq_lane_u64::<1>(halves)) << 64)
}

#[test]
fn conversions_match_scalar_for_every_mask_and_scale() {
    for src in [
        0x8000_0000_0000_0000_8000_0001_007f_ffff,
        0x7f80_0000_ff80_0000_7fc0_0000_ff7f_ffff,
        0x4eff_ffff_cf00_0000_bfc0_0000_3fff_ffff,
        0x0000_0001_ffff_ffff_0100_0003_7fff_ffff,
    ] {
        for ext in 0x10..=0x17 {
            for mask in 0..16 {
                for dst in [0, 1, 2] {
                    let op = (mask << 21)
                        | (dst << 16)
                        | (1 << 11)
                        | ((ext >> 2) << 6)
                        | 0x3c
                        | (ext & 3);
                    let mut scalar = Vu0::default();
                    let mut simd = Vu0::default();
                    for vu in [&mut scalar, &mut simd] {
                        vu.write(1, src);
                        vu.write(2, !src);
                    }
                    scalar.execute_lanes::<false>(op).unwrap();
                    simd.execute(op).unwrap();
                    assert_eq!(scalar.registers, simd.registers, "op={op:#x}");
                }
            }
        }
    }
}

#[test]
fn vector_arithmetic_matches_scalar_registers_and_flags() {
    let inputs = [
        0x8000_0000_0000_0000_8000_0001_007f_ffff,
        0x7f80_0000_ff80_0000_7fc0_0000_ff7f_ffff,
        0x0080_0000_bf80_0000_3f80_0000_3f80_0001,
        0x4020_0000_3f7f_fffe_c060_0000_3e00_0000,
    ];
    for (n, &bits) in inputs.iter().enumerate() {
        for function in 0..=0x2e {
            if !matches!(function, 0..=15 | 0x18..=0x1c | 0x1e | 0x20..=0x2a | 0x2c..=0x2e) {
                continue;
            }
            for mask in 0..16 {
                // Both in-place VF writes and masked ACC writes.
                for code in [
                    (1 << 6) | function,
                    ((function >> 2) << 6) | 0x3c | (function & 3),
                ] {
                    let op = (mask << 21) | (2 << 16) | (1 << 11) | code;
                    let init = || {
                        let mut vu = Vu0 {
                            acc: inputs[(n + 2) % 4],
                            i: bits as u32,
                            q: (bits >> 64) as u32,
                            status: 0x90,
                            ..Default::default()
                        };
                        vu.write(1, bits);
                        vu.write(2, inputs[(n + 1) % 4]);
                        vu
                    };
                    let mut scalar = init();
                    let mut simd = init();
                    scalar.execute_lanes::<false>(op).unwrap();
                    simd.execute(op).unwrap();
                    assert_eq!(simd.registers, scalar.registers, "op={op:#x}");
                    assert_eq!(simd.control(), scalar.control(), "op={op:#x}");
                    assert_eq!(simd.status, scalar.status, "op={op:#x}");
                }
            }
        }
    }
}
