// No PJMEDIA. Use the same C stdio and two writes with a fixed RTP header.
#include <stdio.h>
int main(void) {
    const unsigned char header[12] = {0x80, 0, 0, 42, 0, 0, 31, 64, 0, 0, 0, 7};
    unsigned char payload[160];
    if (fread(payload, 1, sizeof payload, stdin) != sizeof payload) return 1;
    if (fwrite(header, 1, sizeof header, stdout) != sizeof header ||
        fwrite(payload, 1, sizeof payload, stdout) != sizeof payload) return 5;
    return 0;
}
