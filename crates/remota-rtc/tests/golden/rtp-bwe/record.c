/* Runs a script of operations (one per line on stdin) through the original C and prints what it
 * did. `src/rtp/golden.rs` and `src/bwe/golden.rs` run the same scripts through the port. Not part
 * of the build; from the root of the repository:
 *
 *   T=reference/tailremote/tailrtc
 *   clang -std=c11 -O2 -ffp-contract=off -I$T/include -I$T/src \
 *     crates/remota-rtc/tests/golden/rtp-bwe/record.c $T/src/{bwe,rtp_rtcp,slab,tailrtc_send}.c \
 *     -o /tmp/record && /tmp/record < bwe.ops > bwe.out
 *
 * `-ffp-contract=off` matters: by default clang fuses a * b + c on arm64, which Rust never does.
 *
 * chaos.out comes from tests/test_bwe_chaos.c with the same flags, made to print for each seed the
 * last target and the FNV-1a digest of every frame's target_bps, sent_bps and queue_ms.
 */
#include "tailrtc_internal.h"

#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* tailrtc_send.c is linked for tailrtc_video_frame_packet_count only. */
void tailrtc_wake_io_thread(tailrtc_t *rtc) { (void)rtc; }
uint64_t tailrtc_now_ms(void) { return 0; }
int tailrtc_sctp_enqueue_text(tailrtc_sctp_t *s, const char *d, size_t n) { (void)s; (void)d; (void)n; return -1; }
int tailrtc_sctp_enqueue_binary(tailrtc_sctp_t *s, const uint8_t *d, size_t n) { (void)s; (void)d; (void)n; return -1; }

static int g_full; /* print whole packets and states instead of digests */

static uint64_t fnv(const void *data, size_t len)
{
    const uint8_t *p = data;
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < len; i++) h = (h ^ p[i]) * 0x100000001b3ULL;
    return h;
}

static void print_bytes(const uint8_t *p, size_t len)
{
    size_t shown = (g_full || len <= 48u) ? len : 32u;
    for (size_t i = 0; i < shown; i++) printf("%02x", p[i]);
    if (shown < len) printf("#%016" PRIx64, fnv(p, len));
}

static uint64_t f64_bits(double v)
{
    uint64_t b;
    memcpy(&b, &v, 8);
    return b;
}

static double bits_f64(const char *s)
{
    uint64_t b = strtoull(s, NULL, 16);
    double v;
    memcpy(&v, &b, 8);
    return v;
}

/* `-` is empty; else parts joined by `+`: hex bytes, or `@seed:len` for pseudo-random bytes. */
static uint8_t *bytes_of(char *spec, size_t *out_len)
{
    size_t cap = 16, len = 0;
    uint8_t *out = malloc(cap);
    for (char *save, *part = strtok_r(spec, "+", &save); part; part = strtok_r(NULL, "+", &save)) {
        if (part[0] == '-') continue;
        if (part[0] == '@') {
            char *colon;
            uint64_t x = strtoull(part + 1, &colon, 10);
            size_t n = strtoull(colon + 1, NULL, 10);
            while (len + n > cap) out = realloc(out, cap *= 2);
            for (size_t i = 0; i < n; i++) {
                x = x * 6364136223846793005ULL + 1442695040888963407ULL;
                out[len++] = (uint8_t)(x >> 56);
            }
        } else {
            size_t n = strlen(part) / 2;
            while (len + n > cap) out = realloc(out, cap *= 2);
            for (size_t i = 0; i < n; i++) {
                unsigned b;
                sscanf(part + 2 * i, "%2x", &b);
                out[len++] = (uint8_t)b;
            }
        }
    }
    *out_len = len;
    return realloc(out, len ? len : 1); /* exact size, for the address sanitizer */
}

/* ---- Bandwidth estimator ---- */

static tailrtc_bwe_t g_bwe;

