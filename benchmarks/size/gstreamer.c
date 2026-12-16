// Packet construction only. No GStreamer plugins are loaded.
#include <gst/rtp/gstrtpbuffer.h>
#include <stdio.h>
#include <string.h>

int main(void) {
    unsigned char payload[160];
    if (fread(payload, 1, sizeof payload, stdin) != sizeof payload) return 1;
    gst_init(NULL, NULL);
    GstBuffer *buffer = gst_rtp_buffer_new_allocate(sizeof payload, 0, 0);
    GstRTPBuffer rtp = GST_RTP_BUFFER_INIT;
    if (!buffer || !gst_rtp_buffer_map(buffer, GST_MAP_WRITE, &rtp)) return 2;
    gst_rtp_buffer_set_payload_type(&rtp, 0);
    gst_rtp_buffer_set_seq(&rtp, 42);
    gst_rtp_buffer_set_timestamp(&rtp, 8000);
    gst_rtp_buffer_set_ssrc(&rtp, 7);
    memcpy(gst_rtp_buffer_get_payload(&rtp), payload, sizeof payload);
    gst_rtp_buffer_unmap(&rtp);

    GstMapInfo data = GST_MAP_INFO_INIT;
    if (!gst_buffer_map(buffer, &data, GST_MAP_READ)) return 3;
    if (fwrite(data.data, 1, data.size, stdout) != data.size) return 4;
    gst_buffer_unmap(buffer, &data);
    gst_buffer_unref(buffer);
    gst_deinit();
    return 0;
}
