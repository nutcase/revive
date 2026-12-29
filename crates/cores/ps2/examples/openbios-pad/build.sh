#!/bin/sh
# Build a private copy of OpenPS2BIOS v0.8 with the digital pad, LIBSD and memory card services.
set -eu
if [ "$#" -ne 1 ] || [ ! -f "$1/src/iop/rpc.c" ]; then
    echo "usage: $0 /path/to/OpenPS2BIOS-0.8" >&2
    exit 2
fi
src=$(cd "$1" && pwd)
cd "$(dirname "$0")"
mkdir -p ../../../../../target
out=$(mktemp -d ../../../../../target/ps2-pad.XXXXXX)
cp -R "$src/src" "$src/osd" "$src/include" "$src/tools" "$src/Makefile" "$src/LICENSE" "$out/"
cp pad.c card.c sound.c "$out/src/iop/"
patch -d "$out" -p1 <service.patch
cd "$out"
make -j4 LD="${LD:-ld.lld}"
echo "$PWD/build/OpenPS2BIOS.bin"