static void print_bwe_scalars(void)
{
    static char text[4096];
    const tailrtc_bwe_t *b = &g_bwe;
    int n = 0;
#define I(v) n += snprintf(text + n, sizeof(text) - (size_t)n, " %lld", (long long)(v))
#define F(v) n += snprintf(text + n, sizeof(text) - (size_t)n, " %016" PRIx64, f64_bits(v))
#define BURST(x) I((x).valid); I((x).first_send_us); I((x).last_send_us); I((x).first_recv_us); I((x).last_recv_us)
    I(b->min_bps); I(b->max_bps); I(b->delay_target_bps); I(b->loss_target_bps);
    I(b->last_notified_bps); I(b->last_notify_us);
    I(b->has_sent_seq); I(b->last_sent_seq);
    I(b->has_ref_time); I(b->last_ref_time_24); I(b->ref_time_base_us);
    BURST(b->prev_burst); BURST(b->cur_burst);
    F(b->accumulated_delay_ms); F(b->smoothed_delay_ms);
    I(b->has_first_arrival); F(b->first_arrival_ms); F(b->last_trend_arrival_ms);
    F(b->prev_modified_trend); F(b->threshold_ms); F(b->overuse_time_ms);
    I(b->overuse_counter); I(b->num_deltas); I(b->trend_count); I(b->trend_head);
    I(b->bw_state); I(b->rate_state);
    I(b->last_rate_update_us); I(b->last_overuse_us); I(b->last_decrease_us);
    I(b->has_fb_max_send); I(b->fb_max_send_us);
    I(b->had_overuse); I(b->was_idle_alr); I(b->idle_exit_us); I(b->burst_ramp_until_us);
    I(b->ack_head); I(b->ack_count); F(b->acked_bps); F(b->fast_acked_bps);
    I(b->has_owd); I(b->owd_win_cur_us); I(b->owd_win_prev_us); I(b->owd_win_start_us);
    I(b->owd_anchor_us); I(b->last_owd_change_us); I(b->qdelay_high_since_us); F(b->qdelay_ms);
    I(b->sent_rate_head); I(b->sent_rate_count); I(b->sent_bucket_start_us); F(b->sent_bps);
    I(b->loss_win_recv); I(b->loss_win_lost); I(b->loss_win_start_us);
    I(b->last_loss_decrease_us); F(b->last_loss_rate);
    F(b->rtt_ms); F(b->min_rtt_ms); F(b->rtt_win_cur_ms); F(b->rtt_win_prev_ms); I(b->rtt_win_start_us);
#undef I
#undef F
#undef BURST
    if (g_full) printf(" %u%s\n", b->target_bps, text);
    else printf(" %u %016" PRIx64 "\n", b->target_bps, fnv(text, (size_t)n));
}

static void hash_u64(uint64_t *h, uint64_t v)
{
    for (int i = 0; i < 8; i++) *h = (*h ^ ((v >> (8 * i)) & 0xFFu)) * 0x100000001b3ULL;
}

static void print_bwe_rings(void)
{
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < TAILRTC_BWE_PKT_RING; i++) {
        const tailrtc_bwe_sent_pkt_t *s = &g_bwe.sent_ring[i];
        hash_u64(&h, s->valid);
        hash_u64(&h, s->twcc_seq);
        hash_u64(&h, s->size_bytes);
        hash_u64(&h, s->reported);
        hash_u64(&h, (uint64_t)s->send_time_us);
    }
    for (size_t i = 0; i < TAILRTC_BWE_FB_WIN / 64u; i++) hash_u64(&h, g_bwe.fb_reported[i]);
    for (size_t i = 0; i < TAILRTC_BWE_TREND_WINDOW; i++) {
        hash_u64(&h, f64_bits(g_bwe.trend_hist[i].arrival_ms));
        hash_u64(&h, f64_bits(g_bwe.trend_hist[i].smoothed_delay_ms));
    }
    for (size_t i = 0; i < TAILRTC_BWE_ACK_WINDOW; i++) {
        hash_u64(&h, (uint64_t)g_bwe.ack_ring[i].time_us);
        hash_u64(&h, g_bwe.ack_ring[i].bytes);
        hash_u64(&h, (uint64_t)g_bwe.sent_rate_ring[i].time_us);
        hash_u64(&h, g_bwe.sent_rate_ring[i].bytes);
    }
    printf("rings %016" PRIx64 "\n", h);
}

