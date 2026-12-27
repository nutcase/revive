# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Overview

Revive is a unified SDL3/wgpu/egui launcher for the emulator cores vendored into this repository under `crates/cores/`. The frontend runs one active ROM at a time and routes system-specific behavior through `revive-core` adapters.

Vendored core crates:

- `crates/cores/nes` → `nes-emulator`
- `crates/cores/snes` → `snes-core` (crate name `snes_emulator`)
- `crates/cores/sg1000` → `sg1000-core`
- `crates/cores/mastersystem` → `mastersystem-core`
- `crates/cores/megadrive` → `megadrive-core`
- `crates/cores/pce` → `pce-core` (imported as `pce`)
- `crates/cores/n64` → `n64-core` (vendored Mupen64Plus-Next software core, privately loaded embedded library)
- `crates/cores/ps1` → `ps1-core` (vendored PCSX ReARMed C core, HLE BIOS, built with GNU make)
- `crates/cores/gameboy/core` → `emulator-core`
- `crates/cores/gameboy/gb` → `emulator-gb`
- `crates/cores/gameboy/gba` → `emulator-gba`

If a core's public API changes, the adapter for that system in `revive-core` has to be updated in lockstep. Upstream sibling repositories are no longer required for a local build; sync core changes into `crates/cores/` explicitly.

## Common commands

```sh
cargo run                           # open file picker
cargo run -- --select               # force file picker
cargo run -- <rom>                  # auto-detect system by extension
cargo run -- run <rom> --system nes # explicit system
cargo run -- run <rom> --cheats cheats/game.json
cargo run -- <rom> --no-audio

cargo build
cargo test                          # workspace tests
cargo test -p revive-cheat
cargo test -p revive-core detects_megadrive_bin_header
cargo test -p sg1000-core
cargo test -p mastersystem-core
cargo test -p nes-emulator save_state
cargo test -p snes-core
```

SDL3 is vendored via `sdl3 = { features = ["build-from-source-static", "raw-window-handle"] }`, so no system SDL install is required, but a C/C++ toolchain and CMake are. `.cargo/config.toml` sets `CMAKE_POLICY_VERSION_MINIMUM=3.5` to work around newer CMake versions rejecting the bundled build.

## Architecture

Workspace layout, default binary is `revive-cli`:

- **`revive-core`** — Defines the `CoreInstance` enum that wraps each backend (`NesAdapter`, `SnesAdapter`, `Sg1000Adapter`, `MasterSystemAdapter`, `MegaDriveAdapter`, `PceAdapter`, `GameBoyAdapter`, `GameBoyAdvanceAdapter`, `Ps1Adapter`, `N64Adapter`) and exposes a uniform surface: `load_rom`, `step_frame`, `frame` (returning a `FrameView` tagged as RGB24, RGBA8888, or BGRA8888), `audio_spec`/`drain_audio_i16`, `set_button`/`set_stick`, `memory_regions`/`read_memory`/`write_memory_byte`, `save_state_to_slot`/`load_state_from_slot`, `flush_persistent_save`. `SystemKind` and `VirtualButton` are the two abstractions every adapter translates to/from its native types. `detect_system` handles extension-based routing, with a `SEGA` header check as the only disambiguator for `.bin`.

- **`revive-cheat`** — UI-independent. `CheatSearch` runs incremental RAM scans (`SearchFilter` variants split into snapshot-needing vs. value-only in `needs_snapshot`). `CheatManager` persists `CheatEntry` lists as JSON. No dependency on `revive-core` — entries reference regions by string ID (`"wram"`, `"sram"`, `"cpu_ram"`, `"prg_ram"`, `"cart_ram"`, `"bram"`) which the CLI passes straight through to `CoreInstance::write_memory_byte`.

- **`revive-cli`** — The SDL3/wgpu/egui frontend. One ROM at a time, single event loop in `run_sdl_loop`. `FrameClock` paces the main thread using per-system native refresh rates (NES/SNES 60.0988, MD 59.9227, PCE 60, GB/GBA 59.7275; PS1 and N64 report the active NTSC/PAL rate). Each frame: poll events → apply cheats → `step_frame` → re-apply cheats → drain audio into an SDL3 audio stream → upload format-tagged frame data into a wgpu texture → render the optional egui cheat panel. Key mapping is per-system (`nes_keycode_button`, `snes_keycode_button`, etc.); state slots are handled in `handle_state_key` with Cmd+1-9 for load and Cmd+Shift+1-9 for save on macOS, and Ctrl+1-9 / Ctrl+Shift+1-9 on Windows/Linux.

- **`crates/cores/*`** — Vendored emulator cores copied from the original standalone projects. Keep local fixes here when they are required by Revive.

### Per-system quirks to be aware of

