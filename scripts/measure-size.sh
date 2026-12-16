#!/bin/sh
# Only the selected package sources and measurement inputs go to Docker.
set -eu
cd "$(dirname "$0")/.."
image=rtp-engine-size:local
context=$(mktemp -d)
trap 'rm -rf "$context"' EXIT
mkdir "$context/benchmarks"
cp Cargo.toml Cargo.lock README.md "$context/"
cp -R src examples "$context/"
cp -R benchmarks/size "$context/benchmarks/"
docker build --file "$context/benchmarks/size/Dockerfile" --tag "$image" "$context"
docker run --rm --network=none "$image"
