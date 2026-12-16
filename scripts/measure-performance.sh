#!/bin/sh
# Keep this context limited to the public probes and crate source.
set -eu
cd "$(dirname "$0")/.."
image=rtp-engine-performance:local
tar -cf - Cargo.toml Cargo.lock README.md src examples benchmarks/size/Dockerfile benchmarks/throughput |
    docker build --file benchmarks/size/Dockerfile --target performance --build-arg OPT_LEVEL=3 --tag "$image" -
docker run --rm --network=none "$image" python3 run.py "$@"
