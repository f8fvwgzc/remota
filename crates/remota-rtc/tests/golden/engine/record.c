/* Runs the original's session code (tailrtc.c, tailrtc_media.c, tailrtc_send.c and
 * tailrtc_transport.c) on a scripted clock, socket and DTLS, and records every input and output.
 * `src/engine/golden.rs` replays the recordings through the port. Not part of the build; from the
 * root of the repository, with Mbed TLS installed by the original's own build script:
 *
 *   T=reference/tailremote/tailrtc
 *   M=$T/.deps/mbedtls-min
 *   clang -std=c11 -O2 -ffp-contract=off -I$T/include -I$T/src -I$M/include \
 *     crates/remota-rtc/tests/golden/engine/record.c \
 *     $T/src/{slab,sdp,sdp_answer,ice_stun,srtp_wrap,rtp_rtcp,bwe,sctp,sctp_data,tailrtc_crypto}.c \
 *     $T/src/{apple_alt,crypto/ecp_p256_alt}.c $M/lib/libmbedcrypto.a \
 *     -framework Security -framework CoreFoundation -o /tmp/record
 *   /tmp/record <profile: ice, lan, congested or edge> <seed> <iterations> > <profile>-<seed>.trace
 *
 * The recordings kept here have 250 iterations. A fourth argument, "v", records the state in full
 * instead of its digest. */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static int v_socket(int domain);
static int v_getsockname(struct sockaddr *a);
static ssize_t v_sendto(const void *buf, size_t len, const struct sockaddr *a);
static ssize_t v_recvfrom(void *buf, size_t cap, struct sockaddr *a, socklen_t *alen);
static int v_poll(struct pollfd *fds, int timeout_ms);
static int v_select(fd_set *r, struct timeval *tv);
static int v_clock(struct timespec *ts);
static int v_time(struct timeval *tv);
static int v_random(uint8_t *out, size_t len);
static int v_ok(void) { return 0; }

#define socket(d, t, p) v_socket(d)
#define bind(s, a, l) v_ok()
#define getsockname(s, a, l) v_getsockname(a)
#define setsockopt(s, l, o, v, n) v_ok()
#define pipe(p) ((p)[0] = 51, (p)[1] = 52, v_ok())
#define fcntl(...) v_ok()
#define write(fd, b, n) ((void)(b), (ssize_t)v_ok())
#define read(fd, b, n) ((void)(b), (ssize_t)v_ok())
#define close(fd) v_ok()
#define sendto(s, b, l, f, a, al) v_sendto(b, l, a)
#define recvfrom(s, b, l, f, a, al) v_recvfrom(b, l, a, al)
#define poll(f, n, t) v_poll(f, t)
#define select(n, r, w, e, t) v_select(r, t)
#define pthread_create(t, a, f, x) v_ok()
#define pthread_join(t, r) v_ok()
#define clock_gettime(c, ts) v_clock(ts)
#define gettimeofday(tv, z) v_time(tv)
#define tailrtc_random_bytes v_random

#include "tailrtc_internal.h"
#include "tailrtc.c"
#include "tailrtc_media.c"
#include "tailrtc_send.c"
#include "tailrtc_transport.c"

/* ---- State ---- */
static tailrtc_t *g;
static uint64_t vt = 10000000;
static uint64_t rnd_state = 42;
static int random_mode; /* 1: next call gives zeros, 2: next call fails */
static int verbose, dual = 1;
static int sock_err, sock_err_count;
static const char *stop_on = "";
static tailrtc_srtp_t *peer_srtp;

typedef struct { struct sockaddr_storage a; uint8_t d[2100]; size_t len; } pkt_t;
static pkt_t rxq[64];
static int rx_head, rx_tail;

typedef struct { uint8_t id[12]; struct sockaddr_storage dest; } check_t;
static check_t checks[4096];
static unsigned check_count;

static uint64_t twcc_sent_us[65536];
static uint16_t last_twcc, next_fb;
static int has_twcc;

/* ---- Output ---- */
static void out(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
}

static uint64_t fnv(const uint8_t *d, size_t n)
{
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < n; i++) h = (h ^ d[i]) * 0x100000001b3ULL;
    return h;
}

static const char *addr_text(const struct sockaddr *a)
{
    static char text[4][80];
    static int next;
    char *o = text[next++ & 3], ip[64];
    if (a->sa_family == AF_INET) {
        const struct sockaddr_in *s = (const void *)a;
        inet_ntop(AF_INET, &s->sin_addr, ip, sizeof(ip));
        snprintf(o, 80, "%s:%u", ip, ntohs(s->sin_port));
    } else {
        const struct sockaddr_in6 *s = (const void *)a;
        if (IN6_IS_ADDR_V4MAPPED(&s->sin6_addr)) {
            inet_ntop(AF_INET, s->sin6_addr.s6_addr + 12, ip, sizeof(ip));
            snprintf(o, 80, "%s:%u", ip, ntohs(s->sin6_port));
        } else {
            inet_ntop(AF_INET6, &s->sin6_addr, ip, sizeof(ip));
            snprintf(o, 80, "[%s]:%u", ip, ntohs(s->sin6_port));
        }
    }
    return o;
}

/* ---- Generator ---- */
static uint64_t gen = 1;
static uint32_t rnd(uint32_t n)
{
    gen ^= gen << 13;
    gen ^= gen >> 7;
    gen ^= gen << 17;
    return (uint32_t)((gen * 2685821657736338717ULL) >> 33) % n;
}
static int chance(uint32_t percent) { return rnd(1000) < percent * 10; }

/* ---- Operating system ---- */
static int v_socket(int domain)
{
    if (domain == AF_INET6 && !dual) return -1;
    return 50;
}

static int v_getsockname(struct sockaddr *a)
{
    if (a->sa_family == AF_INET6) ((struct sockaddr_in6 *)(void *)a)->sin6_port = htons(40000);
    else ((struct sockaddr_in *)(void *)a)->sin_port = htons(40000);
    return 0;
}

