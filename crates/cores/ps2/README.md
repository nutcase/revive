# PS2 CPU and graphics experiment

This Rust core also runs in the
[Revive GUI](../../../README.md#playstation-2-experimental) for ISO files.
Standalone probes remain available. The Rust tests and the two synthetic
demos run offline without firmware.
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

## Digital pad and diagnostic menu

The stock v0.8 ROM lacks SIO2MAN and PADMAN. For an optional local
experiment, build a separate emulator-only ROM from the
[OpenPS2BIOS v0.8 source](https://github.com/TamaribaEmu/OpenPS2BIOS/tree/v0.8).
The build script copies the source into a fresh directory under `target/`.
It needs LLVM clang with MIPS support, llvm-objcopy, ld.lld, make, patch
and Python 3. On macOS with Homebrew LLVM and LLD installed, run

```sh
export PATH="$(brew --prefix llvm)/bin:$(brew --prefix lld)/bin:$PATH"
crates/cores/ps2/examples/openbios-pad/build.sh /path/to/OpenPS2BIOS-0.8
```

Copy the output named on the last line to
`roms/ps2/OpenPS2BIOS-0.8-revive-v2.bin`. Keep the stock ROM for the other
regressions. The patch adds a resident digital pad service to the IOP,
using the old PADMAN RPC IDs and a 64-byte double-buffered report.
The guest polls SIO2 over programmed I/O and sends samples to the EE over
SIF0. This implements a narrow RPC subset. It does not export full IRX
libraries or support pressure buttons, sticks, rumble or multitaps.
The patch context comes from Tamariba Devs' OpenPS2BIOS. Keep its
[MIT notice](examples/openbios-pad/LICENSE.OpenPS2BIOS) with the build.

The boot probe accepts repeated `--pad STEP:HEX` arguments in increasing
step order before `--field`. Each sets the entire port 0 button mask until
the next change. Use 8 for START, 40 for DOWN, 4000 for Cross, 0 to release.
The step count begins at reset. The drawn field counter resets with the GS.
For example, with a local RetroRegen 0.1.10 ISO, run

```sh
cargo run --release --locked -p ps2-core --example boot -- \
  --iso roms/ps2/RetroRegen-0.1.10.iso \
  --pad 1290000000:8 --pad 1310000000:0 --field 24 \
  roms/ps2/OpenPS2BIOS-0.8-revive-v2.bin 1500000000 menu.ppm
```

The optional regression runs three full boots in parallel, checks the
USB and mass storage driver logs and compares PPM hashes for the splash,
the menu with QUICK TEST selected, and the menu after DOWN selects
SYSTEM INFO. The checks are specific to these local inputs and timing.

```sh
crates/cores/ps2/examples/openbios-pad/check.sh
```

## Audio, memory card and snapshots

The same firmware patch adds a LIBSD subset and MCMAN/MCSERV services.
The current build registers the LIBSD exports only when the guest loads
`rom0:LIBSD`. This leaves discs free to load their own sound driver.
Revive automatically selects the v2 filename. Use `REVIVE_PS2_BIOS` to
select an earlier build for a save state created with that build.
The original pad-only ROM lacks these extensions. The IOP still probes
an unsupported CDVD subcommand and the newer pad service ID before fallback.

- AutoDMA on SPU2 cores 0 and 1 streams stereo PCM via DMA4 and DMA7.
  Streaming transfers raise completion interrupts at the PCM rate. The core
  emits a signed 16-bit stereo pair every 768 IOP ticks (48 kHz).
  RetroRegen's SOUND TEST exercises this path. CPU-heavy sections can
  fall below real time and cause gaps in host playback.
- Non-streaming DMA4 and DMA7 share 2 MiB of SPU2 RAM. These transfers
  complete on the next IOP tick. Each core has 24 ADPCM voices with
  pitch, four-point Gaussian interpolation, ADSR envelopes, key on/off,
  loop and end flags. The stereo mix routes core 0 through core 1.
  Both cores support separate dry and effect sends for ADPCM voices.
  Reverb uses the configured SPU2 RAM region, reflection taps, comb
  filters and two all-pass stages at 24 kHz. Voice timing and reverb
  resampling are approximate. AutoDMA bypasses reverb. Noise, modulation,
  volume sweeps and sample RAM interrupts are unsupported.
- The emulator-only MCSERV mailbox at IOP physical address `0x1f808400`
  implements file operations on a private 8 MiB volume in slot 1.
  When a game registers its own MCSERV (RPC ID `0x80000400`), the core
  recognizes the Revive v2 OpenPS2BIOS callback convention and serves the
  same volume. The firmware still delivers the reply via SIF0. Other BIOS
  builds may use a different calling convention. Supported operations include
  relative paths, directory changes, bytewise `*` and `?` searches, renaming
  and an estimate of free records in the last directory cluster.
  Names stay inside the volume. Capacity is approximate, with one KiB
  clusters and up to 1,024 entries. There is no raw flash, ECC, card
  authentication, formatting or exchange with native card images.
- Revive stores the checksummed card separately from the compressed
  machine state. The latter includes both CPUs, RAM, GS pixels, DMA
  progress, open card handles and audio timing. Loading keeps the
  mounted ISO, BIOS and current card and discards queued host audio.
  The frontend checks ISO identity and the core checks the BIOS digest.
  The standalone probe has no automatic on-disk card storage.
  Version 13 saves both VIF DMA return stacks, row and column registers,
  and partial register uploads. Older snapshots start with these cleared.
  Version 12 saves the IOP ticks until the next CD/DVD sector. Older snapshots
  resume a pending transfer with the first sector ready.
  Version 11 saves the current card directory. Older snapshots start at the root.
  Version 10 saves the right stick position. Older snapshots restore it centered.
  Version 9 saves ADPCM interpolation history, reverb cursors and filter
  state. Earlier snapshots start with zeroed filter history.
  Version 8 saves FOGCOL, FOG and the fog coefficients of pending vertices.
  Version 7 saves TEX1 for both rendering contexts. Older snapshots
  default to nearest sampling until the guest sets the filters again.
  Version 6 checks the contents of each file open for writing. Restored
  handles lose write access if the file changed or the snapshot predates
  these checks. The guest can still close and reopen the file.
  Version 5 saves ADPCM playback positions, decoded blocks and envelopes.
  Earlier versions resume voices on the next guest key-on command.
  Version 4 adds VU execution state, partial GIF transfers, the IPU FIFO
  and decoded output, GS depth and texture state, the left stick and
  SPU2 core 0 streaming. Older versions default these fields on load.
  Version 3 snapshots add the coprocessor accumulators, VIF uploads,
  GS strip and blend state, SPU2 RAM, timer 4 and pad negotiation.
  Version 2 snapshots include VU0 registers, DMA channels 1, 8 and 9,
  GS buffer settings and queued CDVD S command replies. Version 1
  snapshots load with those components reset. Older snapshots initialize
  the version 3 additions to defaults.

With the local RetroRegen 0.1.10 ISO, Quick Test reaches step 2 (Video
Output). Main RAM and sound RAM checks can leave the image unchanged
for a long time on the interpreter. The sound RAM and Mechacon + RTC
checks still report failures. The remaining interactive steps have
not all been verified.

## Interpreter timing

`Machine::run_slice` batches an unconditional EE self-branch with a NOP
delay slot in directly mapped RAM. During this wait, the IOP keeps running
and can also batch a NOP, jump back and NOP delay slot in RAM. Each batch
ends before a relevant timer, video, USB or audio event. Active transfers
fall back to individual steps. Both loops are checked against memory each
time. While the EE waits, the IOP can also execute ordinary instructions
from RAM and advance the device clocks together. MMIO, COP0 and event
cycles use individual steps. `Machine::step` remains the single-instruction
reference for probes.

While running user code between events, the interpreter executes each
instruction and keeps the IOP at its usual cadence. It advances the EE
clocks together, synchronizing before COP0 and device register accesses.
The IOP can batch its three-instruction wait loop even while the EE runs.
The scheduler preserves the IOP's position in the loop, including its
branch delay slot, and stops batching when the EE writes to IOP RAM.
An IOP write that arms a SIF transfer ends the batch before the next IOP
tick.

The EE translation cache separates fetches, data reads and writes,
tracks ASID and is discarded on TLB writes and state loads. Sequential
RAM blocks reuse the page translation and fetch each instruction after
the preceding stores, including stores through aliases.

On macOS running on Apple Silicon, the ARM64 EE recompiler is enabled by
default. Set `REVIVE_PS2_JIT=0` to force the EE interpreter or `REVIVE_PS2_JIT=1`
to explicitly enable the recompiler. Other platforms use the interpreter.

The recompiler translates hot integer, multiply/divide,
branch and delay slot instructions, MMI operations, scalar and quadword RAM
transfers and unaligned merge loads/stores. COP1 arithmetic, comparisons,
conversions, accumulator operations and transfers use ARM64 instructions.
VU0 macro instructions use NEON with per-lane write masks and MAC/status
updates. COP1/COP2 branches latch conditions before the delay slot. VU0
microprogram calls and VU reset writes return to the interpreter.

Compiled user blocks link directly
or use a tagged target table for register jumps. Kernel branches return to the
scheduler for idle detection. Each block checks its budget against the existing
IOP and device deadlines. Long blocks can return after four or eight
instructions, moving a cut back one instruction to keep a branch with its
delay slot. The scheduler still steps the IOP at the original boundary.
The recompiler reserves a 32 MiB code cache.

During forward VIF1 or GIF DMA, the first transfer precedes the EE fetch.
The JIT can defer further payload reads within one physical RAM page
while guarding that page against stores through all aliases. Transfers
catch up only for retired instructions. Chain tags, scratchpad transfers,
MMIO and the completion interrupt retain their original ordering.

RAM translations are cached by virtual page with write permission checks.
Writes to physical code pages invalidate all aliases and incoming links.
TLB writes, ASID changes and state loads discard compiled mappings.
A failed memory guard resumes interpretation at the access or, for a delay
slot, at its branch. MMIO, scratchpad, unsupported operations and unavailable
executable memory use the interpreter. Save states contain no native code.

For debugging with the JIT enabled, set `REVIVE_PS2_JIT_VERIFY=1`.
This disables chaining and replays each native block or completed prefix
with the interpreter. It checks control flow, GPRs, both HI/LO pairs, SA,
FPU registers and flags, VU0 vector, integer and control registers, and
the RAM spans touched by stores. Verification adds significant overhead.

On little-endian AArch64 builds with NEON, VU0 and VU1 share four-lane
implementations of add, subtract, multiply, multiply-add/subtract, MAX
and MIN. Each opcode selects a specialized operation and operand source.
Masked lanes are preserved and products are rounded separately. Other
targets use the scalar interpreter.

The GS resolves texture layout per primitive and clips wide triangles
by scanline. It has specialized paths for opaque and additive indexed
triangles and for alpha-blended RGBA triangles. Gouraud color interpolation
uses an exact integer reciprocal where the area permits it. Eligible sprites
use row copies or row blending. Overlapping rows preserve pixel order.

On Apple Silicon macOS, `REVIVE_PS2_METAL=1` enables experimental Metal
compute for triangles and large filtered sprites. At native resolution the
decoder queues up to 4,096 triangles. Enhanced modes group up to 2,048
visible triangles per batch. The compute kernel processes
ordered lists for 8×8 tiles. A single dispatch can mix textures, scissor
rectangles, alpha and depth tests, color masks, fog, opaque draws, source
alpha blending, addition and subtraction. It supports fixed UV and ST/Q,
nearest and bilinear sampling, clamp and repeat, 24/32-bit color and
4/8-bit indexed textures. Palette lookup precedes filtering.

Changes to the render target or depth base, texture feedback, VRAM transfers
and readback split the work. Small or sparse batches, unsafe address ranges
and coordinates outside the shader's precision bounds use the CPU. A full
queue can run on the GPU while the worker decodes the next commands.
Large 1:1 bilinear sprites with fractional U can still run together with
up to 64 dependent RGBA triangles on a separate specialized path.

On first use each GS instance moves VRAM, depth and RGB into shared Metal
buffers. CPU fallback draws use the same storage after a fence. The GPU reads
textures and palettes in place and writes directly to the buffers. Only
parameters, vertices and tile lists are uploaded. Enhanced sample planes
share one immutable Metal buffer for the vertices and tile lists of a pass.
Each plane supplies its own sample offset and checks its depth allocation
before dispatch. Each sample worker can enqueue up to eight consecutive
passes on its Metal queue. It fences the queue before CPU access and checks
the completion status of every pass. For larger triangles the shared tile
list omits tiles entirely outside any triangle edge, accounting for all
sample offsets. Save states contain the original byte arrays. A larger
display can reallocate RGB.

At native resolution the GS can submit one command buffer and continue
decoding while it runs. The worker can queue a contiguous PSMCT32 upload (up to 64 KiB),
one untextured clear and up to 8192 triangles in that order. It publishes
the GPU result before replaying queued work, readback, presentation, changes
that require synchronization or returning ownership to the EE. Unsupported
cases and pre-submit failures use the CPU. Execution errors stop the worker
because an in-flight command may have modified the surfaces. Metal defaults
to off because dispatch costs vary by scene. Set `REVIVE_PS2_METAL_STATS=1`
to log batch counts, indexed and total GPU triangles, triangles decoded ahead
of collection, initial surface copies, command bytes and cumulative wait time
per worker on exit.

The GUI defaults to native (1×) resolution. Set `REVIVE_PS2_SCALE=2` for 2×.
The native GS worker alone decodes GIF, assembles primitives, clips triangles
and latches sprite state. At 2× it sends prepared draws and ordered transfers
to four sample workers (two for horizontal 2×). They share the draw list,
contiguous texture uploads and Metal tile preparation. Each sample keeps
its own color, VRAM and depth for subsequent texture reads. The CPU draws
the native plane concurrently for guest readback and save states.
At 1×, after two drawn fields, the GS worker finishes each field in GIF
order while the EE starts the next one. At each field boundary the EE
collects the previous image, even if the current field has no new draws.
This adds one field of display latency, as in the enhanced modes.
`rgb()` and `dimensions()` keep reporting the completed image when
`run_slice` yields for input. A GS reset or resize discards pending
images and synchronizes native drawing before returning.

VU1 microprograms run on another worker during `run_slice`. It owns the VU1
registers and memories, and receives VIF1 unpacks and program starts in
order. PATH1 output keeps its place before later PATH2 and PATH3 words.
A VU reset, a VIF1 reset and every full synchronization take the state back.

On Apple Silicon Macs the VU1 worker enables its own ARM64 JIT by default.
Set `REVIVE_PS2_VU1_JIT=0` to disable it independently of the EE JIT.
The worker chains complete blocks through a table indexed by the micro PC.
When microcode changes, it clears the table and reuses compiled blocks only
after matching the PC and the full instruction bytes. Unsupported blocks,
split delay slots and short instruction budgets fall back to interpretation.
The code cache stays on the worker and is excluded from save states.

For debugging, `REVIVE_PS2_VU1_JIT_VERIFY=1` overrides the VU1 switch and
disables chaining. It replays each compiled block with the interpreter and
compares registers, delayed flags, data memory, control flow and the remaining
instruction budget.

GS register access, image readback, FIFO reset, BREAK,
single stepping, state saves and loads, and resolution changes synchronize
VU1 output and native drawing. Deferred VU1 and drawing errors surface at
the next synchronization point. Call `Machine::sync_graphics` to check for them explicitly.
Standalone machines run VU1 and draw synchronously until `set_double_resolution`
configures the worker threads.

Run `cargo test --release -p ps2-core batch` to compare batched execution
with single steps and check timer reads, interrupts and DMA replacing code.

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
  transfers, COP0 exceptions and paired TLB entries, scalar COP1 operations,
  four ungated timers, INTC and early RAM controller queries. Missing TLB
  entries fall back to direct windows. There is no refill handler emulation,
  privilege enforcement or cache model. CACHE and PREF have no effect.
  COP1 uses host f32 arithmetic without PS2 rounding or exception flags.
  The EE supports a subset of packed integer operations. VU0 supports
  LQC2, SQC2 and a subset of macro mode arithmetic, including masked
  vector and accumulator operations. Normal DMA transfers copy
  quadwords between main memory and the scratchpad on channels 8 and 9.
- The IOP implements a MIPS I subset with branch and load delays, system
  calls, interrupt dispatch, timers 4 and 5 and 2 MiB shared RAM.
  SIF0 and SIF1 implement a subset of bidirectional chain transfers and
  completion interrupts. Both ends must be armed. FIFO timing is omitted.
  Timing approximates one IOP step for every eight EE steps.
- The CD/DVD drive supports status, standby, stop, pause, seek, user data
  reads, framed DVD reads, a synthesized single-track TOC and cancellation.
  The IOP clock paces data reads at an approximate 4x DVD or 24x CD rate.
  DMA3 can split a sector across buffers without waiting twice.
  S commands can read the host clock in JST and update sticky status.
  Other S commands, seek latency, spindle speed and retry timing are unmodeled.
- The OHCI subset has two empty root ports, reset, power, start-of-frame
  interrupts, frame counter and HCCA frame writes. There is no endpoint
  processing, USB device emulation or host USB access. SIO2 separately
  supports one pad on port 0 with FIFO and DMA transfers. Direct polls
  support configuration, both sticks, L3/R3 and binary pressure values.
  The firmware's built-in pad RPC service remains digital.
- VIF0, VIF1 and GIF support two levels of CALL/RET in DMA source chains.
  VIF0 and VIF1 handle MPG, STROW, STCOL, masked V3-32 and unmasked
  V2-16 and V4-32/16/8 UNPACK with destination skipping. VIF1 MSCAL, MSCALF and
  MSCNT run microcode synchronously. The interpreter handles a subset
  of vector pairs, MTIR and MFIR register transfers, integer branches,
  delay slots, double buffering and XGKICK. FMAND approximates the
  four-cycle MAC flag delay by counting issued instruction pairs.
  Pipeline stalls are not modeled. Microprograms have an instruction limit.
  VU0 can also run uploaded code through VCALLMS.
- Channel 1 handles DIRECT packets and linear GS readback. GIF accepts
  a subset of PACKED, REGLIST and IMAGE packets. GS draws untextured
  lines and line strips with flat or interpolated colors and approximate
  AA1 coverage. It also draws sprites,
  triangles, strips and fans with affine UV or perspective STQ,
  partial alpha and depth testing, and approximate blending including
  source subtraction. UV and STQ triangles and sprites use the
  active context's TEX1 to select nearest or bilinear filtering at the
  base level. Indexed samples are filtered after palette lookup.
  Triangles use MMIN for positive fixed LOD and MMAG otherwise.
  Dynamic LOD and mipmap selection are not implemented.
  Linear VRAM and a separate
  depth buffer approximate the page layout. PSMZ24 uploads and readbacks
  pack three bytes per pixel with separate row strides. Indexed texture reads handle
  some 32-bit uploads viewed as PSMT4 or PSMT8. Palette lookup, clipping,
  contexts and scanout are incomplete. Missing or incorrectly shaded surfaces are expected.
- The IPU handles chained input on DMA4 and RGB32 output on DMA3.
  IDEC decodes a subset of MPEG-2 intra-coded 4:2:0 slices, including
  variable-length coefficients, inverse quantization, IDCT and color
  conversion. Decoding assumes a complete slice at input DMA completion.
  Inter-coded frames, BDEC and general MPEG playback are unsupported.

Hardware references used for this experiment include
[ITU-T H.262, tables B.14 and B.15](https://www.itu.int/rec/T-REC-H.262),
[GS User's Manual, section 8.3](https://www.scribd.com/document/784545197/GS-Users-Manual),
[PS2Tek's memory map](https://israpps.github.io/ps2tek/),
[boot sequence](https://israpps.github.io/ps2tek/PS2/BIOS/BootProcess.html),
[RDRAM initialization](https://israpps.github.io/ps2tek/PS2/EE/RDRAM_Init.html),
[CDVD commands](https://israpps.github.io/ps2tek/#cdvdncommands),
[CDVD S commands](https://israpps.github.io/ps2tek/#cdvdscommands),
[IOP DMA](https://israpps.github.io/ps2tek/#iopdma),
[SIF DMA](https://israpps.github.io/ps2tek/#sifdma),
[OHCI 1.0a](https://www.cs.usfca.edu/~cruse/cs698f11/hcir1_0a.pdf),
[PS2 USB](https://www.psdevwiki.com/ps2/index.php?section=1&title=USB),
[SIO2 registers](https://israpps.github.io/ps2tek/#sio2registers),
[PS2SDK pad RPC layout](https://github.com/ps2dev/ps2sdk/blob/master/ee/rpc/pad/src/libpad.c),
[PS2SDK memory card RPC](https://github.com/ps2dev/ps2sdk/blob/master/ee/rpc/memorycard/src/libmc.c),
[PS2SDK SPU2 registers](https://israpps.github.io/ps2sdk/spu2__mmio__hwport_8h_source.html),
[SPU sample and envelope formats](https://psx-spx.consoledev.net/soundprocessingunitspu/),
[PS2SDK audio streaming](https://github.com/ps2dev/ps2sdk/blob/master/iop/sound/audsrv/src/audsrv.c),
[IOP timers](https://israpps.github.io/ps2tek/#ioptimers),
[EE instruction decoding](https://israpps.github.io/ps2tek/PS2/EE/instruction_decoding.html),
[GIF tags](https://israpps.github.io/ps2tek/PS2/GIF/GIFtags.html),
[GS primitives](https://israpps.github.io/ps2tek/PS2/GS/Primitives.html),
[vertex attributes](https://israpps.github.io/ps2tek/PS2/GS/Vertex_Attributes.html),
[texture registers](https://israpps.github.io/ps2tek/PS2/GS/Textures.html)
and [sprite coordinates](https://jbit.net/Pixel_Perfect_Sprites_on_the_PS2/).
