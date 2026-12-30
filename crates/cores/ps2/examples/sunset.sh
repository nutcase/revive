#!/bin/sh
# Run from anywhere in the checkout. Keep each run separate to avoid clobbering files.
set -eu
cd "$(dirname "$0")/../../../.."
mkdir -p target
out=$(mktemp -d target/ps2-sunset.XXXXXX)
llvm-mc -I crates/cores/ps2/examples -triple=mipsel -mcpu=mips3 -filetype=obj crates/cores/ps2/examples/sunset.s -o "$out/sunset.o"
llvm-objcopy -O binary --only-section=.text "$out/sunset.o" "$out/sunset.elf"
cargo run --release --locked -p ps2-core --example probe -- "$out/sunset.elf" "$out/sunset.ppm"
echo "a43c0b31af2c0963258e681049cdc86138f5768811200a193387ad27724dd238  $out/sunset.ppm" | shasum -a 256 -c -