static int v_clock(struct timespec *ts)
{
    ts->tv_sec = (time_t)(vt / 1000000);
    ts->tv_nsec = (long)(vt % 1000000) * 1000;
    return 0;
}

static int v_time(struct timeval *tv)
{
    uint64_t us = 1700000000123456ULL + vt;
    tv->tv_sec = (time_t)(us / 1000000);
    tv->tv_usec = (suseconds_t)(us % 1000000);
    return 0;
}

static int v_random(uint8_t *o, size_t len)
{
    int mode = random_mode;
    random_mode = 0;
    if (mode == 2) return -1;
    for (size_t i = 0; i < len; i++) {
        rnd_state = rnd_state * 6364136223846793005ULL + 1442695040888963407ULL;
        o[i] = mode == 1 ? 0 : (uint8_t)(rnd_state >> 56);
    }
    return 0;
}

static void note_twcc(const uint8_t *p, size_t len)
{
    if (len < 24 || (p[0] & 0x10) == 0 || p[12] != 0xBE || p[13] != 0xDE) return;
    size_t end = 16u + 4u * tailrtc_rd_be16(p + 14);
    for (size_t i = 16; i < end && i < len;) {
        if (p[i] == 0) { i++; continue; }
        unsigned id = p[i] >> 4, n = (p[i] & 15u) + 1u;
        if (id == g->offer.twcc_ext_id) {
            last_twcc = tailrtc_rd_be16(p + i + 1);
            twcc_sent_us[last_twcc] = vt;
            has_twcc = 1;
        }
        i += 1 + n;
    }
}

static ssize_t v_sendto(const void *buf, size_t len, const struct sockaddr *a)
{
    const uint8_t *p = buf;
    vt += 7;
    if (sock_err_count > 0) {
        sock_err_count--;
        out("no %s %zu\n", addr_text(a), len);
        errno = sock_err;
        return -1;
    }
    out("tx %s %zu %016llx\n", addr_text(a), len, (unsigned long long)fnv(p, len));
    if (len >= 20 && p[0] == 0 && p[1] == 1) {
        check_t *c = &checks[check_count++ % 4096];
        memcpy(c->id, p + 8, 12);
        memset(&c->dest, 0, sizeof(c->dest));
        memcpy(&c->dest, a, a->sa_family == AF_INET ? sizeof(struct sockaddr_in) : sizeof(struct sockaddr_in6));
    } else if ((p[0] & 0xC0) == 0x80 && !(p[1] >= 192 && p[1] <= 223)) {
        note_twcc(p, len);
    }
    return (ssize_t)len;
}

static ssize_t v_recvfrom(void *buf, size_t cap, struct sockaddr *a, socklen_t *alen)
{
    if (rx_head == rx_tail) { errno = EAGAIN; return -1; }
    pkt_t *p = &rxq[rx_head++ % 64];
    size_t n = p->len < cap ? p->len : cap;
    memcpy(buf, p->d, n);
    socklen_t l = p->a.ss_family == AF_INET ? sizeof(struct sockaddr_in) : sizeof(struct sockaddr_in6);
    memcpy(a, &p->a, l);
    *alen = l;
    return (ssize_t)n;
}

/* ---- Scripted DTLS ---- */
struct tailrtc_dtls_s {
    int server, connected, failed, end;
    tailrtc_dtls_send_cb_t cb;
    void *ctx;
    uint8_t q[64][300];
    size_t ql[64];
    int qh, qt;
    int rx;
    unsigned made, ticks;
};
static int next_tick;

tailrtc_dtls_t *tailrtc_dtls_create(void) { return calloc(1, sizeof(tailrtc_dtls_t)); }
void tailrtc_dtls_destroy(tailrtc_dtls_t *d) { free(d); }
const char *tailrtc_dtls_fingerprint(const tailrtc_dtls_t *d) { (void)d; return "AA:BB"; }
int tailrtc_dtls_start(tailrtc_dtls_t *d, int server, const char *fp, tailrtc_dtls_send_cb_t cb, void *ctx)
{
    (void)fp;
    d->server = server; d->cb = cb; d->ctx = ctx;
    return 0;
}
static int d_drain(tailrtc_dtls_t *d)
{
    while (d->qh != d->qt) {
        if (d->cb(d->ctx, d->q[d->qh % 64], d->ql[d->qh % 64]) < 0) return 0;
        d->qh++;
    }
    return 1;
}
static void d_emit(tailrtc_dtls_t *d, uint8_t kind, size_t len)
{
    if (d->qt - d->qh >= 32) d->qh++;
    uint8_t *p = d->q[d->qt % 64];
    memset(p, 0x55, 300);
    p[0] = kind; p[1] = 254; p[2] = 253;
    p[3] = (uint8_t)(d->made >> 8); p[4] = (uint8_t)d->made;
    d->ql[d->qt++ % 64] = len;
    d->made++;
}
static void d_keys(tailrtc_srtp_keys_t *k, int swap)
{
    memset(k, 0, sizeof(*k));
    k->profile = TAILRTC_SRTP_AES128_CM_HMAC_SHA1_80;
    k->local_key_len = k->remote_key_len = 30;
    for (int i = 0; i < 30; i++) {
        k->local_key[i] = (uint8_t)(i + (swap ? 101 : 1));
        k->remote_key[i] = (uint8_t)(i + (swap ? 1 : 101));
    }
}
/* byte 13: 1 connects, 3 fails; 14: datagrams to answer with; 15: messages it carries */
int tailrtc_dtls_feed_packet(tailrtc_dtls_t *d, const uint8_t *b, size_t len, tailrtc_srtp_keys_t *keys)
{
    if (d->failed) return -1;
    int code = len > 15 ? b[13] : 0, answers = len > 15 ? b[14] : 0, messages = len > 15 ? b[15] : 0;
    for (int i = 0; i < answers; i++) d_emit(d, 22, 40u + d->made % 50u);
    (void)d_drain(d);
    if (d->connected) {
        d->rx += messages;
        if (code == 3) d->end = 1;
        return 2;
    }
    if (code == 3) { d->failed = 1; return -1; }
    if (code != 1) return 0;
    d->connected = 1;
    d->rx += messages;
    d_keys(keys, 0);
    return 1;
}
int tailrtc_dtls_tick(tailrtc_dtls_t *d, tailrtc_srtp_keys_t *keys)
{
    if (d->connected || d->failed) return 0;
    if (!d->server && d->ticks % 10u == 0) d_emit(d, 22, 60);
    d->ticks++;
    (void)d_drain(d);
    int r = next_tick;
    next_tick = 0;
    if (r == 1) { d->connected = 1; d_keys(keys, 0); }
    if (r < 0) d->failed = 1;
    return r;
}
int tailrtc_dtls_is_connected(const tailrtc_dtls_t *d) { return d->connected && !d->failed; }
int tailrtc_dtls_read_app_data(tailrtc_dtls_t *d, uint8_t *o, size_t cap)
{
    (void)cap;
    if (!d->connected || d->failed) return -1;
    if (d->rx > 0) { d->rx--; memset(o, 0, 30); return 30; }
    if (d->end) { d->failed = 1; return -1; }
    return 0;
}
int tailrtc_dtls_write_app_data(tailrtc_dtls_t *d, const uint8_t *b, size_t len)
{
    (void)b;
    if (!d->connected || d->failed) return -1;
    if (d->qh != d->qt) return 0;
    out("app %zu\n", len);
    d_emit(d, 23, len < 250 ? len + 37 : 300);
    (void)d_drain(d);
    return (int)len;
}
int tailrtc_dtls_flush_tx(tailrtc_dtls_t *d)
{
    if (!d->connected || d->failed) return -1;
    return d_drain(d);
}
int tailrtc_dtls_has_pending_rx(const tailrtc_dtls_t *d) { return d->rx > 0 || d->end; }

