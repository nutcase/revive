# PS2 CPU and graphics experiment

This is a standalone Rust workspace member with no dependencies. Revive's SDL
launcher does not yet offer PS2. The Rust tests and the two synthetic demos
run offline without firmware.
The optional BIOS and ISO regressions use a local copy of OpenPS2BIOS.

## Boot OpenPS2BIOS

Download the 4 MiB `OpenPS2BIOS-0.8.bin` from
[OpenPS2BIOS v0.8](https://github.com/TamaribaEmu/OpenPS2BIOS/releases/tag/v0.8)
by Tamariba Devs ([MIT license](https://github.com/TamaribaEmu/OpenPS2BIOS/blob/v0.8/LICENSE)).
Place it in the ignored `roms/ps2/` folder. Use it only with emulators.
The repository contains no BIOS image. From the workspace root run

```sh
crates/cores/ps2/examples/openbios.sh
```

This checks the release SHA-256, starts the EE and IOP from the same ROM0
at `0xbfc00000`, checks the IOP and EE logs and compares the rendered PPM
against the expected image hash. The script prints the output path under
`target/ps2-openbios.*/`. On Apple M2 the ROM ran its own EELOAD, launched
`rom0:OSDSYS`, queried the empty drive through IOP RAM and drew a 640 × 448
disc prompt via GIF DMA. The runner stopped on the first drawn field
after 15,451,358 EE steps. The core contains no firmware-specific dispatch.

To probe another local raw 4 MiB ROM0, use an unused output path.

```sh
cargo run --release --locked -p ps2-core --example boot -- roms/ps2/rom0.bin 25000000 frame.ppm
```

The step limit and output path are optional. The probe stops on a drawn
field or EE BREAK. Errors report recent EE addresses and captured consoles.
Retail BIOS boot and commercial game compatibility are unverified.

## Boot a local ISO through the CD/DVD drive

The standalone probe accepts a read-only ISO9660 image with 2,048-byte
sectors. It checks the primary volume descriptor and reads sectors on demand.
The guest BIOS locates `SYSTEM.CNF`, resolves `BOOT2` and loads the executable.

```sh
cargo run --release --locked -p ps2-core --example boot -- \
  --iso roms/ps2/demo.iso roms/ps2/OpenPS2BIOS-0.8.bin
```

ISO mode continues past the BIOS screens to EE BREAK, an unsupported
operation or the step limit (default 400 million). To capture the second
drawn field, use a fresh output path and an explicit step limit.

```sh
cargo run --release --locked -p ps2-core --example boot -- \
  --iso roms/ps2/demo.iso --dvd --field 2 \
  roms/ps2/OpenPS2BIOS-0.8.bin 40000000 starting.ppm
```

ISO files lack a reliable physical media type. The default is CD up to
360,000 sectors and DVD for larger images. Use `--cd` or `--dvd` after the ISO
path to override this heuristic. The current limit is 2,298,496 sectors for
single-layer DVD. Raw tracks, audio tracks, dual-layer DVDs, disc swapping
and compressed images are unsupported.

On macOS the following regression builds a temporary homebrew ISO with
`hdiutil`, boots it as both media types, and compares each complete PPM
byte for byte with direct ELF execution.

```sh
PATH="$(brew --prefix llvm)/bin:$PATH" crates/cores/ps2/examples/iso.sh
```

The generated demo ISO, logs and images stay under `target/ps2-iso.*/`.
The script requires the v0.8 ROM described above. The normal Rust test
suite has no firmware or external image dependency.

## Synthetic probes on macOS

Run these commands from the workspace root. The Rust tests use synthetic
programs. The assembly demos need LLVM with the MIPS backend.

```sh
cargo test --release --locked -p ps2-core
PATH="$(brew --prefix llvm)/bin:$PATH" crates/cores/ps2/examples/reset.sh
PATH="$(brew --prefix llvm)/bin:$PATH" crates/cores/ps2/examples/sunset.sh
```

The reset script builds an original ROM0 and uses `boot --ee-only` to
keep the IOP in reset. It exercises RDRAM initialization, copying code into
RAM, a jump to `0x80001000`, a timer interrupt, ERET and a normal channel 2
DMA transfer. It checks the console sequence `EEIKD` and the same image
hash as the direct ELF demo.

The sunset script assembles an original MIPS program with a single ELF load segment,
executes it on the Rust interpreter and checks the PPM file with shasum.
Outputs live in a fresh `target/ps2-sunset.*` directory. On Apple M2 the
arm64 release executable reached BREAK after 1,647 guest instructions.
The program sends one GIF tag and 326 payload quadwords, including 152 flat
sprites. Its 320 × 240 RGB output matched the source rectangles at all
76,800 pixels. This checks the implemented path only. It does not measure
hardware accuracy or game speed.

To run another small, trusted test program, supply an unused output path.

```sh
cargo run --release --locked -p ps2-core --example probe -- input.elf output.ppm
```

## Scope

- Direct boot of little-endian ELF32 MIPS executables in 32 MiB of low RAM.
  The program starts with zeroed registers. BREAK stops the probe, and the
  example runner limits execution to one million instructions.
- The EE implements scalar integer and branch operations, 128-bit register
  transfers, COP0 exceptions and paired TLB entries, FPU register transfers,
  four ungated timers, INTC and early RAM controller queries. Missing TLB
  entries fall back to direct windows. There is no refill handler emulation,
  privilege enforcement or cache model. CACHE and PREF have no effect.
- The IOP implements a MIPS I subset with branch and load delays, system
  calls, interrupt dispatch, timer 5 target interrupts and 2 MiB shared RAM.
  SIF0 and SIF1 implement a subset of bidirectional chain transfers and
  completion interrupts. Both ends must be armed. FIFO timing is omitted.
  Timing approximates one IOP step for every eight EE steps.
- The CD/DVD drive supports status, standby, stop, pause, seek, user data
  reads, framed DVD reads, a synthesized single-track TOC and cancellation.
  IOP DMA3 moves at most one sector per IOP step and accepts split transfers.
  Seek latency, spindle speed, retry timing and S commands are unmodeled.
- VIF reset, STCYCL and STMOD are available. The GIF FIFO accepts direct
  SQ and normal channel 2 DMA. Only PACKED packets with a single A+D
  descriptor are supported. Untextured sprites, context 1 offsets and
  scissoring draw to one RGB surface. DISPLAY1 controls its size.
  VSync is approximate. VRAM scanout, VU execution, audio and controllers
  are still missing.

Hardware references used for this experiment include
[PS2Tek's memory map](https://israpps.github.io/ps2tek/),
[boot sequence](https://israpps.github.io/ps2tek/PS2/BIOS/BootProcess.html),
[RDRAM initialization](https://israpps.github.io/ps2tek/PS2/EE/RDRAM_Init.html),
[CDVD commands](https://israpps.github.io/ps2tek/#cdvdncommands),
[IOP DMA](https://israpps.github.io/ps2tek/#iopdma),
[SIF DMA](https://israpps.github.io/ps2tek/#sifdma),
[IOP timers](https://israpps.github.io/ps2tek/#ioptimers),
[EE instruction decoding](https://israpps.github.io/ps2tek/PS2/EE/instruction_decoding.html),
[GIF tags](https://israpps.github.io/ps2tek/PS2/GIF/GIFtags.html),
[GS primitives](https://israpps.github.io/ps2tek/PS2/GS/Primitives.html)
and [vertex attributes](https://israpps.github.io/ps2tek/PS2/GS/Vertex_Attributes.html).