static int bwe_op(char **a)
{
    if (!strcmp(a[0], "bwe")) {
        tailrtc_bwe_init(&g_bwe, (uint32_t)strtoul(a[1], NULL, 10), (uint32_t)strtoul(a[2], NULL, 10));
        printf("bwe");
    } else if (!strcmp(a[0], "limits")) {
        tailrtc_bwe_set_limits(&g_bwe, (uint32_t)strtoul(a[1], NULL, 10), (uint32_t)strtoul(a[2], NULL, 10));
        printf("limits");
    } else if (!strcmp(a[0], "rtt")) {
        tailrtc_bwe_on_rtt(&g_bwe, bits_f64(a[1]), atoll(a[2]));
        printf("rtt");
    } else if (!strcmp(a[0], "irtt")) {
        uint32_t bps = 0;
        int rc = tailrtc_bwe_on_initial_rtt(&g_bwe, bits_f64(a[1]), &bps);
        printf("irtt %d %u", rc, bps);
    } else if (!strcmp(a[0], "sent")) { /* seq count time step size */
        for (int i = 0; i < atoi(a[2]); i++) {
            tailrtc_bwe_on_packet_sent(&g_bwe, (uint16_t)(atoi(a[1]) + i),
                                       atoll(a[3]) + i * atoll(a[4]), (uint16_t)atoi(a[5]), 0);
        }
        return 1;
    } else if (!strcmp(a[0], "fb")) {
        size_t len;
        uint8_t *pkt = bytes_of(a[2], &len);
        uint32_t bps = 0;
        int rc = tailrtc_bwe_on_twcc_feedback(&g_bwe, pkt, len, atoll(a[1]), &bps);
        free(pkt);
        printf("fb %d %u", rc, bps);
    } else if (!strcmp(a[0], "rings")) {
        print_bwe_rings();
        return 1;
    } else {
        return 0;
    }
    print_bwe_scalars();
    return 1;
}

/* ---- RTP, RTCP and slab ---- */

static tailrtc_rtp_sender_t g_sender;
static tailrtc_slab_t g_slab;
static tailrtc_rtcp_fir_state_t g_fir;

typedef struct {
    uint32_t idx;
    size_t cap;
    int commits_left; /* fail the commit after this many */
} sink_t;

static uint8_t *sink_acquire(void *ctx, size_t *cap)
{
    sink_t *s = ctx;
    *cap = s->cap;
    return tailrtc_slab_acquire_write(&g_slab, &s->idx);
}

static int sink_commit(void *ctx, size_t len)
{
    sink_t *s = ctx;
    if (s->commits_left-- == 0) return -1;
    tailrtc_slab_commit_write_ex(&g_slab, s->idx, (uint16_t)len,
                                 (uint8_t)tailrtc_rtp_sender_header_len(&g_sender),
                                 tailrtc_rtp_sender_twcc_offset(&g_sender), 7u);
    return 0;
}

static void print_sender(void)
{
    printf("sender %u %u %u %u %u %zu %u %zu\n", g_sender.ssrc, g_sender.seq, g_sender.packets_sent,
           g_sender.octets_sent, g_sender.last_rtp_ts, tailrtc_rtp_sender_header_len(&g_sender),
           tailrtc_rtp_sender_twcc_offset(&g_sender), tailrtc_rtp_effective_max_payload(&g_sender));
}

static void print_slot(const char *name, const tailrtc_slab_slot_t *slot)
{
    printf("%s %u %u %u %" PRIu64 " ", name, slot->len, slot->hdr_len, slot->twcc_offset, slot->enqueue_ms);
    print_bytes(slot->data, slot->len);
    printf("\n");
}

