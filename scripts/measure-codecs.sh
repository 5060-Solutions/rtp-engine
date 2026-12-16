#!/bin/sh
# Only the public engine and synthetic benchmark go to Docker.
set -eu
cd "$(dirname "$0")/.."
image=rtp-engine-codecs:local
tar -cf - Cargo.toml Cargo.lock README.md src examples benchmarks/size/Dockerfile \
    benchmarks/codecs/Cargo.toml benchmarks/codecs/Cargo.lock benchmarks/codecs/probe.rs \
    benchmarks/codecs/run.py |
    docker build --file benchmarks/size/Dockerfile --target codecs \
        --build-arg OPT_LEVEL=3 --tag "$image" - >&2
docker run --rm --network=none --cpus=1 "$image" python3 run.py "$@"
