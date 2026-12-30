#!/bin/sh
# Generate a local ROM0 from the original reset program; no firmware needed.
set -eu
cd "$(dirname "$0")/../../../.."
mkdir -p target
out=$(mktemp -d target/ps2-reset.XXXXXX)
llvm-mc -I crates/cores/ps2/examples -triple=mipsel -mcpu=mips3 -filetype=obj crates/cores/ps2/examples/reset.s -o "$out/reset.o"
llvm-objcopy -O binary --only-section=.text "$out/reset.o" "$out/reset.bin"
cargo run --release --locked -p ps2-core --example boot -- --ee-only "$out/reset.bin" 5000 "$out/reset.ppm" > "$out/trace.log"
cat "$out/trace.log"
grep -q 'reached EE kernel entry address 0x80001000' "$out/trace.log"
grep -qx 'KPUTCHAR: "EEIKD"' "$out/trace.log"
echo "a43c0b31af2c0963258e681049cdc86138f5768811200a193387ad27724dd238  $out/reset.ppm" | shasum -a 256 -c -
