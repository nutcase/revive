// SPDX-License-Identifier: MIT
// Emulator-only mailbox for the memory card RPC service. The host
// resolves EE buffers and card files, never guest-supplied host paths.
#define MC_REG(n) (*(volatile uint32_t *)(0xbf808400u + (n)))
static uint32_t mc_call(uint32_t command, const uint8_t *in, uint32_t len,
                        uint8_t *out, uint32_t cap) {
    if (cap < 4) return 0;
    MC_REG(0) = (uint32_t)in & 0x1fffff;
    MC_REG(4) = len;
    MC_REG(8) = command;
    put32(out, MC_REG(8));
    if (command == 0xfe && cap >= 12) {
        put32(out + 4, 0x205);
        put32(out + 8, 0x206);
        return 12;
    }
    return 4;
}
