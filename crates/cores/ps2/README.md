# PS2 CPU and graphics experiment

This is a standalone Rust workspace member with no dependencies. Revive's SDL
launcher does not yet offer PS2. No other emulator, firmware, or game data
is needed to run these tests.

## Reproduce on macOS

Run these commands from the workspace root. The Rust tests use synthetic
programs. Only the sunset demo needs LLVM with the MIPS backend.

```sh
cargo test --release --locked -p ps2-core
PATH="$(brew --prefix llvm)/bin:$PATH" crates/cores/ps2/examples/sunset.sh
```

The script assembles an original MIPS program with a single ELF load segment,
executes it on the Rust interpreter and checks the PPM file with shasum.
Outputs live in a fresh `target/ps2-sunset.*` directory. On Apple M2 the
arm64 release executable reached BREAK after 1,642 guest instructions.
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
- EE subset with 128-bit registers, scalar SLL, ADDU, ADDIU, ORI and LUI,
  J/JAL and BEQ/BNE with delay slots, and LQ/SQ quadword transfers.
- Direct SQ writes to the GIF FIFO at `0x10006000`. Only PACKED packets
  with one A+D descriptor are supported. The GS debug surface handles
  untextured sprites, RGB, context 1 offsets and inclusive scissoring.
- Unsupported instructions, unsupported packets and out-of-range accesses
  return errors. There is no kernel, BIOS boot, disc I/O, IOP, DMA, VU,
  interrupt scheduling, VRAM scanout, audio or controller support yet.
  The debug surface is a simplified drawing target. Real hardware would
  also need display setup.

Hardware references used for this experiment include
[PS2Tek's memory map](https://israpps.github.io/ps2tek/),
[EE instruction decoding](https://israpps.github.io/ps2tek/PS2/EE/instruction_decoding.html),
[GIF tags](https://israpps.github.io/ps2tek/PS2/GIF/GIFtags.html),
[GS primitives](https://israpps.github.io/ps2tek/PS2/GS/Primitives.html)
and [vertex attributes](https://israpps.github.io/ps2tek/PS2/GS/Vertex_Attributes.html).
