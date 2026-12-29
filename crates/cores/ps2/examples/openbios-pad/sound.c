// SPDX-License-Identifier: MIT
// LIBSD subset for stereo PCM streams. Re-arm one half of the IOP
// double buffer per DMA7 interrupt and notify the streaming IRX.
#define SD16(a) (*(volatile uint16_t *)(0xbf900000u + (a)))
#define DMA7(n) (*(volatile uint32_t *)(0xbf801500u + (n)))
static uint32_t pcm_base, half_bytes, bank;
static int looping;
typedef int (*sd_callback)(void *);
static sd_callback complete;

static void start_half(void) {
    DMA7(0) = pcm_base + bank * half_bytes;
    DMA7(4) = ((half_bytes >> 6) << 16) | 16;
    DMA7(8) = 0x01000201;
}
static int sd_irq(void *arg) {
    (void)arg;
    if (looping) {
        bank ^= 1;
        start_half();
    }
    if (complete) complete(0);
    return 1;
}
static int sd_init(int mode) {
    (void)mode;
    complete = 0;
    looping = 0;
    DMA7(8) = 0;
    SD16(0x5b0) = 0;
    ob_intr_release(0x28);
    if (ob_intr_register(0x28, sd_irq, 0) < 0) return -1;
    ob_intr_enable(0x28, 1);
    return 0;
}
static void sd_param(unsigned entry, uint16_t value) {
    unsigned index = entry >> 8;
    if (index >= 9 && index <= 16)
        SD16(0x760 + (entry & 1) * 40 + (index - 9) * 2) = value;
}
static sd_callback sd_callback_set(unsigned core, sd_callback cb) {
    if (core != 1) return 0;
    sd_callback old = complete;
    complete = cb;
    return old;
}
static int sd_block(unsigned core, unsigned mode, uint8_t *addr, unsigned size) {
    if (core != 1) return -1;
    if (mode == 2) {
        looping = 0;
        DMA7(8) = 0;
        SD16(0x5b0) = 0;
        return 0;
    }
    if ((mode & ~16u) || !addr || !size || (size & 127)) return -1;
    looping = mode & 16;
    pcm_base = (uint32_t)addr;
    half_bytes = looping ? size / 2 : size;
    bank = 0;
    SD16(0x5b0) = 2;
    start_half();
    return size;
}
static unsigned sd_status(unsigned core) {
    return core == 1 ? (bank << 24) | (DMA7(0) & 0xffffff) : 0;
}
static int sd_unsupported(void) { return -1; }
LIBRARY(sd, "libsd", 1, 5, 22);
static void sd_register(void) {
    for (unsigned i = 4; i < 22; ++i) sd.f[i] = FN(sd_unsupported);
    sd.f[4] = FN(sd_init);
    sd.f[5] = FN(sd_param);
    sd.f[18] = FN(sd_block);
    sd.f[20] = FN(sd_status);
    sd.f[21] = FN(sd_callback_set);
    ob_iop_register_builtin((void *)&sd, 22);
}
