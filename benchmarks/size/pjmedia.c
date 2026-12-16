// Packet construction only. PJMEDIA owns the RTP header.
#include <pjlib.h>
#include <pjmedia/rtp.h>
#include <stdio.h>

int main(void) {
    unsigned char payload[160];
    if (fread(payload, 1, sizeof payload, stdin) != sizeof payload) return 1;
    pj_log_set_level(0);
    if (pj_init() != PJ_SUCCESS) return 2;
    pjmedia_rtp_session session;
    // Set PT, SSRC, previous sequence and timestamp. Encoding advances both.
    pjmedia_rtp_session_setting settings = {
        .flags = 0x0f, .default_pt = 0, .sender_ssrc = 7, .seq = 41, .ts = 7840
    };
    if (pjmedia_rtp_session_init2(&session, settings) != PJ_SUCCESS) return 3;
    const void *header = NULL;
    int size = 0;
    if (pjmedia_rtp_encode_rtp(&session, 0, 0, sizeof payload, 160,
                               &header, &size) != PJ_SUCCESS || size != 12) return 4;
    if (fwrite(header, 1, 12, stdout) != 12 ||
        fwrite(payload, 1, sizeof payload, stdout) != sizeof payload) return 5;
    pj_shutdown();
    return 0;
}
