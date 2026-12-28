#!/bin/sh
# Opt-in boot regression for the official OpenPS2BIOS v0.8 release.
set -eu
cd "$(dirname "$0")/../../../.."
rom=roms/ps2/OpenPS2BIOS-0.8.bin
if [ ! -f "$rom" ]; then
    echo "Place OpenPS2BIOS-0.8.bin from https://github.com/TamaribaEmu/OpenPS2BIOS/releases/tag/v0.8 in roms/ps2/" >&2
    exit 1
fi
echo "6d3237c86daf6572d020c26e61d9e4802283b051efee181ba74889b1d83436e4  $rom" | shasum -a 256 -c -
mkdir -p target
out=$(mktemp -d target/ps2-openbios.XXXXXX)
cargo run --release --locked -p ps2-core --example boot -- "$rom" 25000000 "$out/frame.ppm" > "$out/trace.log"
cat "$out/trace.log"
grep -Fq '[openbios:iop] ready' "$out/trace.log"
grep -Fq 'LoadExecPS2 rom0:OSDSYS' "$out/trace.log"
grep -Fq '[openbios:osd] drive 00000000' "$out/trace.log"
grep -Fq 'first drawn field' "$out/trace.log"
echo "a789997db609fab4679306f9731a7eea3879649aacbb8b8d63862544edc06eaa  $out/frame.ppm" | shasum -a 256 -c -