/* codec avcc ts key vps sps pps data cap free_slots commits */
static void frame_op(char **a)
{
    size_t vps_len, sps_len, pps_len, len;
    int h265 = !strcmp(a[1], "265"), avcc = atoi(a[2]), key = atoi(a[4]);
    uint32_t ts = (uint32_t)strtoul(a[3], NULL, 10);
    uint8_t *vps = bytes_of(a[5], &vps_len), *sps = bytes_of(a[6], &sps_len);
    uint8_t *pps = bytes_of(a[7], &pps_len), *data = bytes_of(a[8], &len);
    sink_t sink = {0, strtoull(a[9], NULL, 10), atoi(a[11])};
    tailrtc_video_frame_t vf;
    memset(&vf, 0, sizeof(vf));
    vf.codec = h265 ? TAILRTC_CODEC_H265 : TAILRTC_CODEC_H264;
    vf.data = data; vf.len = len; vf.is_avcc = avcc; vf.is_keyframe = key;
    vf.vps = vps; vf.vps_len = vps_len;
    vf.sps = sps; vf.sps_len = sps_len;
    vf.pps = pps; vf.pps_len = pps_len;

    uint32_t idx, filler = TAILRTC_SLAB_SLOTS - (uint32_t)atoi(a[10]);
    for (uint32_t i = 0; i < filler; i++) {
        tailrtc_slab_acquire_write(&g_slab, &idx);
        tailrtc_slab_commit_write(&g_slab, idx, 0, 0);
    }
    uint32_t count = tailrtc_video_frame_packet_count(&g_sender, &vf);
    int rc = h265
        ? tailrtc_h265_packetize_frame(&g_sender, data, len, avcc, ts, key, vps, vps_len, sps, sps_len,
                                       pps, pps_len, sink_acquire, sink_commit, &sink)
        : tailrtc_h264_packetize_frame(&g_sender, data, len, avcc, ts, key, sps, sps_len, pps, pps_len,
                                       sink_acquire, sink_commit, &sink);
    printf("frame %d %u %u %" PRIu64 "\n", rc, count, tailrtc_slab_used(&g_slab) - filler,
           atomic_load(&g_slab.drops));
    for (tailrtc_slab_slot_t *slot; (slot = tailrtc_slab_peek_slot(&g_slab, &idx)) != NULL;) {
        if (filler > 0) filler--;
        else print_slot("packet", slot);
        tailrtc_slab_release_read(&g_slab, idx);
    }
    print_sender();
    free(vps); free(sps); free(pps); free(data);
}

