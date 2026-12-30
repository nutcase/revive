// SPDX-License-Identifier: MIT
// Minimal ROM PADMAN RPC service for OpenPS2BIOS 0.8. One digital pad.
#include "openbios/sif.h"
#include "openbios/iop.h"

#define SIO32(off) (*(volatile uint32_t *)(0xbf808200u + (off)))
#define SIO8(off) (*(volatile uint8_t *)(0xbf808200u + (off)))
static uint32_t area[2], seq;
static uint8_t sample[64] __attribute__((aligned(16)));

void pad_reset(void) {
    area[0] = area[1] = seq = 0;
}

uint32_t pad_call(uint32_t fno, const uint8_t *in, uint32_t len,
                  uint8_t *out, uint32_t cap) {
    if (fno != 1 || len < 20 || cap < 24) return 0;
    const uint32_t *arg = (const uint32_t *)in;
    uint32_t *res = (uint32_t *)out;
    unsigned port = arg[1];
    switch (arg[0]) {
    case 0x80000100: // open
        if (port < 2 && !arg[2] && arg[4] && !(arg[4] & 15)) {
            area[port] = arg[4];
            res[3] = 1;
        }
        break;
    case 0x8000010b: res[3] = 2; break;
    case 0x8000010c: res[3] = 1; break;
    case 0x8000010d:
        if (port < 2) area[port] = 0;
        res[3] = 1;
        break;
    case 0x8000010e: pad_reset(); res[3] = 1; break;
    }
    return 24;
}

// Called in the service thread when no SIF commands are waiting.
int pad_poll(void) {
    if (!area[0] && !area[1]) return 0;
    ++seq;
    for (unsigned p = 0; p < 2; ++p) {
        if (!area[p]) continue;
        SIO32(0x68) = 0x3bc;
        SIO32(0) = p | (5 << 8) | (5 << 18);
        SIO32(4) = 0;
        SIO8(0x60) = 1;
        SIO8(0x60) = 0x42;
        for (int i = 0; i < 3; ++i) SIO8(0x60) = 0;
        SIO32(0x68) = 0x3b1;
        unsigned timeout = 1000;
        while (!(SIO32(0x80) & 1) && --timeout) {}
        SIO32(0x80) = 1;
        ob_zero(sample, sizeof(sample));
        ob_copy(sample, &seq, 4);
        for (int i = 0; i < 5 && timeout; ++i) sample[8+i] = SIO8(0x64);
        if (sample[9] == 0x41 && sample[10] == 0x5a) {
            sample[4] = 6; // stable
            sample[6] = 1;
            sample[8] = 0;
            sample[10] = sample[11];
            sample[11] = sample[12];
            sample[12] = 0;
            sample[40] = 4;
            sample[45] = 1;
        }
        struct ob_sif0_segment s = {(uint32_t)sample, area[p] + 64 * (seq & 1), 4, 0};
        ob_iop_sif0_send_chain(&s, 1);
    }
    return 1;
}