/* ---- Events ---- */
static void ev(const char *name, unsigned long value)
{
    out("ev %s %lu\n", name, value);
    if (strcmp(stop_on, name) == 0) atomic_store(&g->stop_flag, 1);
}
static void on_connected(void *u) { (void)u; ev("connected", 0); }
static void on_disconnected(void *u) { (void)u; ev("disconnected", 0); }
static void on_keyframe(void *u) { (void)u; ev("keyframe", 0); }
static void on_bitrate(void *u, uint32_t b) { (void)u; ev("bitrate", b); }
static void on_open(void *u, const char *l) { (void)u; ev("open", strlen(l)); }
static void on_message(void *u, const uint8_t *d, size_t n) { (void)u; (void)d; ev("message", n); }

/* ---- Inputs ---- */
static struct sockaddr_storage addrs[24];
static int addr_count;
static int ts_heavy;

static void add_addr(const char *ip, uint16_t port)
{
    struct sockaddr_storage *s = &addrs[addr_count++];
    memset(s, 0, sizeof(*s));
    struct sockaddr_in *a4 = (void *)s;
    struct sockaddr_in6 *a6 = (void *)s;
    if (inet_pton(AF_INET, ip, &a4->sin_addr) == 1) {
        a4->sin_family = AF_INET;
        a4->sin_port = htons(port);
    } else {
        memset(s, 0, sizeof(*s));
        inet_pton(AF_INET6, ip, &a6->sin6_addr);
        a6->sin6_family = AF_INET6;
        a6->sin6_port = htons(port);
    }
}

static void deliver(const struct sockaddr_storage *from, const uint8_t *d, size_t len)
{
    pkt_t *p = &rxq[rx_tail++ % 64];
    p->a = *from;
    if (dual && from->ss_family == AF_INET) {
        struct sockaddr_in in = *(const struct sockaddr_in *)from;
        struct sockaddr_in6 *o = (void *)&p->a;
        memset(&p->a, 0, sizeof(p->a));
        o->sin6_family = AF_INET6;
        o->sin6_port = in.sin_port;
        o->sin6_addr.s6_addr[10] = o->sin6_addr.s6_addr[11] = 0xff;
        memcpy(o->sin6_addr.s6_addr + 12, &in.sin_addr, 4);
    }
    memcpy(p->d, d, len);
    p->len = len;
    out("> rx %s ", addr_text((const struct sockaddr *)from));
    for (size_t i = 0; i < len; i++) out("%02x", d[i]);
    if (len == 0) out("-");
    out("\n");
}

static size_t put_attr(uint8_t *p, size_t off, uint16_t type, const void *v, size_t n)
{
    tailrtc_wr_be16(p + off, type);
    tailrtc_wr_be16(p + off + 2, (uint16_t)n);
    memset(p + off + 4, 0, (n + 3u) & ~3u);
    memcpy(p + off + 4, v, n);
    return off + 4 + ((n + 3u) & ~3u);
}

static size_t seal(uint8_t *p, size_t off, const char *pwd)
{
    uint8_t mac[20], fp[4];
    tailrtc_wr_be16(p + 2, (uint16_t)(off - 20 + 24));
    tailrtc_hmac_sha1((const uint8_t *)pwd, strlen(pwd), p, off, mac);
    off = put_attr(p, off, 0x0008, mac, 20);
    tailrtc_wr_be16(p + 2, (uint16_t)(off - 20 + 8));
    tailrtc_wr_be32(fp, tailrtc_crc32(p, off) ^ 0x5354554Eu);
    return put_attr(p, off, 0x8028, fp, 4);
}

static void stun_header(uint8_t *p, uint16_t type, const uint8_t id[12])
{
    tailrtc_wr_be16(p, type);
    tailrtc_wr_be32(p + 4, 0x2112A442u);
    memcpy(p + 8, id, 12);
}