static int rtp_op(char **a)
{
    if (!strcmp(a[0], "sender")) { /* ssrc pt max_payload playout_ext twcc_ext */
        tailrtc_rtp_sender_init(&g_sender, (uint32_t)strtoul(a[1], NULL, 10), (uint8_t)atoi(a[2]), (uint16_t)atoi(a[3]));
        tailrtc_rtp_sender_set_playout_delay(&g_sender, (uint8_t)atoi(a[4]));
        tailrtc_rtp_sender_set_twcc(&g_sender, (uint8_t)atoi(a[5]));
        print_sender();
    } else if (!strcmp(a[0], "counters")) { /* seq packets octets */
        g_sender.seq = (uint16_t)atoi(a[1]);
        g_sender.packets_sent = (uint32_t)strtoul(a[2], NULL, 10);
        g_sender.octets_sent = (uint32_t)strtoul(a[3], NULL, 10);
    } else if (!strcmp(a[0], "playout")) {
        tailrtc_rtp_sender_set_playout_delay_bounds(&g_sender, (unsigned)atoi(a[1]), (unsigned)atoi(a[2]));
    } else if (!strcmp(a[0], "playout_rtt")) {
        tailrtc_rtp_sender_update_playout_delay(&g_sender, bits_f64(a[1]));
    } else if (!strcmp(a[0], "frame")) {
        frame_op(a);
    } else if (!strcmp(a[0], "report")) { /* clock now_us now_ms last_ms */
        uint8_t out[28];
        g_sender.last_rtp_mono_ms = strtoull(a[4], NULL, 10);
        int rc = tailrtc_rtcp_build_sr_clock(&g_sender, (uint32_t)strtoul(a[1], NULL, 10),
                                             strtoull(a[2], NULL, 10), strtoull(a[3], NULL, 10), out, 28);
        printf("report ");
        print_bytes(out, rc > 0 ? (size_t)rc : 0);
        printf("\n");
    } else if (!strcmp(a[0], "rtx")) { /* pt ssrc seq twcc_offset twcc_seq hdr_len cap packet */
        size_t len, hdr = strtoull(a[6], NULL, 10), cap = strtoull(a[7], NULL, 10);
        uint8_t *pkt = bytes_of(a[8], &len);
        uint8_t *out = calloc(1, cap + 1);
        int rc = hdr > len ? -1 : tailrtc_rtp_build_rtx_packet(
            pkt, hdr, len - hdr, (uint8_t)atoi(a[1]), (uint32_t)strtoul(a[2], NULL, 10), (uint16_t)atoi(a[3]),
            (uint8_t)atoi(a[4]), (uint16_t)atoi(a[5]), out, cap);
        printf("rtx %d ", rc);
        print_bytes(out, rc > 0 ? (size_t)rc : 0);
        printf("\n");
        free(pkt); free(out);
    } else if (!strcmp(a[0], "rtcp")) { /* ssrc now_us packet */
        size_t len;
        uint8_t *pkt = bytes_of(a[3], &len);
        tailrtc_rtcp_events_t ev;
        tailrtc_rtcp_parse_compound(pkt, len, (uint32_t)strtoul(a[1], NULL, 10), strtoull(a[2], NULL, 10), &g_fir, &ev);
        printf("rtcp %d %d %d %d %016" PRIx64 " fir %d %u nack", ev.got_rr, ev.got_pli, ev.got_fir, ev.got_nack,
               f64_bits(ev.rtt_ms), g_fir.has_seq, g_fir.last_seq);
        for (size_t i = 0; i < ev.nack_seq_count; i++) printf(" %u", ev.nack_seqs[i]);
        printf(" twcc %d ", ev.got_twcc);
        print_bytes(ev.twcc_pkt, ev.twcc_len);
        printf("\n");
        free(pkt);
    } else if (!strcmp(a[0], "nals")) { /* avcc data */
        size_t len, nal_len;
        uint8_t *data = bytes_of(a[2], &len);
        const uint8_t *nal;
        tailrtc_nal_cursor_t cur = {data, len, 0, atoi(a[1])};
        printf("nals");
        while (tailrtc_nal_next(&cur, &nal, &nal_len)) printf(" %td:%zu", nal - data, nal_len);
        printf("\n");
        free(data);
    } else if (!strcmp(a[0], "push")) { /* hdr_len twcc_offset enqueue_ms data */
        size_t len;
        uint8_t *data = bytes_of(a[4], &len);
        uint32_t idx;
        uint8_t *buf = tailrtc_slab_acquire_write(&g_slab, &idx);
        if (buf) {
            memcpy(buf, data, len);
            tailrtc_slab_commit_write_ex(&g_slab, idx, (uint16_t)len, (uint8_t)atoi(a[1]),
                                         (uint8_t)atoi(a[2]), strtoull(a[3], NULL, 10));
        }
        printf("push %d %u %" PRIu64 "\n", buf != NULL, tailrtc_slab_used(&g_slab), atomic_load(&g_slab.drops));
        free(data);
    } else if (!strcmp(a[0], "pop")) {
        uint32_t idx = 0;
        tailrtc_slab_slot_t *slot = tailrtc_slab_peek_slot(&g_slab, &idx);
        if (slot) {
            print_slot("pop", slot);
            tailrtc_slab_release_read(&g_slab, idx);
        } else {
            printf("pop none\n");
        }
    } else {
        return 0;
    }
    return 1;
}

int main(int argc, char **argv)
{
    (void)argv;
    g_full = argc > 1;
    tailrtc_slab_init(&g_slab);
    char *line = NULL;
    size_t cap = 0;
    while (getline(&line, &cap, stdin) > 0) {
        char *a[16] = {0};
        int n = 0;
        for (char *save, *w = strtok_r(line, " \n", &save); w && n < 15; w = strtok_r(NULL, " \n", &save)) a[n++] = w;
        if (n > 0 && !bwe_op(a) && !rtp_op(a)) {
            fprintf(stderr, "unknown operation: %s\n", a[0]);
            return 1;
        }
    }
    free(line);
    return 0;
}
