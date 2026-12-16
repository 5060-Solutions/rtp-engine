// One process for one case. The optional "owned" case allocates a fresh datagram.
#include <pjlib.h>
#include <pjmedia/alaw_ulaw.h>
#include <pjmedia/rtp.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

enum { RING = 64, SAMPLES = 160, MAX_WIRE = 1212 };
enum mode { SEND, OWNED, PARSE, VOICE };
static uint8_t data[RING][MAX_WIRE];
static int16_t pcm[RING][SAMPLES];

static uint64_t nanos(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) abort();
    return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

// Force all stores to complete in the compiler, like black_box(slice) in Rust.
static void observe(const void *data_ptr, size_t len) {
    __asm__ volatile("" : : "r"(data_ptr), "r"(len) : "memory");
}

static uint64_t trial(enum mode mode, int size, unsigned count, int verify, uint64_t *elapsed) {
    const int pt = size == SAMPLES ? 0 : 96;
    const int step = size == SAMPLES ? 160 : 3000;
    pjmedia_rtp_session session;
    pjmedia_rtp_session_setting settings = {
        .flags = 0x0f, .default_pt = pt, .sender_ssrc = 0x12345678,
        .seq = 65503, .ts = 0xfffff000u - step
    };
    if (pjmedia_rtp_session_init2(&session, settings) != PJ_SUCCESS) abort();
    uint8_t output[MAX_WIRE], audio[SAMPLES];
    int16_t decoded[SAMPLES];
    uint64_t sum = 0;
    const uint64_t start = nanos();
    for (unsigned i = 0; i < count; ++i) {
        const unsigned k = i & (RING - 1);
        uint8_t *wire = data[k];
        if (mode != PARSE) {
            const uint8_t *payload = data[k] + 12;
            if (mode == VOICE) {
                pjmedia_ulaw_encode(audio, pcm[k], SAMPLES);
                payload = audio;
            }
            const void *header;
            int len;
            if (pjmedia_rtp_encode_rtp(&session, pt, k % 16 == 0, size, step,
                                       &header, &len) != PJ_SUCCESS || len != 12) abort();
            wire = mode == OWNED ? malloc(size + 12) : output;
            if (!wire) abort();
            memcpy(wire, header, 12);
            memcpy(wire + 12, payload, size);
            observe(wire, size + 12);
        }
        if (verify) fwrite(wire, 1, size + 12, stdout);
        if (mode == SEND || mode == OWNED) {
            sum += wire[3] + wire[7] + wire[size + 11];
            if (mode == OWNED) free(wire);
            continue;
        }
        const pjmedia_rtp_hdr *hdr;
        const void *slice;
        unsigned len;
        observe(wire, size + 12);
        if (pjmedia_rtp_decode_rtp(&session, wire, size + 12, &hdr, &slice, &len) != PJ_SUCCESS
            || len != (unsigned)size) abort();
        const uint8_t *payload = slice;
        sum += (uint64_t)pj_ntohs(hdr->seq) + pj_ntohl(hdr->ts) + pj_ntohl(hdr->ssrc)
             + hdr->pt + hdr->m + len + payload[0] + payload[len - 1];
        if (verify) {
            fwrite(hdr, 1, 12, stdout);
            fwrite(payload, 1, len, stdout);
        }
        if (mode == VOICE) {
            pjmedia_ulaw_decode(decoded, payload, len);
            observe(decoded, sizeof decoded);
            if (verify) fwrite(decoded, 1, sizeof decoded, stdout);
        }
    }
    *elapsed = nanos() - start;
    return sum;
}

int main(int argc, char **argv) {
    if (argc != 4) return 1;
    enum mode mode;
    if (!strcmp(argv[1], "send")) mode = SEND;
    else if (!strcmp(argv[1], "owned")) mode = OWNED;
    else if (!strcmp(argv[1], "parse")) mode = PARSE;
    else if (!strcmp(argv[1], "voice")) mode = VOICE;
    else return 2;

    const int size = atoi(argv[2]);
    const unsigned count = strtoul(argv[3], NULL, 10);
    if ((size != 160 && size != 1200) || (mode == VOICE && size != 160)) return 3;
    pj_log_set_level(0);
    if (pj_init() != PJ_SUCCESS) return 4;
    for (int k = 0; k < RING; ++k) {
        const size_t n = mode == VOICE ? sizeof pcm[k] : (size_t)size + 12;
        void *buf = mode == VOICE ? (void *)pcm[k] : (void *)data[k];
        if (fread(buf, 1, n, stdin) != n) return 5;
    }
    uint64_t elapsed;
    if (count == 0) {
        trial(mode, size, RING, 1, &elapsed);
    } else {
        trial(mode, size, count / 8, 0, &elapsed);
        uint64_t sum = trial(mode, size, count, 0, &elapsed);
        printf("%" PRIu64 " %" PRIu64 "\n", elapsed, sum);
    }
    pj_shutdown();
    return 0;
}