static void in_check(const struct sockaddr_storage *from, int use_candidate, int bad)
{
    uint8_t p[512], id[12], tb[8] = {1, 2, 3, 4, 5, 6, 7, 8}, prio[4] = {0x6E, 0, 1, 0xFF};
    char user[300];
    for (int i = 0; i < 12; i++) id[i] = (uint8_t)rnd(256);
    stun_header(p, 1, id);
    snprintf(user, sizeof(user), "%s:%s", g->local_ufrag, g->offer.remote_ufrag);
    if (bad == 1) user[0] ^= 1;
    size_t off = put_attr(p, 20, 0x0006, user, strlen(user));
    off = put_attr(p, off, 0x0024, prio, 4);
    off = put_attr(p, off, 0x802A, tb, 8);
    if (use_candidate) off = put_attr(p, off, 0x0025, "", 0);
    off = seal(p, off, bad == 2 ? "wrongwrongwrongwrong" : g->local_pwd);
    if (bad == 3) p[off - 1] ^= 1;
    if (bad == 4) off -= 4;
    deliver(from, p, off);
}

/* `back` counts from the newest check. */
static void in_answer(unsigned back, const struct sockaddr_storage *other, int code)
{
    if (check_count == 0) return;
    if (back >= check_count) back = check_count - 1;
    check_t *c = &checks[(check_count - 1 - back) % 4096];
    const struct sockaddr_storage *from = other ? other : &c->dest;
    uint8_t p[512];
    size_t off = 20;
    if (code == 0) {
        int n = tailrtc_stun_build_binding_response(c->id, (const struct sockaddr *)from,
                                                    g->offer.remote_pwd, (int)rnd(2), p, sizeof(p));
        deliver(from, p, (size_t)n);
        return;
    }
    uint8_t err[4] = {0, 0, (uint8_t)(code / 100), (uint8_t)(code % 100)};
    stun_header(p, 0x0111, c->id);
    off = put_attr(p, off, 0x0009, err, 4);
    deliver(from, p, seal(p, off, g->offer.remote_pwd));
}

static void in_dtls(const struct sockaddr_storage *from, int code, int answers, int messages)
{
    uint8_t p[24] = {22, 254, 253};
    /* Without a data channel the original has no use for flushing DTLS once connected. The port
     * flushes anyway, because its DTLS may finish while the last flight still waits. */
    if (!g->sctp && (code == 1 || atomic_load(&g->connected))) answers = 0;
    p[13] = (uint8_t)code; p[14] = (uint8_t)answers; p[15] = (uint8_t)messages;
    deliver(from, p, sizeof(p));
}

static void in_rtcp(const uint8_t *plain, size_t len)
{
    uint8_t p[2000];
    int n = (int)len;
    memcpy(p, plain, len);
    if (tailrtc_srtp_protect_rtcp(peer_srtp, p, &n, sizeof(p)) != 0) abort();
    if (chance(2)) p[rnd((uint32_t)n)] ^= 0x10;
    deliver(&addrs[rnd((uint32_t)addr_count)], p, (size_t)n);
}

static size_t rtcp_header(uint8_t *p, unsigned count, unsigned type, size_t len)
{
    p[0] = (uint8_t)(0x80 | count);
    p[1] = (uint8_t)type;
    tailrtc_wr_be16(p + 2, (uint16_t)(len / 4 - 1));
    tailrtc_wr_be32(p + 4, 0x99999999u);
    return len;
}

static size_t make_rr(uint8_t *p, uint32_t rtt_us)
{
    memset(p, 0, 32);
    tailrtc_wr_be32(p + 8, g->video_ssrc);
    uint64_t us = 1700000000123456ULL + vt;
    uint64_t dlsr_us = rnd(500000);
    uint64_t t = us - rtt_us - dlsr_us;
    uint64_t ntp = ((t / 1000000 + 2208988800ULL) << 32) + (((t % 1000000) << 32) / 1000000);
    tailrtc_wr_be32(p + 24, (uint32_t)(ntp >> 16));
    tailrtc_wr_be32(p + 28, (uint32_t)(dlsr_us * 65536 / 1000000));
    return rtcp_header(p, 1, 201, 32);
}

static size_t make_nack(uint8_t *p, uint16_t first, unsigned pairs)
{
    tailrtc_wr_be32(p + 8, g->video_ssrc);
    size_t off = 12;
    for (unsigned i = 0; i < pairs; i++) {
        tailrtc_wr_be16(p + off, first);
        tailrtc_wr_be16(p + off + 2, chance(50) ? 0 : (uint16_t)rnd(65536));
        first = (uint16_t)(first + 17 + rnd(5));
        off += 4;
    }
    return rtcp_header(p, 1, 205, off);
}

static size_t make_pli(uint8_t *p)
{
    tailrtc_wr_be32(p + 8, g->video_ssrc);
    return rtcp_header(p, 1, 206, 12);
}

static size_t make_fir(uint8_t *p, uint8_t seq)
{
    memset(p, 0, 20);
    tailrtc_wr_be32(p + 12, g->video_ssrc);
    p[16] = seq;
    return rtcp_header(p, 4, 206, 20);
}

static int fb_count;
static uint64_t link_free_us;

