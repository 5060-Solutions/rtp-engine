#!/bin/sh
set -eu
# Use the exact rlib from the --no-default-features build.
set -- rustc --edition=2024 --crate-type=staticlib -Copt-level=s -Cpanic=abort -Clto=fat -Ccodegen-units=1 \
    --extern rtp_engine=target/release/librtp_engine.rlib
for directory in target/release/build/*/*/out target/release/deps; do
    if [ -d "$directory" ]; then set -- "$@" -L "dependency=$directory"; fi
done
"$@" /work/host.rs -o /work/libpacket.a
cd /work
# Keep the original dynamic builds and compare both hosts with the same
# compiler-runtime policy. System glibc stays dynamically linked in both.
# shellcheck disable=SC2086
cc $CFLAGS $LDFLAGS -Wall -Wextra -Werror -o rust-host-probe host.c libpacket.a -ldl -lpthread -lm
# shellcheck disable=SC2086
cc $CFLAGS $LDFLAGS -static-libgcc -Wall -Wextra -Werror -o rust-host-static-probe host.c libpacket.a -ldl -lpthread -lm
# shellcheck disable=SC2086,SC2046
cc $CFLAGS $LDFLAGS -static-libgcc -Wall -Wextra -Werror -o pjmedia-static-probe pjmedia.c $(pkg-config --static --cflags --libs libpjproject)
strip --strip-all rust-host-probe rust-host-static-probe pjmedia-static-probe
