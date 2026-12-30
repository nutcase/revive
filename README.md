# Revive

Revive is a Rust emulator development workspace and integrated SDL3/wgpu/egui
frontend for several vendored emulator cores. It is built for working on classic
console emulation, save states, memory maps, controller input, audio/video
timing, cheat search, and frontend integration in one local repository.

Only one title runs at a time. Revive selects the target system from the ROM
extension or an explicit `--system` option, and `revive-core` hides the API
differences between the underlying emulator cores.

The repository is useful for people searching for Rust emulator projects,
multi-system emulator frontends, NES/SNES/Game Boy/GBA emulator development,
Sega 8-bit and Mega Drive emulation, PC Engine emulation, SDL3 emulators,
wgpu frame presentation, egui tooling, save-state serialization, cartridge
mappers, PPU/video timing, APU/audio timing, and cheat or RAM search tools.

## Supported Systems

| System | `--system` values | ROM extensions |
| --- | --- | --- |
| NES / Famicom | `nes`, `fc`, `famicom` | `.nes` |
| SNES / Super Famicom | `snes`, `sfc`, `super-famicom`, `superfamicom` | `.sfc`, `.smc` |
| SG-1000 | `sg1000`, `sg-1000`, `sega-sg1000` | `.sg`, `.sg1000` |
| Master System / Mark III | `sms`, `mastersystem`, `master-system`, `sega-master-system`, `markiii`, `mark-iii` | `.sms`, `.mk3` |
| Mega Drive / Genesis | `md`, `genesis`, `megadrive`, `mega-drive` | `.md`, `.gen`, `.genesis`, `.bin` with a Mega Drive `SEGA` header |
| PC Engine / TurboGrafx-16 | `pce`, `pcengine`, `pc-engine`, `tg16`, `turbografx`, `turbografx-16` | `.pce` |
| Game Boy | `gb`, `gameboy`, `game-boy` | `.gb` |
| Game Boy Color | `gbc`, `gameboycolor`, `game-boy-color`, `gameboy-color` | `.gbc` |
| Game Boy Advance | `gba`, `gameboyadvance`, `game-boy-advance`, `gameboy-advance` | `.gba` |
| Nintendo 64 | `n64`, `nintendo64`, `nintendo-64` | `.z64`, `.n64`, `.v64` |
| PlayStation | `ps1`, `psx`, `playstation` | `.cue`, `.zip` containing one CUE and its tracks; raw `.bin` requires `--system ps1` |
| PlayStation 2 (experimental) | `ps2`, `playstation2`, `playstation-2` | `.iso` with a [local Revive BIOS](#playstation-2-experimental) |

NES / Famicom games use FirebrandX's [Smooth V2 (FBX)](https://www.firebrandx.com/nespalettes.html)
palette by default. The 64 colors are built into the NES core.

## Emulator Development

Revive is intentionally organized so emulator development work can happen at
the hardware-core layer while still being exercised through a shared desktop
frontend.

Good entry points:

- Emulator cores: `crates/cores/*`
- System adapters and common runtime API: `crates/revive-core`
- Cheat search and memory editing model: `crates/revive-cheat`
- SDL3/wgpu/egui frontend loop: `crates/revive-cli`
- Save-state examples: `crates/cores/gameboy/gb/src/state.rs` and `crates/cores/gameboy/gba/src/state.rs`
- Input, frame, audio, memory, save-state, and persistent-save integration:
  `crates/revive-core/src/adapters/`

Common emulator topics represented in the codebase include CPU stepping,
PPU/VDP rendering, APU/PSG audio, cartridge mappers, RAM and VRAM regions,
save-state formats, ROM detection, controller mapping, frame pacing, and
debugging through cheat/memory tools.

## Workspace Layout

The emulator cores are vendored into this repository under `crates/cores/`.
Sibling repositories are not required at build time.

```text
crates/cores/nes
crates/cores/snes
crates/cores/sg1000
crates/cores/mastersystem
crates/cores/megadrive
crates/cores/pce
crates/cores/ps1
crates/cores/ps2
crates/cores/n64
crates/cores/gameboy/core
crates/cores/gameboy/gb
crates/cores/gameboy/gba
```

Revive-specific crates are split by responsibility.

- `crates/revive-core`: system detection, emulator adapters, and the common runtime API
- `crates/revive-cheat`: UI-independent cheat search, cheat definitions, and JSON persistence
- `crates/revive-cli`: SDL3 + wgpu + egui frontend

## Requirements

- Rust toolchain
- C/C++ toolchain
- CMake
- GNU make (for the vendored PS1 and N64 native cores)
- Apple Silicon native builds are recommended on macOS

SDL3 is built through the `sdl3` crate's `build-from-source-static` feature, so
a system SDL3 installation is not required.

## Running

If no ROM is passed, Revive opens a local file picker.

```sh
cargo run
cargo run -- --select
cargo run -- <rom>
```

To select a system explicitly:

```sh
cargo run -- run <rom> --system nes
cargo run -- run <rom> --system snes
cargo run -- run <rom> --system sg1000
cargo run -- run <rom> --system sms
cargo run -- run <rom> --system megadrive
cargo run -- run <rom> --system pce
cargo run -- run <rom> --system gb
cargo run -- run <rom> --system gbc
cargo run -- run <rom> --system gba
cargo run -- run <disc.cue> --system ps1
cargo run --release -- run <rom.z64> --system n64
```

To run without audio:

```sh
cargo run -- <rom> --no-audio
```

To use an explicit cheat file:

```sh
cargo run -- <rom> --cheats cheats/custom.json
```

## Apple Silicon Builds

Revive keeps development and play builds separate. The default `cargo run`
path is still useful while editing, but the `release-native` profile is the
intended executable build: `opt-level = 3`, thin LTO, one codegen unit, and
stripped debug info. On Apple Silicon, the Apple aliases target
`aarch64-apple-darwin` with `target-cpu=native`.

```sh
cargo run-native -- <rom>
cargo build-native
cargo run-apple -- --select
cargo run-apple -- <rom>
cargo build-apple
```

The normal `cargo run` path already builds core crates with `opt-level = 3` in
the dev profile, but the release-oriented aliases are better for actual play.

Runtime debug and trace environment flags are disabled in normal optimized
builds for hot-path performance. Enable them only for investigations:

```sh
cargo run-apple -p revive-cli --features snes-runtime-debug-flags -- <rom>
cargo run-apple -p revive-cli --features megadrive-runtime-debug-flags -- <rom>
cargo run-apple -p revive-cli --features gba-runtime-debug-trace -- <rom>
```

## Performance measurements

Set `REVIVE_PERF=1` to log mean/p95 CPU wall time every 300 frames:

```sh
REVIVE_PERF=1 cargo run-native -- <rom>
cargo test --release -p emulator-gba benchmark_gba_frames_and_snapshots -- --ignored --nocapture
cargo test -p revive-cli gpu_upload_preserves_rgb_rgba_bgra_colors_and_format_changes -- --ignored
```

The frontend separates core/cheats, audio, frame upload, UI, presentation and
frame pacing. Presentation includes surface/VSync waits; it does not measure GPU
execution time. Compare the same ROM/scene, audio settings and panel state in
release builds, without another build running in the background. The ignored
GBA benchmark uses a synthetic Mode 3 ROM and includes both unchanged VRAM and
VRAM writes on every scanline; it is not a commercial-game performance estimate.

GBA scanlines share immutable VRAM snapshots until the corresponding memory
changes. CPU/DMA writes, mirrored writes, external mutable memory access, reset
and state load invalidate that cache. Save states retain the original expanded
snapshot layout and historical scanline contents. SNES/PCE BGRA frames upload
directly to BGRA textures; NES/MD/SG-1000/SMS reuse audio output buffers. The
cheat panel captures only its active tab and swaps reusable current/previous
buffers. Pausing skips core/audio work and unchanged frame uploads; state keys,
memory edits and cheats invalidate the cached frame and memory view.

Revive opens the system default playback device in the background. If opening
or streaming fails, the game continues silently. Revive discards audio while
waiting and retries the default output five seconds after each failure. It
never selects another device on its own. Use `--no-audio` to skip all attempts.

Revive feeds SDL the core's native PCM (32 kHz stereo on SNES). SDL converts
it to the playback device's format. Queue limits use the input PCM rate.
Playback initially buffers 50 ms. If scheduling stalls empty the queue,
PS2 keeps the same refill threshold and other systems increase it up to
100 ms. Pausing and recovery also refill before resuming.
Brief frame overruns retain the original cadence so they do not accumulate into
an audio deficit. Set `REVIVE_AUDIO_DEBUG=1` to log underruns and buffer overflows. An opt-in
real-device diagnostic uses a temporary save directory (run it on its own):

```sh
REVIVE_AUDIO_TEST_ROM="$PWD/roms/nintendo64/Super Mario 64 (USA).z64" \
  cargo test --release -p revive-cli local_rom_audio_delivery -- --ignored --nocapture
```

`REVIVE_AUDIO_TEST_FRAMES` overrides the default 900 frames. Set
`REVIVE_AUDIO_TEST_MUTE=1` to run the diagnostic silently through the default
audio device. For PS2, set `REVIVE_AUDIO_TEST_PS2_SLOT` to a slot number
to start from an existing snapshot under the workspace root. Use an
absolute `REVIVE_PS2_BIOS` path. The diagnostic follows the GUI's PS2 scale
and field pacing. It reports the median and 95th percentile of the SDL queue
before each feed during playback. Device latency is additional.
Avoid concurrent builds during the measurement.

## ROM Detection

Revive detects systems from file extensions.

- `.nes`: NES
- `.sfc`, `.smc`: SNES
- `.sg`, `.sg1000`: SG-1000
- `.sms`, `.mk3`: Master System
- `.md`, `.gen`, `.genesis`: Mega Drive
- `.pce`: PC Engine
- `.gb`: Game Boy
- `.gbc`: Game Boy Color
- `.gba`: Game Boy Advance
- `.z64`, `.n64`, `.v64`: Nintendo 64
- `.iso`: experimental PlayStation 2 data discs
- `.bin`: Mega Drive only when a `SEGA` header is present

If detection fails, pass `--system` explicitly.

## Controls

Common controls:

- `Esc`: quit
- `Tab`: show or hide the side panel
- `F2`: open or close Controls (on some Macs, use `Fn + F2`)
- macOS: `Cmd + 1..9` loads state slots 1..9
- macOS: `Cmd + Shift + 1..9` saves state slots 1..9
- Windows/Linux: `Ctrl + 1..9` loads state slots 1..9
- Windows/Linux: `Ctrl + Shift + 1..9` saves state slots 1..9

### Gamepad and numeric keypad

**Press `F2` or open `Tab` → `Controls`** to pause the game and edit the
current system's player 1 controls. Choose **Numeric keypad** or **Gamepad**.
Press a key or button to highlight its assignment. Use the dropdown beside
an action to change it. Selecting an input already in use swaps the two
assignments. Stick axes and the regular keyboard layout stay fixed.

- **Save** applies both device layouts and writes `config/controls/<system>.json`
  in the working directory. All games for that system share the file.
- **Revert** cancels unsaved edits for both devices. Leaving Controls also
  discards unsaved edits.
- **Reset device** restores the displayed device's defaults. Press **Save**
  to keep them.

If a file cannot be read, Revive shows the error and uses the defaults.
An unsuccessful save leaves the previous bindings active.

#### Default assignments

All 12 systems accept simultaneous keyboard, numeric keypad and SDL3 gamepad
input for player 1. The first available gamepad connects automatically. You
can unplug it and reconnect during play. The keyboard works without a pad.
Losing focus or typing in the cheat panel releases game input.

Use the D-pad or left stick to move. On N64 the left stick controls analog
movement and the D-pad stays independent. Face buttons below refer to their
physical positions. Start and Back map to Start and Select where available.

| System | Bottom | Right | Left | Top | Other gamepad controls |
| --- | --- | --- | --- | --- | --- |
| NES, GB, GBC | B | A | — | — | |
| GBA | B | A | — | — | Shoulders for L/R |
| SNES | B | A | Y | X | Shoulders for L/R |
| SG-1000, Master System | 1 | 2 | — | — | |
| Mega Drive | B | C | A | Y | Shoulders for X/Z, Back for Mode |
| PC Engine | II | I | — | — | Start for Run |
| PS1, PS2 | Cross | Circle | Square | Triangle | Shoulders for L1/R1, triggers for L2/R2 |
| N64 | A | — | B | — | Shoulders for L/R, left trigger for Z, right stick for C |

On a **numeric keypad**, use `8` / `2` / `4` / `6` for up, down, left and right.
Use `7` / `9` / `1` / `3` for diagonals. Keypad Enter starts the game or
activates Run. The decimal key activates Select where available. Both the
number row and keypad digits work with the save and load shortcuts above.

| System | Keypad 5 | Keypad 0 | Other keypad controls |
| --- | --- | --- | --- |
| NES, GB, GBC | A | B | |
| GBA | A | B | `/` and `*` for L/R |
| SNES | A | B | `+` and `-` for X/Y, `/` and `*` for L/R |
| SG-1000, Master System | 1 | 2 | |
| Mega Drive | A | B | `+` for C, `/` `-` `*` for X/Y/Z, decimal for Mode |
| PC Engine | I | II | |
| PS1, PS2 | Circle | Cross | `+` and `-` for Triangle/Square, `/` and `*` for L1/R1, hold Option (Alt) with those keys for L2/R2 |
| N64 | A | B | Directions move the stick. Hold `+` for C buttons or `-` for D-pad directions. Decimal for Z, `/` and `*` for L/R |

### Keyboard

NES:

- Arrow keys: D-pad
- `Z` / `J`: A
- `X` / `K`: B
- `Return` / `Space`: Start
- `Backspace` / Shift: Select

SNES:

- Arrow keys: D-pad
- `D`: A
- `S`: B
- `W`: X
- `A`: Y
- `E`: L
- `Q`: R
- `Return` / `Space`: Start
- `Backspace` / Shift: Select

SG-1000:

- Arrow keys: D-pad
- `Z` / `J`: Button 1
- `X` / `K`: Button 2

Master System:

- Arrow keys: D-pad
- `Z` / `J`: Button 1
- `X` / `K`: Button 2

Mega Drive:

- Arrow keys: D-pad
- `A`: A
- `Z`: B
- `X`: C
- `S`: X
- `D`: Y
- `F`: Z
- `Q`: Mode
- `Return` / `Space`: Start

PC Engine:

- Arrow keys: D-pad
- `Z` / `J`: I
- `X` / `K`: II
- `Return` / `Space`: Run
- `Backspace` / Shift: Select

Game Boy / Game Boy Color:

- Arrow keys: D-pad
- `X` / `J`: A
- `Z` / `K`: B
- `Return` / `Space`: Start
- `Backspace` / Shift: Select

Game Boy Advance:

- Arrow keys: D-pad
- `X` / `J`: A
- `Z` / `K`: B
- `A`: L
- `S`: R
- `Return` / `Space`: Start
- `Backspace` / Shift: Select

Nintendo 64:

- Arrow keys control the analog stick; W / S / A / D control the D-pad.
- See the [N64 control table](#nintendo-64) for all keyboard and gamepad bindings.

## Cheat Panel

Press `Tab` to open a right-side cheat panel similar to the SNES frontend. When
the panel captures keyboard input, game input is released and text/UI input takes priority.

The panel has three tabs.

- `Controls` opens the [player 1 settings](#gamepad-and-numeric-keypad).
- `Hex Viewer`: inspect memory, jump to addresses, and edit values directly
- `Cheat Search`: take snapshots, filter candidate addresses, add cheats, and manage active cheats

Active Cheats supports:

- toggling entries on and off
- editing the value to write
- editing labels
- deleting entries
- saving and loading

By default, cheats are stored per game.

```text
cheats/<system>/<rom>/cheats.json
```

Examples:

```text
cheats/snes/Super F1 Circus Gaiden (Japan)/cheats.json
cheats/megadrive/Sonic The Hedgehog/cheats.json
```

If `--cheats <path>` is specified, that path is used instead. Systems other than PS2 also
look for an old `cheats/<rom>.json` file as a fallback.

## Cheat JSON Format

`revive-cheat` reads and writes the following JSON format.

```json
[
  {
    "region": "wram",
    "offset": 4660,
    "value": 153,
    "enabled": true,
    "label": "Example"
  }
]
```

Main region IDs:

- NES: `cpu_ram`, `prg_ram`
- SNES: `wram`, `sram`
- SG-1000: `wram`, `vram`
- Master System: `wram`, `cart_ram`, `vram`
- Mega Drive: `wram`
- PC Engine: `wram`, `cart_ram`, `bram`
- Game Boy: `wram`, `vram`, `oam`, `hram`, `cart_ram`
- Game Boy Color: `wram`, `vram`, `oam`, `hram`, `cart_ram`
- Game Boy Advance: `ewram`, `iwram`, `pram`, `vram`, `oam`
- PlayStation 2: `ram` (32 MiB EE main RAM, little-endian)
- Nintendo 64: `rdram` (guest big-endian byte addresses)

Game Boy / Game Boy Color `cart_ram` appears only when the cartridge exposes
backup RAM.

## Save States

Each game has a directory under the current working directory. The SHA-256
digest separates different games with the same filename. Revive uses the
cartridge contents (normalized byte order on N64 and no copier header on SNES),
the disc layout and ordered track contents for a PS1 CUE or ZIP,
or the complete ISO for PS2.

```text
states/<system>/<rom-stem>/<sha256>/slot<N>.<ext>
```

| System directory | Slot extension |
| --- | --- |
| nes | .sav |
| snes | .sns |
| sg1000 | .sgs |
| mastersystem | .smsst |
| megadrive | .mdst |
| pce | .pcst |
| gb | .gbst |
| gbc | .gbcst |
| gba | .gbas |
| ps1 | .psst |
| ps2 | .ps2st |
| n64 | .n64st |

Revive writes slots atomically and checks the game identity and checksum
before restoring a new-format slot. Loading while paused restores the saved
image. Older builds cannot read the new format.

Except on PS2, Revive also checks these older locations for missing slots.
Saving again writes to the new directory and keeps the old file intact.

```text
states/<system>/<rom-stem>/slot<N>.<ext>
states/<system>/<rom-stem>.slot<N>.<ext>  # non-NES
states/<rom-stem>.slot<N>.sav            # NES
```

Older NES and PS1 slots have no saved image. Resume emulation to refresh
the display. Some older NES saves also omit writable tile memory. In that
case, graphics may remain incomplete until the game rewrites its tiles.
Older PC Engine snapshots omit BRAM, so loading one preserves the current BRAM.

## Persistent Saves

NES, GB, GBC and GBA use a sibling `.sav` when the cartridge has backup
storage. SNES uses `.srm` and PC Engine HuCards use `.sav` and `.brm`.
If another cartridge owns that file, Revive uses `cartridge.<ext>` in
the game's slot directory. PS1 uses `memory-card.mcd`, PS2 uses
`memory-card.ps2mc` and N64 uses `cartridge.srm` in their slot directories.
Revive flushes changes every 60 emulated frames (fields for PS2). Exit
normally to flush pending saves.

**When upgrading games with duplicate names**, open the game that owns each
older battery save or memory card first. Load its old slots first as well.
For files without a reliable game identifier, including legacy NES and PS1
slots, Revive records the first game's identity in a sibling `.owner` file.
Keep that marker with the original. If an unmarked battery save or memory
card has an incompatible size, Revive reports an error and leaves it unclaimed.
Open the game that created the file first, then retry the other game. Legacy PS1 and N64 persistent saves
remain in place after import. Future writes go to the game's slot directory.

### Checking local games

The opt-in test copies ROMs to a temporary directory, checks RAM before and
after draining audio, then compares the paused and next frames and exposed
memory after loading and reopening. It scans the standard ROM folders for
`.nes`, `.sfc`, `.sg`, `.sms`, `.md`, `.pce`, `.gb`, `.gbc`, `.gba`, PS1 `.zip`
and N64 `.z64` files. Missing GB or GBC games use a small test program.

```sh
REVIVE_TEST_ROMS="$PWD/roms" cargo test --release -p revive-core --test system_states -- --ignored --nocapture
```

## Design

Revive is not an emulator that runs multiple cores at the same time. It is a
frontend that selects the right core for one ROM and presents a common UI.

### `revive-core`

`revive-core` hides emulator-specific differences behind adapters. The
`CoreInstance` enum wraps NES, SNES, SG-1000, Master System, Mega Drive, PC
Engine, Game Boy/Color, GBA, PlayStation, PlayStation 2, and Nintendo 64 implementations,
and exposes only the common
operations to the CLI.

- `load_rom`
- `step_frame`
- `frame`
- `audio_spec`
- `drain_audio_i16`
- `set_button`
- `set_stick` (analog input; unsupported cores ignore it)
- `memory_regions`
- `read_memory`
- `write_memory_byte`
- `save_state_to_slot`
- `load_state_from_slot`
- `flush_persistent_save`

To add another system, extend `SystemKind`, `CoreInstance`, ROM detection, input
mapping, state paths, and memory regions.

### `revive-cheat`

`revive-cheat` has no UI dependency. It only owns cheat searching and cheat
definition persistence.

- `CheatSearch`: candidate narrowing through RAM snapshots and filters
- `SearchFilter`: search conditions such as equal, changed, and increased
- `CheatManager`: add/remove `CheatEntry` values and save/load JSON

Cheats are represented as `region + offset + value`. The actual write target is
resolved by the `revive-core` adapter for the active system.

### `revive-cli`

`revive-cli` is the SDL3 + wgpu + egui frontend.

Main flow:

1. Read the ROM path from CLI arguments or the file picker.
2. Detect the system from the extension or `--system`.
3. Start the target core with `CoreInstance::load_rom`.
4. In the event loop, process input, save states, and cheat panel actions.
5. Each frame, run `apply_cheats -> step_frame -> apply_cheats`.
6. Feed samples into the audio queue.
7. Upload the frame using its RGB24/RGBA/BGRA format to a wgpu texture.
8. Draw the egui cheat panel on the right side.

When the panel is open, the viewport reserves the panel width on the right and
renders the game screen into the remaining area while preserving aspect ratio.

## Development Commands

```sh
cargo fmt
cargo clippy -p revive-core -p revive-cheat -p revive-cli --all-targets --no-deps -- -D warnings
cargo check -p revive-cli
cargo check --target aarch64-apple-darwin -p revive-cli
cargo test -p revive-core
cargo test -p revive-cheat
cargo build -p revive-cli
```

When a core changes, run the relevant package tests as well.

Examples:

```sh
cargo test -p nes-emulator save_state
cargo test -p snes-core
cargo test -p sg1000-core
cargo test -p mastersystem-core
cargo test -p megadrive-core
cargo test -p pce-core
cargo test -p emulator-gb
cargo test -p emulator-gba
cargo test -p n64-core
```

## Known Limitations

- Only one ROM can run at a time.
- Without `--cheats`, the Save action writes to `cheats/<system>/<rom>/cheats.json`.
- Cores are vendored under `crates/cores/`, so upstream core repository changes must be synced manually.
- Emulator accuracy, timing, and mapper behavior are still validated system by system; prefer focused regression tests for hardware fixes.


## PlayStation (HLE BIOS)

```sh
cargo run -- "roms/ps1/Momotarou Densetsu (Japan).zip"
cargo run -- "path/to/disc.cue"
```

PS1 uses the vendored PCSX ReARMed interpreter and software renderer with HLE
BIOS explicitly enabled. No Sony BIOS is included, downloaded, or required.
HLE compatibility varies by game; starting one title does not establish full
PS1 compatibility. The core's native frame rate is used for NTSC/PAL pacing.

A ZIP must contain exactly one CUE and every referenced track, with relative
paths preserved (for example, `disc/game.cue` can reference
`tracks/track.bin` beside it under `disc/`). Track paths are relative to the
CUE directory, independent of the launcher working directory. The ZIP is
extracted to an owned temporary directory and removed
when the core closes. Select an extracted CUE when an archive has multiple
CUEs. CHD, disc swapping, analog pads, and a second memory card are not part of
this initial integration. Raw BIN requires an explicit system to preserve
Mega Drive BIN detection.

| PS1 control | Keyboard |
| --- | --- |
| D-pad | Arrow keys |
| Cross / Circle | Z / X |
| Square / Triangle | A / S |
| L1 / R1 | Q / W |
| L2 / R2 | E / R |
| Start | Enter or Space |
| Select | Shift or Backspace |

Memory card 1 is stored as `states/ps1/<original-file-stem>/<sha256>/memory-card.mcd`.
Changed card data is saved atomically every 60 emulated frames and on clean
exit. ZIP extraction paths never determine save names. Save slots use the
existing shortcuts: **Cmd+Shift+1–9** to save and **Cmd+1–9** to load on macOS;
**Ctrl+Shift+1–9** / **Ctrl+1–9** on Windows/Linux. Files are `slot<N>.psst` in
the same directory. Rejected malformed state loads restore the previous state.
Main RAM is available to the cheat panel as `ram` (2 MiB).

See [PS1 upstream and build notes](crates/cores/ps1/UPSTREAM.md) for the pinned
source, local patches, build requirements, and GPL distribution obligations.
The macOS/Apple Silicon build is verified; other native targets require
validation, and this Makefile integration does not support MSVC.

Local verification with Momotarou Densetsu (Japan) covers boot/title, dialogue,
indoor/outdoor movement, menus, audio, and state/card reopening. This is not a
full playthrough or a compatibility guarantee for other games.

Automated tests require no retail assets. An additional opt-in local disc test
can exercise ZIP loading (including nested CUE/track paths), HLE boot,
audio/video, save states and reopening:

```sh
cargo test -p ps1-core -p revive-core -p revive-cli
REVIVE_PS1_TEST_ROM="roms/ps1/Momotarou Densetsu (Japan).zip" \
  cargo test -p revive-core --test ps1_local_disc -- --ignored --nocapture
```

## PlayStation 2 (experimental)

Use the [Revive OpenPS2BIOS build instructions](crates/cores/ps2/README.md#digital-pad-and-diagnostic-menu).
Name the current build `OpenPS2BIOS-0.8-revive-v2.bin`. Revive looks for
this file next to the ISO first, then in `roms/ps2/` under the working
directory. Rebuild older firmware with the current patch so discs can
load their own sound driver. Renaming the older file will not update it.
Neither firmware nor disc images ship with Revive.

Extract compressed discs to ISO first. Select the ISO in the file picker
or run the release build directly.

```sh
cargo run --release -- "roms/ps2/RetroRegen-0.1.10.iso"
cargo run --release -- "roms/ps2/Kingdom Hearts - Final Mix (Japan).iso"
```

Save states require the exact BIOS used to create them. Set
`REVIVE_PS2_BIOS` to the path of a raw 4 MiB ROM0 to override automatic
selection when loading a state made with a different build.

Kingdom Hearts Final Mix (Japan) has been tested through New Game,
the opening movie and the first movement tutorial with this BIOS.
Press Circle (X key) to dismiss the instructions and use the left stick
or arrow keys to move. The tutorial floor and character shadow are visible.
Some surfaces still have incorrect shading or textures. Later areas and full
audio have not been verified. Boot, movies and 3D scenes can run below real
time on Apple Silicon. The title bar shows elapsed time and sectors read
during startup. The GUI polls input between instruction batches and scales
PS2 video to 4:3 with bicubic filtering on the GPU. The GUI defaults to
native (1×) PS2 resolution to reduce CPU and memory usage. The GS and VU1
each run on a separate worker. Set `REVIVE_PS2_SCALE` before launching Revive
to select the sample grid. All modes display at 4:3.

| Value | Rendering | Example frame | Extra workers |
|---|---|---|---|
| `1` (default) | Native | 512×447 | 0 |
| `2x1` | Horizontal 2× | 1024×447 | 2 |
| `2` | Horizontal and vertical 2× | 1024×894 | 4 |

Each additional worker rasterizes an independent color and depth sample.
Guest VRAM stays at native resolution for readback and save states. Textures
and video retain their original detail. Both enhanced modes display each
image one field later (about 17 ms at 60 Hz) to overlap rendering with
emulation. Loading a state preserves the selected scale and shows the native
frame until the first enhanced image is ready. Unsupported
texture formats can leave missing surfaces.

At native PS2 resolution, FXAA and contrast adaptive sharpening (CAS) run
by default on the GPU before bicubic scaling. They affect the whole frame,
including text, without adding a field of buffering. Set `REVIVE_PS2_FILTER=off`
for bicubic scaling alone. Unset the variable or set it to `fxaa-cas` to
restore the default. Both enhanced scales ignore this option.

Set `REVIVE_PERF=1` to log timings every 300 frames.

On guest execution errors, Revive stops emulation and shows
the error in the title bar. Load an earlier slot to resume or press Escape
to quit. Saving a slot while stopped by an error is disabled.

| PS2 action | Keyboard | SDL gamepad |
| --- | --- | --- |
| Left stick | Arrow keys or numeric keypad | Left stick |
| Right stick | I / J / K / L (up / left / down / right) | Right stick |
| L3 / R3 | C / V or Option (Alt) + keypad − / + | Left / right stick click |
| D-pad | Arrow keys or numeric keypad | D-pad |
| Start / Select | Enter or Space / Shift or Backspace | Start / Back |
| Cross / Circle | Z / X | Bottom / right |
| Square / Triangle | A / S | Left / top |
| L1 / R1 | Q / W | Shoulders |
| L2 / R2 | E / R | Triggers |

Use F2 to pause and edit keypad and gamepad assignments. Save writes
`config/controls/ps2.json`. Escape closes the panel or quits when it is closed.
The Gamepad tab shows both sticks after deadzone correction. X increases
to the right and Y increases downwards. Both axes read zero at rest.
Games using SIO2 can poll both analog sticks on the first pad.
The gamepad D-pad and both sticks operate independently. Arrow keys and
numeric keypad directions also supply full stick deflection when the
physical left stick is centered. Button pressure is
either zero or full. Rumble is unavailable.

Press `Tab` and open **Cheat Search**. Choose 8, 16 or 32 bits, enter a
decimal value or a hexadecimal value prefixed with `0x`, and click **Apply**.
Searches use unsigned values at naturally aligned offsets. Change the value
in the game, then filter again to narrow the list. **Snapshot** sets a baseline
for comparisons such as **Decreased**. Changing the size resets the search.
Use **Add** to freeze a result. Active values are edited in hexadecimal.
**Save** writes `cheats/ps2/<ISO stem>/cheats.json`, loaded on the next launch.
PS2 JSON entries use `"region": "ram"` and an optional `"width": "16"` or
`"width": "32"`. Omitting the width selects 8 bits. Offsets and values are
decimal JSON numbers. Enabled entries apply before and after each field.

**Hex Viewer** accepts hexadecimal byte offsets from `00000000` through
`01FFFFFF`, optionally prefixed with `ram:`. Click **Refresh** for a new
snapshot or enable **Auto** for continuous updates. **Set** edits one byte.
Only physical EE RAM offsets are supported. Encrypted cheat device codes
and PNACH scripts are not supported.

- **Audio** mixes SPU2 ADPCM voices and streamed PCM at 48 kHz stereo.
  Playback starts with a 50 ms buffer. When emulation falls behind,
  the frontend extends short segments at their original pitch only
  while there is room in the playback queue. On macOS it requests
  256-frame device buffers to reduce latency. Slow scenes can still
  produce repeated sounds or gaps. ADPCM voices use four-point Gaussian
  interpolation and can feed the SPU2 reverb on each core. CD audio is
  unavailable. Use `--no-audio` to mute playback.
- **Memory card** slot 1 has a private 8 MiB virtual card per ISO. Slot 2
  is empty. Revive creates `memory-card.ps2mc` on the first flush after a
  write. In-game saves use the same card through the BIOS service and
  compatible game-loaded MCSERV modules. The card is flushed every 60
  fields when changed and on clean exit. Revive uses its own file-level
  format without raw card import or direct SIO2 card support.
- **Save states** use **Cmd+Shift+1–9** to save and **Cmd+1–9** to load
  on macOS (Ctrl on Windows/Linux). Save at the menu to skip the next
  boot. A slot requires the same ISO and BIOS. Saving flushes the card.
  Restoring a slot keeps the current card contents.

To check sound, card writes and state loading after reopening the ISO, put
the ISO and Revive BIOS at the paths above and run the local regression.
It uses a temporary directory for the card and slots.

```sh
cargo test --release -p revive-core --test ps2_local_disc -- --ignored
```

For the input regression, disconnect other gamepads. It checks automatic
SDL virtual pad selection and compares guest frames after moving, opening
System Info and returning to the menu.

```sh
cargo test --release -p revive-cli ps2_local_menu_with_keyboard_and_virtual_pad -- --ignored
```

## Nintendo 64

```sh
cargo run --release -- "roms/nintendo64/Super Mario 64 (Japan).n64"
cargo run --release -- run game.v64 --system n64
```

N64 uses the bundled Mupen64Plus-Next cached interpreter, CXD4 RSP and
Angrylion software renderer. No external emulator or BIOS installation is
required. `.z64`, `.n64`, and `.v64` cartridge dumps are validated and normalized
by their headers. N64 archives must first be extracted; PS1 CUE ZIP handling is
unchanged. Output stays 4:3, including resolution changes, with the cartridge's
NTSC/PAL pacing and stereo audio. Release builds are recommended.

Initial scope: one player, 8 MiB Expansion Pak, Controller Pak and cartridge
saves. 64DD, Transfer Pak, rumble, online play and high-resolution rendering
are not exposed.

### Controls

| N64 control | Keyboard | SDL gamepad |
| --- | --- | --- |
| Analog stick | Arrow keys | Left stick |
| D-pad | W / S / A / D | D-pad |
| A / B | Z / X | South / West face buttons |
| Z trigger | Shift | Left trigger |
| L / R | Q / E | Left / right shoulder |
| C up / down / left / right | I / K / J / L | Right stick |
| Start | Enter | Start |

The gamepad connects automatically and can be unplugged/reconnected. Analog
input has a radial deadzone; keyboard diagonals have a normalized magnitude.
Focus loss and UI keyboard capture release both buttons and the stick.

### Saves and cheats

Cartridge EEPROM/SRAM/FlashRAM and Controller Pak data share
`states/n64/<rom-stem>/<rom-sha256>/cartridge.srm`, written atomically every 60 frames when
changed and on clean exit. Existing saves are loaded at startup; invalid save
sizes report an error instead of silently replacing the file. State slots use
`slot<N>.n64st` in the same directory and the existing platform save/load keys.
The hash is computed after byte-order normalization. Different games with the
same filename use separate saves and slots. Equivalent dumps with the same
stem share them. New states include the displayed frame in the checksum so
loading while paused immediately restores both the image and memory. Older
states remain readable. Their image is redrawn from the restored video memory.

**Upgrading old saves:** The old `states/n64/<rom-stem>/cartridge.srm` has no
ROM identifier. If you have several games with the same stem, open the game
that owns the old save first. Revive records its ID in `cartridge.srm.owner`
beside the original and writes future saves in the new directory. The original
is preserved. Old state slots are read only as a fallback and checked against
the ROM hash. Older Revive builds cannot load the new state format.

The memory panel exposes `rdram` in N64 guest byte-address order; existing
1-byte searches and frozen cheats work with
`cheats/n64/<rom-stem>/cheats.json`. Offsets start at zero, not at the virtual
CPU address `0x80000000`. GameShark-code import is not implemented.

### Performance on Apple Silicon

The default build uses four Angrylion workers, including the main thread.
They render the frame and then split large XRGB8888 frames into rows for
RGBA conversion. Apple Silicon uses NEON automatically for pixel conversion,
horizontal 2× interpolation and RSP accumulator saturation. The core also
skips the 8 MiB RDRAM copy until a tool requests a guest memory snapshot.

To measure core speed with scripted input and temporary saves, run the
following command from the repository root with a local cartridge dump.

```sh
cargo run --release -p n64-core --example n64_probe -- \
  "roms/nintendo64/Super Mario 64 (Japan).n64" 2400
```

On an Apple M2, the median of three 2,400-frame runs with that cartridge
gave the following results. The probe times `step_frame()` only. Window
presentation, frame pacing and audio playback are outside the measurement.
Timings vary with host load. For comparisons, repeat the probe under similar
conditions and use the same ROM, input sequence and frame count.

| Core time per frame | Before (`7af9a0c`) | After (`d75fa16`) | Reduction |
| --- | ---: | ---: | ---: |
| Mean | 4.83 ms | 3.82 ms | 21% |
| 95th percentile | 10.75 ms | 9.06 ms | 16% |

A separate 3,600-frame comparison found identical video and audio hashes
across the two builds. RDRAM hashes also matched every 600 frames.

### Validation

See [N64 upstream/build/validation notes](crates/cores/n64/UPSTREAM.md) for the
pinned source, native fixes, build dependencies, and opt-in local-ROM tests.

The local checks below use Super Mario 64 (Japan) on macOS with Apple Silicon.
They cover boot, scripted input, video/audio output, RDRAM access,
state restoration and continued execution, save-file reopening, rejection of
invalid saves/states, and coexistence with the PS1 core. This is not a full
playthrough or an all-games compatibility claim. Physical gamepad operation
and Linux/Windows builds have not been verified. Brief audio gaps can still
occur during long host scheduling stalls.

```sh
cargo test -p n64-core -p revive-core -p revive-cli
export REVIVE_N64_TEST_ROM="$PWD/roms/nintendo64/Super Mario 64 (Japan).n64"
cargo test --release -p n64-core -- --include-ignored --test-threads=1
cargo test --release -p revive-core --test n64_local_rom -- --ignored --nocapture
```