static size_t make_twcc(uint8_t *p, uint32_t delay_us, uint32_t bps, unsigned loss)
{
    uint16_t count = (uint16_t)(last_twcc - next_fb + 1);
    if (!has_twcc || count == 0 || count > 400) { next_fb = (uint16_t)(last_twcc + 1); return 0; }
    uint64_t recv[400];
    uint64_t first = 0;
    for (unsigned i = 0; i < count; i++) {
        uint64_t s = twcc_sent_us[(uint16_t)(next_fb + i)] + 1000000;
        if (link_free_us < s) link_free_us = s;
        link_free_us += 1200ULL * 8000000ULL / bps;
        recv[i] = (loss && rnd(100) < loss) ? 0 : link_free_us + delay_us + rnd(300);
        if (recv[i] && !first) first = recv[i];
    }
    if (!first) { next_fb = (uint16_t)(last_twcc + 1); return 0; }
    tailrtc_wr_be32(p + 8, g->video_ssrc);
    tailrtc_wr_be16(p + 12, next_fb);
    tailrtc_wr_be16(p + 14, count);
    uint32_t ref = (uint32_t)(first / 64000) & 0xFFFFFF;
    p[16] = (uint8_t)(ref >> 16); p[17] = (uint8_t)(ref >> 8); p[18] = (uint8_t)ref;
    p[19] = (uint8_t)fb_count++;
    uint64_t prev = first / 64000 * 64000;
    size_t off = 20;
    uint8_t deltas[1000];
    size_t dl = 0;
    for (unsigned i = 0; i < count; i += 7) {
        uint16_t chunk = 0xC000;
        for (unsigned j = 0; j < 7 && i + j < count; j++) {
            uint64_t r = recv[i + j];
            if (!r) continue;
            int64_t d = ((int64_t)r - (int64_t)prev) / 250;
            if (d >= 0 && d < 256) {
                chunk |= (uint16_t)(1u << (12 - 2 * j));
                deltas[dl++] = (uint8_t)d;
            } else {
                if (d > 32767) d = 32767;
                chunk |= (uint16_t)(2u << (12 - 2 * j));
                tailrtc_wr_be16(deltas + dl, (uint16_t)(int16_t)d);
                dl += 2;
            }
            prev = (uint64_t)((int64_t)prev + d * 250);
        }
        tailrtc_wr_be16(p + off, chunk);
        off += 2;
    }
    memcpy(p + off, deltas, dl);
    off += dl;
    while (off % 4) p[off++] = 0;
    next_fb = (uint16_t)(last_twcc + 1);
    return rtcp_header(p, 15, 205, off);
}

/* ---- Calls from the application ---- */
static uint8_t *frame_buf;
static void fill(uint8_t *p, size_t n, uint32_t seed)
{
    for (size_t i = 0; i < n; i++) p[i] = (uint8_t)(1 + (seed + i * 31) % 250);
}

static void do_video(int h265, int avcc, int key, uint32_t ts, const uint32_t *nals, int count, uint32_t seed, int sets)
{
    size_t off = 0;
    out("> video %d %d %d %u %u %d ", h265, avcc, key, ts, seed, sets);
    for (int i = 0; i < count; i++) {
        uint32_t n = nals[i];
        uint8_t *p = frame_buf + off;
        if (avcc) tailrtc_wr_be32(p, n);
        else { p[0] = p[1] = p[2] = 0; p[3] = 1; }
        fill(p + 4, n, seed + (uint32_t)i);
        if (n > 0) p[4] = h265 ? (key ? 0x26 : 0x02) : (key ? 0x65 : 0x41);
        if (n > 1 && h265) p[5] = 1;
        off += 4 + n;
        out("%s%u", i ? "," : "", n);
    }
    if (count == 0) out("-");
    out("\n");
    uint8_t set[3][40];
    for (uint32_t i = 0; i < 3; i++) fill(set[i], 40, seed + i);
    tailrtc_video_frame_t f = {0};
    f.codec = h265 ? TAILRTC_CODEC_H265 : TAILRTC_CODEC_H264;
    f.data = frame_buf; f.len = off; f.is_avcc = avcc; f.rtp_timestamp_90khz = ts; f.is_keyframe = key;
    if (sets) {
        if (h265) { f.vps = set[0]; f.vps_len = 24; }
        f.sps = set[1]; f.sps_len = 20;
        f.pps = set[2]; f.pps_len = 6;
    }
    out("rc %d\n", tailrtc_send_video_frame_ex(g, &f));
}

static void do_audio(size_t len, uint32_t ts, uint32_t seed)
{
    uint8_t d[1300];
    fill(d, len, seed);
    out("> audio %zu %u %u\n", len, ts, seed);
    out("rc %d\n", tailrtc_send_audio_packet(g, d, len, ts));
}

static char sdp[4096];
static void make_sdp(const char *setup, int rtx, int exts, int audio, const char *vdir, int app, int h265, int cands)
{
    size_t n = 0;
#define L(...) n += (size_t)snprintf(sdp + n, sizeof(sdp) - n, __VA_ARGS__)
    L("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0%s%s\r\n", audio ? " 1" : "", app ? " 2" : "");
    L("m=video 9 UDP/TLS/RTP/SAVPF 96 97 98\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=%s\r\na=rtcp-mux\r\n", vdir);
    L("a=ice-ufrag:peer\r\na=ice-pwd:peerpasswordpeerpassword\r\na=setup:%s\r\na=fingerprint:sha-256 ", setup);
    for (int i = 0; i < 32; i++) L("%s%02X", i ? ":" : "", i);
    L("\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;profile-level-id=42e01f\r\n");
    L("a=rtcp-fb:96 nack\r\na=rtcp-fb:96 nack pli\r\na=rtcp-fb:96 ccm fir\r\na=rtcp-fb:96 transport-cc\r\n");
    if (rtx) L("a=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=96\r\n");
    if (h265) L("a=rtpmap:98 H265/90000\r\n");
    if (exts & 1) L("a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay\r\n");
    if (exts & 2) L("a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n");
    for (int i = 0; i < cands; i++) {
        char *t = strdup(addr_text((const struct sockaddr *)&addrs[i]));
        char *colon = strrchr(t, ':');
        *colon = 0;
        char *ip = t[0] == '[' ? t + 1 : t;
        if (t[0] == '[') ip[strlen(ip) - 1] = 0;
        L("a=candidate:%d 1 udp 2130706431 %s %s typ host\r\n", i, ip, colon + 1);
        free(t);
    }
    if (audio) L("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\na=%s\r\na=rtpmap:111 opus/48000/2\r\n%s", audio == 1 ? "recvonly" : "inactive", rnd(2) ? "a=fmtp:111 stereo=1\r\n" : "");
    if (app) L("m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:2\r\na=sctp-port:5000\r\na=max-message-size:%d\r\n", app);
#undef L
}

