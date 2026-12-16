// The standard C startup and stdio from the PJMEDIA probe, with Rust providing
// the RTP header. Pass fields by value to the separately linked Rust archive.
#include <stdint.h>
#include <stdio.h>
struct header { uint8_t bytes[12]; uint32_t length; };
extern struct header probe_rtp_header(uint8_t, uint16_t, uint32_t, uint32_t);
int main(void) {
    unsigned char payload[160];
    if (fread(payload, 1, sizeof payload, stdin) != sizeof payload) return 1;
    struct header header = probe_rtp_header(0, 42, 8000, 7);
    if (header.length != 12) return 4;
    if (fwrite(header.bytes, 1, 12, stdout) != 12 ||
        fwrite(payload, 1, sizeof payload, stdout) != sizeof payload) return 5;
    return 0;
}
