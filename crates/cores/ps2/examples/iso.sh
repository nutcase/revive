#!/bin/sh
# macOS end-to-end disc test. The boot ROM resolves SYSTEM.CNF and loads the ELF.
set -eu
cd "$(dirname "$0")/../../../.."
rom=roms/ps2/OpenPS2BIOS-0.8.bin
echo "6d3237c86daf6572d020c26e61d9e4802283b051efee181ba74889b1d83436e4  $rom" | shasum -a 256 -c -
mkdir -p target
out=$(mktemp -d target/ps2-iso.XXXXXX)
mkdir "$out/disc"
llvm-mc -I crates/cores/ps2/examples -triple=mipsel -mcpu=mips3 -filetype=obj crates/cores/ps2/examples/sunset.s -o "$out/sunset.o"
llvm-objcopy -O binary --only-section=.text "$out/sunset.o" "$out/disc/REVIVE.ELF"
printf '%s\r\n' 'BOOT2 = cdrom0:\REVIVE.ELF;1' 'VER = 1.00' 'VMODE = NTSC' > "$out/disc/SYSTEM.CNF"
hdiutil makehybrid -iso -iso-volume-name REVIVE -o "$out/demo.iso" "$out/disc"
cargo run --release --locked -p ps2-core --example probe -- "$out/disc/REVIVE.ELF" "$out/direct.ppm"
echo "a43c0b31af2c0963258e681049cdc86138f5768811200a193387ad27724dd238  $out/direct.ppm" | shasum -a 256 -c -
for medium in cd dvd; do
    if [ "$medium" = cd ]; then type=12; else type=14; fi
    log="$out/$medium.log"
    cargo run --release --locked -p ps2-core --example boot -- --iso "$out/demo.iso" "--$medium" "$rom" 300000000 "$out/$medium.ppm" > "$log" || { cat "$log"; exit 1; }
    cat "$log"
    grep -Fq "[openbios:osd] drive 00000a$type" "$log"
    grep -Fq 'LoadExecPS2 cdrom0:\\REVIVE.ELF;1' "$log"
    grep -Fq 'exec entry=00100100' "$log"
    grep -Eq 'ISO sectors read: [1-9]' "$log"
    grep -Fq 'debugger BREAK' "$log"
    cmp "$out/direct.ppm" "$out/$medium.ppm"
    echo "$out/$medium.ppm matches direct ELF output"
done