- **NES**: controllers are bitmasks (`nes_button_mask`), pushed to the core via `set_controller`/`set_controller2` on every press/release.
- **SNES**: audio uses `AUDIO_BACKEND=sdl_callback` — the env var is set around `SnesEmulator::new` and restored afterwards. Audio is pulled per-frame with a 60 Hz remainder accumulator in `drain_audio_i16`. Framebuffer is `u32` ARGB, exposed as BGRA8888 bytes.
- **SG-1000**: implemented as a separate `sg1000-core` crate, not as a Mega Drive mode. The core has a Z80 CPU, TMS9918A-style VDP, SN76489 PSG, 1 KiB mirrored work RAM, and active-low two-button controller ports. ROM auto-detection uses `.sg`/`.sg1000`; `.bin` remains explicit unless it has a Mega Drive `SEGA` header.
- **Master System**: implemented as a separate `mastersystem-core` crate, not as a Mega Drive mode. It shares the Z80/SN76489 family shape with SG-1000, but has its own SMS Mode 4 VDP path, CRAM, 8 KiB mirrored work RAM, standard 16 KiB bank mapper, and `.sms`/`.mk3` detection.
- **Mega Drive**: both pads default to 6-button. `step_frame` loops `step()` until `frame_ready`.
- **PC Engine**: joypad is an active-low byte (`pad_state` starts at `0xFF`). HuCard ROMs (`.pce`) load backup RAM (`.sav`) and BRAM (`.brm`) siblings to the ROM on boot; raw binaries are loaded at `$C000`. `flush_persistent_save` only writes if `hucard`.

- **PlayStation**: `Ps1Adapter` hosts the statically linked PCSX ReARMed libretro core with HLE forced and no firmware directory. Native globals require one thread-confined instance per process. CUE/BIN or a ZIP containing one CUE and its tracks loads through `ps1_disc`; the owned temporary extraction survives until native handles close. Native track paths must resolve against the CUE parent, preserving subdirectories. Card 1 is saved atomically in `states/ps1/<original-stem>/<sha256>/memory-card.mcd` every 60 frames when changed. State slots use `.psst`; bounded native stream reads reject invalid lengths and the Rust wrapper restores a pre-load snapshot after rejection. The core supplies the active NTSC/PAL frame rate, 44.1 kHz stereo, and RGBA frames; presentation stays 4:3 across resolution changes. No CHD, disc swapping, or analog pad in this initial integration. Run `cargo test -p ps1-core` for asset-free HLE/state regression coverage and the opt-in `ps1_local_disc` test for a local ZIP (see README). Read `crates/cores/ps1/UPSTREAM.md` before changing the vendored build or distributing binaries.

- **Nintendo 64**: `N64Adapter` uses a thread-confined Mupen64Plus-Next cached interpreter, CXD4 RSP and Angrylion software renderer. `.z64`/`.n64`/`.v64` ROMs normalize by magic header; no ZIP support. 8 MiB Expansion Pak and one controller with Controller Pak are enabled. `set_stick` supplies SDL-style signed axes separately from D-pad/C buttons. RAM region `rdram` is mirrored in guest big-endian byte order; native word-swapped writes use offset XOR 3. The embedded private shared image isolates symbols from PS1. Saves are atomic in `states/n64/<stem>/<normalized-rom-sha256>/cartridge.srm`; states use `.n64st` in the same directory and a ROM-bound checksum envelope with the displayed frame. Legacy slots are read-only fallbacks. The first ROM to import a stem-only battery save claims it via `cartridge.srm.owner`. Read `crates/cores/n64/UPSTREAM.md` for native patches, licensing and opt-in tests. `cargo test -p n64-core` includes an asset-free ARM64 coroutine ABI regression.

### State and save files

Save states live in `states/<system>/<rom-stem>/<sha256>/slot<N>.<ext>` (relative to CWD), created on demand. The shared `slots` module handles atomic checksummed slots for all systems except N64, which has its own envelope. Legacy slots are read-only fallbacks. Keep `.owner` markers with legacy files and sibling battery saves. Extensions include NES `.sav`, SNES `.sns`, SG-1000 `.sgs`, Master System `.smsst`, MD `.mdst`, PCE `.pcst`, GB `.gbst`, GBC `.gbcst`, GBA `.gbas`, PS1 `.psst`, N64 `.n64st`. PS1 card 1 and N64 cartridge/Controller Pak data are also flushed every 60 frames when changed. Other SRAM/backup is separate and flushed on clean exit only (`core.flush_persistent_save()` in the shutdown path — crashes skip it). Cheats default to `cheats/<system>/<rom-stem>/cheats.json`.

## Coding notes

- The `CoreInstance` match arms are exhaustive by design. Adding a method requires adding it on every adapter; adding a system requires a new enum variant plus matches in every `match self` block plus `detect_system`, `SystemKind::parse`/`label`/`state_dir`, and the CLI's `map_key`/`FrameClock`.
- `VirtualButton` is a superset of all systems' buttons. Adapters return `None` from their mapping helper for unsupported buttons and the `set_button` call is a no-op — don't assume every button maps.
- Memory region IDs are `&'static str` in `MemoryRegion` but `String` in `CheatEntry` (deserialized JSON). Keep the canonical IDs in sync between the adapter and the cheat-file documentation in `README.md`.
- Do not add title-specific hack code. Avoid ROM-name, ROM-hash, or single-game conditionals in adapters or cores; fix the underlying hardware behavior, timing, rendering, input, save-state, or mapper/emulation rule and cover it with a focused regression test where practical.
