/* tunem: user-space netem between two network namespaces over TUN.
   Real kernel TCP on both ends; this process is the "air" in between.
   Per direction: serialisation at --rate, one-way --delay plus uniform
   non-reordering --jitter, random --loss, tail drop when the link backlog
   exceeds --queue bytes. SIGUSR1 = blackhole on (outage), SIGUSR2 = off. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/if.h>
#include <linux/if_tun.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#define SLOTS 32768
#define MTU 2048
typedef struct { int64_t due; int len; unsigned char b[MTU]; } pkt;
typedef struct { pkt *q; int head, n; int64_t link_free, last_due; uint64_t in, drop_loss, drop_q, drop_bh, out; } dir_t;

static volatile sig_atomic_t blackhole = 0, stop = 0;
static void on_sig(int s) { if (s == SIGUSR1) blackhole = 1; else if (s == SIGUSR2) blackhole = 0; else stop = 1; }
static int64_t now_ns(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return (int64_t)t.tv_sec * 1000000000 + t.tv_nsec; }
static uint64_t rng = 88172645463325252ull;
static double urand(void) { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; return (rng >> 11) * (1.0 / 9007199254740992.0); }

static int open_tun(const char *ns, const char *name) {
    int self = open("/proc/self/ns/net", O_RDONLY), target;
    char path[256]; snprintf(path, sizeof path, "/var/run/netns/%s", ns);
    if ((target = open(path, O_RDONLY)) < 0 || setns(target, CLONE_NEWNET)) { perror(path); exit(1); }
    int fd = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
    struct ifreq ifr; memset(&ifr, 0, sizeof ifr);
    ifr.ifr_flags = IFF_TUN | IFF_NO_PI; strncpy(ifr.ifr_name, name, IFNAMSIZ - 1);
    if (fd < 0 || ioctl(fd, TUNSETIFF, &ifr)) { perror("tun"); exit(1); }
    if (setns(self, CLONE_NEWNET)) { perror("setns back"); exit(1); }
    close(self); close(target); return fd;
}

int main(int argc, char **argv) {
    double rate_mbps = 1000, delay_ms = 0, jitter_ms = 0, loss = 0; long queue = 4 << 20;
    const char *nsa = "f4a", *nsb = "f4b";
    for (int i = 1; i + 1 < argc; i += 2) {
        if (!strcmp(argv[i], "--rate")) rate_mbps = atof(argv[i + 1]);
        else if (!strcmp(argv[i], "--delay")) delay_ms = atof(argv[i + 1]);
        else if (!strcmp(argv[i], "--jitter")) jitter_ms = atof(argv[i + 1]);
        else if (!strcmp(argv[i], "--loss")) loss = atof(argv[i + 1]) / 100;
        else if (!strcmp(argv[i], "--queue")) queue = atol(argv[i + 1]);
        else if (!strcmp(argv[i], "--ns-a")) nsa = argv[i + 1];
        else if (!strcmp(argv[i], "--ns-b")) nsb = argv[i + 1];
        else { fprintf(stderr, "unknown %s\n", argv[i]); return 2; }
    }
    int fd[2] = { open_tun(nsa, "ta"), open_tun(nsb, "tb") };
    signal(SIGUSR1, on_sig); signal(SIGUSR2, on_sig); signal(SIGTERM, on_sig); signal(SIGINT, on_sig);
    double ns_per_byte = 8000.0 / rate_mbps; /* rate in Mbit/s -> ns per byte */
    int64_t delay = (int64_t)(delay_ms * 1e6), jitter = (int64_t)(jitter_ms * 1e6);
    dir_t d[2]; memset(d, 0, sizeof d);
    for (int k = 0; k < 2; k++) d[k].q = malloc(sizeof(pkt) * SLOTS);
    printf("tunem ready rate=%gMbit delay=%gms jitter=%gms loss=%g%% queue=%ld\n", rate_mbps, delay_ms, jitter_ms, loss * 100, queue);
    fflush(stdout);
    while (!stop) {
        int64_t t = now_ns(), next = INT64_MAX;
        for (int k = 0; k < 2; k++) { /* flush due packets */
            dir_t *x = &d[k];
            while (x->n && x->q[x->head].due <= t) {
                pkt *p = &x->q[x->head];
                if (write(fd[1 - k], p->b, p->len) == p->len) x->out++;
                x->head = (x->head + 1) % SLOTS; x->n--;
            }
            if (x->n && x->q[x->head].due < next) next = x->q[x->head].due;
        }
        struct pollfd pf[2] = { { fd[0], POLLIN, 0 }, { fd[1], POLLIN, 0 } };
        struct timespec ts, *tp = NULL;
        if (next != INT64_MAX) { int64_t w = next - now_ns(); if (w < 0) w = 0; ts.tv_sec = w / 1000000000; ts.tv_nsec = w % 1000000000; tp = &ts; }
        if (ppoll(pf, 2, tp, NULL) < 0 && errno != EINTR) break;
        for (int k = 0; k < 2; k++) {
            if (!(pf[k].revents & POLLIN)) continue;
            dir_t *x = &d[k];
            for (int burst = 0; burst < 256; burst++) {
                unsigned char buf[MTU];
                int n = read(fd[k], buf, sizeof buf);
                if (n <= 0) break;
                x->in++;
                int64_t at = now_ns();
                if (blackhole) { x->drop_bh++; continue; }
                if (loss > 0 && urand() < loss) { x->drop_loss++; continue; }
                int64_t start = x->link_free > at ? x->link_free : at;
                if ((double)(start - at) / ns_per_byte + n > queue || x->n >= SLOTS) { x->drop_q++; continue; }
                x->link_free = start + (int64_t)(n * ns_per_byte);
                int64_t due = x->link_free + delay + (jitter ? (int64_t)(urand() * jitter) : 0);
                if (due < x->last_due) due = x->last_due; /* Wi-Fi style: late, not reordered */
                x->last_due = due;
                pkt *p = &x->q[(x->head + x->n) % SLOTS]; p->due = due; p->len = n; memcpy(p->b, buf, n); x->n++;
            }
        }
    }
    for (int k = 0; k < 2; k++)
        fprintf(stderr, "dir%d in=%lu out=%lu loss=%lu qdrop=%lu blackhole=%lu\n", k, d[k].in, d[k].out, d[k].drop_loss, d[k].drop_q, d[k].drop_bh);
    return 0;
}
