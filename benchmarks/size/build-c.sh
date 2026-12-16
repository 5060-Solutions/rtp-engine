#!/bin/sh
set -eu
# pkg-config and the image supply compiler flags as word lists.
# shellcheck disable=SC2086,SC2046
cc $CFLAGS $LDFLAGS -Wall -Wextra -Werror -o pjmedia-probe pjmedia.c $(pkg-config --static --cflags --libs libpjproject)
# shellcheck disable=SC2086,SC2046
cc $CFLAGS $LDFLAGS -Wall -Wextra -Werror -o gstreamer-probe gstreamer.c $(pkg-config --cflags --libs gstreamer-rtp-1.0)
# shellcheck disable=SC2086
cc $CFLAGS $LDFLAGS -Wall -Wextra -Werror -o c-io-probe control.c
strip --strip-all pjmedia-probe gstreamer-probe c-io-probe
