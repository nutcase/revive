#!/bin/sh
# Optional local fixture. No downloads, firmware or disc content in the repo.
set -eu
cd "$(dirname "$0")/../../../../.."
rom=roms/ps2/OpenPS2BIOS-0.8-revive-v2.bin
iso=roms/ps2/RetroRegen-0.1.10.iso
mkdir -p target
out=$(mktemp -d target/ps2-menu.XXXXXX)
echo "Writing frames and logs to $out"
capture() {
    name=$1
    hash=$2
    shift 2
    log="$out/$name.log"
    target/release/examples/boot \
        --iso "$iso" "$@" --field 24 "$rom" 1500000000 "$out/$name.ppm" >"$log"
    grep -Fq 'USB Driver (Version 1.6.0)' "$log"
    grep -Fq 'USB MASS Driver v1.1' "$log"
    grep -Fq '#24 drawn field' "$log"
    echo "$hash  $out/$name.ppm" | shasum -a 256 -c -
}
cargo build --release --locked -p ps2-core --example boot
capture splash 2c385ab28eaf6a91da5fa555c8752f17bbe2a5d1236917b5d37b63be3d76a315 &
splash=$!
set -- --pad 1290000000:8 --pad 1310000000:0
capture menu 31023cc31843b57a402ca36b99279e43f327245de646004628af573ee6c3ce25 "$@" &
menu=$!
capture down 69c9377c9a7420fc2e6510d5a01d9d724665fb70b496adb359bd95704c7ad0cc "$@" \
    --pad 1340000000:40 --pad 1360000000:0
wait "$splash"
wait "$menu"
