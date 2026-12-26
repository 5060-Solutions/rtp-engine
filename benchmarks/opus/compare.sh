#!/bin/sh
# Compare stock and patched codec in temporary projects. Preserve Cargo's cache.
set -eu
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked --release --features native,count
src=$(cargo metadata --format-version 1 --features native,count --locked --offline --filter-platform "$(rustc -vV | sed -n 's/^host: //p')" | python3 -c '
import json,sys,pathlib
print(next(pathlib.Path(p["manifest_path"]).parent for p in json.load(sys.stdin)["packages"]
           if p["name"] == "opus-pure" and p["version"] == "0.2.7"))')
cp -R "$src" "$work/codec"
patch -d "$work/codec" -p1 <reuse.patch
cp probe.rs Cargo.lock "$work"
sed "s|path = \"../..\"|path = \"$PWD/../..\"|" Cargo.toml > "$work/Cargo.toml"
printf '\n[patch.crates-io]\nopus-pure = {path = "codec"}\n' >> "$work/Cargo.toml"
for variant in original patched; do
    if [ "$variant" = patched ]; then
        cargo build --manifest-path "$work/Cargo.toml" --release --offline --features native,count
    fi
    echo "$variant"
    OPUS_DUMP="$work/$variant" "$CARGO_TARGET_DIR/release/opus-probe" "$@"
done
cmp "$work/original" "$work/patched"
echo "All measured packets match."