static void print_sdp(const char *command)
{
    out("> %s ", command);
    for (const char *p = sdp; *p; p++) if (*p != '\r') putchar(*p == '\n' ? '|' : *p);
    out("\n");
}

static void print_answer(int rc, char *answer)
{
    if (rc != 0) { out("answer rc=%d\n", rc); return; }
    /* The only differences the rename makes. */
    char *t = answer;
    size_t n = 0;
    static char renamed[20000];
    while (*t) {
        if (strncmp(t, "tailrtc", 7) == 0) { memcpy(renamed + n, "remota", 6); n += 6; t += 7; }
        else renamed[n++] = *t++;
    }
    renamed[n] = 0;
    out("answer %016llx\n", (unsigned long long)fnv((uint8_t *)renamed, n));
}

static const char *host_ips[] = {"100.64.0.1", "192.168.1.2"};

/* ---- Scenario ---- */
static const char *profile;
static int iterations, iteration, is_h265;
static uint32_t frame_ts = 1000, audio_ts = 5;
static uint32_t link_bps = 20000000, link_delay = 2000, link_loss, link_rtt = 4000;
static uint8_t fir_seq;
static int all_codes;

static int is(const char *name) { return strcmp(profile, name) == 0; }

static const struct sockaddr_storage *any_addr(void)
{
    return &addrs[rnd((uint32_t)addr_count)];
}

static void media_feedback(void)
{
    uint8_t p[2000];
    size_t n = 0;
    if (chance(30)) n += make_rr(p + n, link_rtt + rnd(1000));
    if (chance(link_loss ? 40 : 5)) {
        uint16_t seq = (uint16_t)(g->rtp_sender.seq - 1 - rnd(chance(10) ? 3000 : 60));
        n += make_nack(p + n, seq, 1 + rnd(chance(10) ? 30 : 3));
    }
    if (chance(3)) n += make_pli(p + n);
    if (chance(3)) { if (chance(60)) fir_seq++; n += make_fir(p + n, fir_seq); }
    if (n) in_rtcp(p, n);
    n = make_twcc(p, link_delay + rnd(500), link_bps, link_loss);
    if (n) in_rtcp(p, n);
}

static void send_frame(void)
{
    uint32_t nals[8];
    int key = chance(5), count = 1;
    uint32_t target = g->bwe.target_bps ? g->bwe.target_bps : 4000000;
    uint32_t size = target / 8 / 60;
    if (key) size *= 4;
    if (chance(5)) size *= 10;
    size = size / 2 + rnd(size + 1);
    if (chance(20)) { count = 2 + (int)rnd(5); size /= (uint32_t)count; }
    for (int i = 0; i < count; i++) nals[i] = 1 + size / 2 + rnd(size + 1);
    if (chance(1)) { count = 1; nals[0] = 2600000; }
    if (chance(1)) { count = 0; }
    do_video(is_h265, 1, key, frame_ts, nals, count, rnd(100000), key && chance(90));
    frame_ts += 1500;
}

static void change_link(void)
{
    static const uint32_t rates[] = {1000000, 3000000, 8000000, 20000000, 100000000};
    static const uint32_t rtts[] = {500, 4000, 16000, 25000, 80000, 200000};
    link_bps = rates[rnd(5)];
    link_delay = rnd(30000);
    link_loss = chance(50) ? 0 : rnd(20);
    link_rtt = rtts[rnd(6)];
}

/* An SCTP handshake packet that finds DTLS blocked is dropped by the original, and sent a moment
 * later by the port. So a client's session with a data channel gets no socket errors. */
static int is_calm;

static void sock_fail(int err, int count)
{
    if (is_calm || (!g->sctp && !atomic_load(&g->connected))) return;
    static const struct { int e; const char *n; } names[] = {{EAGAIN, "again"}, {ENOBUFS, "nobufs"}, {EINTR, "intr"}, {EHOSTUNREACH, "unreach"}};
    for (int i = 0; i < 4; i++) if (names[i].e == err) out("> sock %s %d\n", names[i].n, count);
    sock_err = err;
    sock_err_count = count;
}

static void go(uint64_t us)
{
    out("> go %llu\n", (unsigned long long)us);
    vt += us;
}

static uint32_t some_error(void)
{
    static const int errs[] = {EAGAIN, ENOBUFS, EINTR, EHOSTUNREACH};
    return (uint32_t)errs[rnd(4)];
}

static void random_stun(void)
{
    if (chance(50)) in_check(any_addr(), chance(50), chance(8) ? 1 + (int)rnd(4) : 0);
    else in_answer(rnd(chance(80) ? 6 : 200), chance(85) ? NULL : any_addr(),
                   chance(all_codes ? 12 : 1) ? (chance(50) ? 403 : 401) : 0);
}

