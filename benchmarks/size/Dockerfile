# The build sandbox only sees the public engine, examples and probes.
FROM rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS toolchain
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates cmake curl git libgstreamer-plugins-base1.0-dev \
    libgstreamer1.0-dev pkg-config python3-minimal && rm -rf /var/lib/apt/lists/*
WORKDIR /work
ARG OPT_LEVEL=s
ENV CFLAGS="-O${OPT_LEVEL} -ffunction-sections -fdata-sections" \
    CXXFLAGS="-O${OPT_LEVEL} -ffunction-sections -fdata-sections" \
    LDFLAGS="-Wl,--gc-sections" \
    CARGO_PROFILE_RELEASE_OPT_LEVEL=${OPT_LEVEL} CARGO_PROFILE_RELEASE_LTO=fat \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 CARGO_PROFILE_RELEASE_PANIC=abort \
    CARGO_PROFILE_RELEASE_STRIP=symbols CARGO_BUILD_JOBS=3 CMAKE_BUILD_PARALLEL_LEVEL=3
RUN curl -fsSL --retry 3 https://codeload.github.com/pjsip/pjproject/tar.gz/refs/tags/2.18 -o pj.tar.gz \
    && echo '3b5e875d6023e608b3230901cc50b08582d8483a647d0c11578ac29f39101634  pj.tar.gz' | sha256sum -c - \
    && tar xzf pj.tar.gz && cd pjproject-2.18 \
    && ./configure --disable-sound --disable-video --disable-ssl --disable-sdl --disable-ffmpeg \
    && make dep -j3 && make lib -j3 && make install

FROM toolchain AS engine
WORKDIR /work/engine
COPY Cargo.toml Cargo.lock README.md ./
COPY src ./src
COPY examples ./examples

FROM engine AS performance
ENV CARGO_PROFILE_RELEASE_LTO=off
COPY benchmarks/throughput/rtp.rs examples/throughput.rs
RUN cargo build --locked --release --no-default-features --example throughput \
    && cp target/release/examples/throughput /work/throughput-rust
WORKDIR /work
COPY benchmarks/throughput/rtp.c benchmarks/throughput/run.py ./
RUN cc $CFLAGS $LDFLAGS -Wall -Wextra -Werror -o throughput-pjmedia rtp.c $(pkg-config --static --cflags --libs libpjproject)
CMD ["python3", "run.py"]

FROM engine AS codecs
ENV CARGO_PROFILE_RELEASE_LTO=off
WORKDIR /work/engine/benchmarks/codecs
COPY benchmarks/codecs/Cargo.toml benchmarks/codecs/Cargo.lock benchmarks/codecs/probe.rs ./
RUN set -eu; for name in baseline current reuse; do \
        cargo build --release --locked --features "$name" && cp target/release/codec-probe "/work/probe-$name"; \
        cargo build --release --locked --features "$name,count" && cp target/release/codec-probe "/work/probe-$name-count"; \
    done
WORKDIR /work
COPY benchmarks/codecs/run.py ./
CMD ["python3", "run.py"]

FROM engine AS probes
WORKDIR /work
COPY benchmarks/size/*.c benchmarks/size/build-c.sh benchmarks/size/measure.py ./
RUN sh build-c.sh
WORKDIR /work/engine
COPY benchmarks/size/host.c benchmarks/size/host.rs benchmarks/size/host.sh /work/
RUN cargo build --release --locked --no-default-features --lib && sh /work/host.sh
COPY benchmarks/size/control.rs examples/control.rs
COPY benchmarks/size/packet.rs examples/packet.rs
RUN cargo build --locked --release --no-default-features --example packet --example control \
    && cp target/release/examples/control /work/rust-io-probe \
    && cp target/release/examples/packet /work/rtp-engine-probe
RUN cargo build --locked --release --no-default-features --features stream --example headless \
    && cp target/release/examples/headless /work/secure-g722-probe \
    && cargo build --locked --release --no-default-features --features stream,opus --example headless \
    && cp target/release/examples/headless /work/secure-opus-probe
RUN cargo build --locked --release --no-default-features --features video --example h264 --example vp8 \
    && cp target/release/examples/h264 /work/h264-probe \
    && cp target/release/examples/vp8 /work/vp8-probe
WORKDIR /work
RUN strip --strip-all /work/*-probe && python3 measure.py
CMD ["python3", "measure.py"]