static void random_misc(void)
{
    uint8_t junk[64];
    for (int i = 0; i < 64; i++) junk[i] = (uint8_t)rnd(256);
    switch (rnd(9)) {
    case 0: if (!g->sctp) junk[14] = 0; deliver(any_addr(), junk, rnd(64)); break;
    case 1: junk[0] = 0x80; junk[1] = 200; deliver(any_addr(), junk, 30); break;
    case 2: { uint32_t a = chance(30) ? 0 : rnd(3000000), b = chance(30) ? 0 : rnd(40000000);
              out("> limits %u %u\n", a, b); tailrtc_set_bitrate_limits(g, a, b); break; }
    case 3: { int v = (int)rnd(2); if (is("lan") || is("congested")) v = 0;
              out("> tailscale %d\n", v); tailrtc_set_tailscale_only(g, v); break; }
    case 4: {
        char answer[20000];
        if (chance(30)) do_audio(40, audio_ts, 3);
        make_sdp("actpass", 1, 3, (int)rnd(3), chance(70) ? "recvonly" : "inactive", chance(50) ? 1024 + (int)rnd(400000) : 0, 1, 2);
        if (chance(10)) { char *m = strstr(sdp, "a=mid:0"); m[6] = '7'; }
        if (chance(5)) sdp[60] = 0;
        print_sdp("reoffer");
        int rc = tailrtc_renegotiate_offer(g, sdp, host_ips, 2, answer, sizeof(answer));
        print_answer(rc, answer);
        break; }
    case 5: random_mode = 1 + (int)rnd(2); out("> random %d\n", random_mode); break;
    case 6: { size_t n = chance(50) ? rnd(3000) : 200000; static uint8_t big[200000];
              out("> message %zu\n", n);
              out("rc %d\n", tailrtc_send_datachannel_binary(g, big, n)); break; }
    case 7: sock_fail((int)some_error(), 1 + (int)rnd(chance(20) ? 60 : 4)); break;
    case 8: deliver(any_addr(), junk, 0); break;
    }
}

static void u64s(char *o, size_t cap, size_t *n, double d)
{
    uint64_t b;
    memcpy(&b, &d, 8);
    *n += (size_t)snprintf(o + *n, cap - *n, " %016llx", (unsigned long long)b);
}

static void print_state(uint64_t timeout_us, int writing)
{
    char s[4096];
    size_t n = 0;
    tailrtc_stats_t st;
    tailrtc_get_stats(g, &st);
#define S(...) n += (size_t)snprintf(s + n, sizeof(s) - n, __VA_ARGS__)
    S("at=%llu", (unsigned long long)vt);
    u64s(s, sizeof(s), &n, st.rtt_ms);
    u64s(s, sizeof(s), &n, g->bwe.qdelay_ms);
    S(" bwe=%u,%u,%u,%u,%u", g->bwe.target_bps, g->bwe.min_bps, g->bwe.max_bps, st.available_outgoing_bitrate_bps, st.target_bitrate_bps);
    S(" video=%u media=", g->rtp_sender.seq);
    u64s(s, sizeof(s), &n, g->pacer_tokens_bytes);
    if (g->tx_mid_frame) S(" %u", g->tx_mid_frame_ts); else S(" -");
    S(" %u,%u,%u", g->audio_rtp_sender.seq, g->twcc_seq, g->rtx_seq);
    S(" ice=%s", g->has_remote_addr ? addr_text((const struct sockaddr *)&g->remote_addr) : "-");
    S(" %d,%d,%llu", g->remote_nominated, g->dtls_rx_seen, (unsigned long long)g->last_consent_ms);
    for (size_t i = 0; i < g->pending_peer_count; i++) S(" %s/%d", addr_text((const struct sockaddr *)&g->pending_peers[i].addr), g->pending_peers[i].verified);
    S(" up=%d,%d,%d", st.connected, st.ice_connected, st.dtls_connected);
    S(" kf=%d,%d", atomic_load(&g->slab_kf_pending), atomic_load(&g->slab_oversized_stepdown));
    S(" slab=%u,%llu", tailrtc_slab_used(&g->tx_slab), (unsigned long long)st.slab_drops);
    S(" sent=%llu,%llu,%llu,%llu", (unsigned long long)st.packets_sent, (unsigned long long)st.bytes_sent, (unsigned long long)st.frames_sent, (unsigned long long)st.keyframes_sent);
    S(" fb=%llu,%llu,%llu,%llu", (unsigned long long)st.pli_count, (unsigned long long)st.fir_count, (unsigned long long)st.nack_count, (unsigned long long)st.rtcp_rr_received);
    S(" rtx=%llu,%llu sr=%llu", (unsigned long long)st.retransmitted_packets_sent, (unsigned long long)st.retransmitted_bytes_sent, (unsigned long long)st.rtcp_sr_sent);
    S(" audio=%llu,%llu,%d,%d,%d", (unsigned long long)st.audio_packets_sent, (unsigned long long)st.audio_bytes_sent, st.negotiated_audio_pt, st.audio_enabled, st.audio_stereo);
#undef S
    if (verbose) out("wait %llu %d %s\n", (unsigned long long)timeout_us, writing, s);
    else out("wait %llu %d %016llx\n", (unsigned long long)timeout_us, writing, (unsigned long long)fnv((uint8_t *)s, n));
}

static void connect_step(void)
{
    /* Agrees on an address, then on keys. */
    if (!g->has_remote_addr) in_check(&addrs[ts_heavy ? 2 : 0], 1, 0);
    else if (!atomic_load(&g->connected)) in_dtls(&g->remote_addr, 1, 1, 0);
}

static void act(uint64_t timeout_us)
{
    if (is("ice")) {
        for (uint32_t i = rnd(4); i > 0; i--) random_stun();
        for (size_t i = 0; i < g->pending_peer_count; i++)
            if (g->pending_peers[i].verified && chance(8)) in_dtls(&g->pending_peers[i].addr, 0, (int)rnd(3), 0);
        if (chance(6)) in_dtls(chance(70) && g->has_remote_addr ? &g->remote_addr : any_addr(), chance(12) ? 1 : (chance(1) ? 3 : 0), (int)rnd(3), (int)rnd(2));
        if (chance(2) && !atomic_load(&g->connected)) { next_tick = chance(90) ? 1 : -1; out("> tick %d\n", next_tick); }
        if (chance(10)) random_misc();
        if (chance(20)) send_frame();
        go(chance(2) ? rnd(8000000) : chance(50) ? timeout_us : rnd(60000));
        return;
    }
    if (iteration < 6) { connect_step(); go(timeout_us); return; }
    if (is("edge")) {
        if (chance(25)) random_stun();
        if (chance(3)) in_dtls(&g->remote_addr, chance(4) ? 3 : 0, (int)rnd(3), (int)rnd(3));
        if (chance(30)) random_misc();
        if (chance(3)) change_link();
    }
    if (is("congested") && chance(2)) change_link();
    if (is("lan") && iteration % 40 == 0) in_answer(0, NULL, 0);
    if (chance(is("lan") ? 25 : 20)) send_frame();
    if (chance(15)) { do_audio(chance(2) ? 1201 : chance(2) ? 0 : 20 + rnd(300), audio_ts, rnd(1000)); audio_ts += 960; }
    if (chance(1)) for (int i = 0; i < 70; i++) { do_audio(10, audio_ts, 1); audio_ts += 960; }
    if (chance(20)) media_feedback();
    if (chance(2)) sock_fail((int)some_error(), 1 + (int)rnd(20));
    if (chance(1)) { static const char *names[] = {"again", "nobufs"}; int k = (int)rnd(2); (void)names; sock_fail(k ? ENOBUFS : EAGAIN, 1000); }
    if (sock_err_count > 100 && chance(3)) sock_fail(EINTR, 0);
    if (chance(20)) in_answer(rnd(2), NULL, 0);
    if (chance(1) && is("edge")) { go(chance(80) ? 400000 : 31000000); return; }
    go(chance(60) ? timeout_us : rnd(5000));
}

static int v_wait(uint64_t timeout_us, int writing)
{
    print_state(timeout_us, writing);
    if (iteration++ >= iterations) {
        out("> stop\n");
        atomic_store(&g->stop_flag, 1);
        return 0;
    }
    act(timeout_us);
    return rx_head != rx_tail;
}

static int v_poll(struct pollfd *fds, int timeout_ms)
{
    fds[0].revents = v_wait((uint64_t)timeout_ms * 1000, (fds[0].events & POLLOUT) != 0) ? POLLIN : 0;
    fds[1].revents = 0;
    return 1;
}

static int v_select(fd_set *r, struct timeval *tv)
{
    int readable = v_wait((uint64_t)tv->tv_usec, 0);
    FD_ZERO(r);
    if (readable) FD_SET(50, r);
    return readable;
}

int main(int argc, char **argv)
{
    if (argc < 4) return 2;
    profile = argv[1];
    gen = strtoull(argv[2], NULL, 10) * 0x9E3779B97F4A7C15ULL + 1;
    iterations = atoi(argv[3]);
    verbose = argc > 4;
    setvbuf(stdout, NULL, _IOFBF, 1 << 20);
    frame_buf = malloc(8u << 20);
    rnd(2);

    add_addr("192.168.1.10", 5000);
    add_addr("192.168.1.10", 5001);
    add_addr("100.64.0.5", 41641);
    add_addr("fd7a:115c:a1e0::5", 5000);
    add_addr("fd7a:115c:a1e1::5", 5000);
    add_addr("100.127.255.254", 9);
    add_addr("100.63.0.1", 9);
    add_addr("100.128.0.1", 9);
    add_addr("2001:db8::1", 7000);
    for (int i = 0; i < 10; i++) {
        char ip[40];
        snprintf(ip, sizeof(ip), "100.64.1.%d", i + 1);
        add_addr(ip, (uint16_t)(1000 + i));
    }

    tailrtc_config_t c = {0};
    c.on_connected = on_connected; c.on_disconnected = on_disconnected;
    c.on_request_keyframe = on_keyframe; c.on_target_bitrate = on_bitrate;
    c.on_datachannel_open = on_open; c.on_datachannel_message = on_message;
    c.max_bitrate_bps = chance(30) ? 0 : chance(50) ? 40000000 : 1000000 + rnd(30000000);
    c.min_bitrate_bps = chance(50) ? 0 : 100000 + rnd(1000000);
    c.mtu = (uint16_t)(chance(60) ? 1200 : chance(20) ? 0 : 30 + rnd(1400));
    ts_heavy = is("ice") ? chance(40) : chance(10);
    c.tailscale_only = ts_heavy;
    dual = !chance(is("ice") ? 25 : 10);
    all_codes = is("ice") && chance(30);
    if (chance(12)) { static const char *names[] = {"connected", "disconnected", "keyframe", "bitrate"}; stop_on = names[rnd(4)]; }
    out("> open %u %u %u %d %d %s\n", c.max_bitrate_bps, c.min_bitrate_bps, c.mtu, c.tailscale_only, dual, *stop_on ? stop_on : "-");
    g = tailrtc_create(&c);
    if (!g) return 3;
    out("> id %s %s %llu %u %u %u\n", g->local_ufrag, g->local_pwd, (unsigned long long)g->ice_tie_breaker, g->video_ssrc, g->rtx_ssrc, g->audio_ssrc);
    rnd_state = 42;

    is_h265 = chance(25);
    if (is_h265) { tailrtc_set_preferred_codec(g, "hevc"); out("> codec hevc\n"); }
    make_sdp(chance(is("ice") ? 50 : 20) ? "passive" : "actpass", chance(85), chance(80) ? 3 : (int)rnd(4), (int)rnd(3),
             chance(95) ? "recvonly" : "sendonly", chance(40) ? 1 + (int)rnd(100000) : 0, is_h265, (int)rnd(12));
    is_calm = strstr(sdp, "a=setup:passive") && strstr(sdp, "webrtc-datachannel");
    print_sdp("offer");
    char answer[20000];
    int rc = tailrtc_handle_offer(g, sdp, host_ips, 2, answer, sizeof(answer));
    print_answer(rc, answer);
    if (rc != 0) return 4;

    tailrtc_srtp_keys_t keys;
    d_keys(&keys, 1);
    peer_srtp = tailrtc_srtp_create(&keys);
    io_thread_main(g);
    print_state(0, 0);
    tailrtc_srtp_destroy(peer_srtp);
    tailrtc_destroy(g);
    free(frame_buf);
    return 0;
}
