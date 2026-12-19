/*
 * latency_shim.c: charge a fixed delay to every open() under a path prefix.
 *
 * A model of a network filesystem's per-file cost, for measuring whether a reader
 * overlaps opens or pays them one after another. On NFS or Lustre each open is a
 * round trip (LOOKUP plus GETATTR, or a metadata-server request), which is the cost
 * the A2CPS ingest paid at about 55 ms per file. bidslake's `SlowFs` bench cannot
 * reach DuckDB's reads, because DuckDB opens files itself; this shim sits under
 * both bidslake's Rust reads and DuckDB's.
 *
 * Environment:
 *   LATENCY_PREFIX   only paths starting with this are delayed and counted
 *   LATENCY_OPEN_US  microseconds to sleep inside each matching open() (default 0)
 *
 * At exit it prints one line to stderr:
 *   opens          matching opens
 *   peak_in_flight most matching opens sleeping at the same moment: 1 means the
 *                  reader paid them serially, N means it overlapped N at a time
 *   serial_equiv_s opens x delay, what a fully serial reader would wait
 *   maxrss_mb      peak resident set size, because /usr/bin/time is SIP-protected
 *                  on macOS and strips DYLD_* from what it launches
 *
 * Build and use (macOS):
 *   cc -O2 -dynamiclib -o liblatency_shim.dylib latency_shim.c
 *   DYLD_INSERT_LIBRARIES=$PWD/liblatency_shim.dylib LATENCY_PREFIX=/data \
 *     LATENCY_OPEN_US=10000 ./target/release/bidslake index ...
 *
 * Launch the measured binary directly: a SIP-protected launcher (/usr/bin/time,
 * /usr/bin/env, a /bin/sh script) drops DYLD_INSERT_LIBRARIES, and the shim then
 * reports nothing at all, since its destructor never runs. A run that prints no
 * shim line was not measured.
 *
 * Linux: the RTLD_NEXT branch below compiles with
 *   cc -O2 -shared -fPIC -o liblatency_shim.so latency_shim.c -ldl
 * and is used through LD_PRELOAD. It was not exercised in the spike that added it.
 *
 * What it does not model: attribute caching, READ round trips, readahead, or a
 * metadata server that slows down under load. It charges opens only.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <time.h>

static const char *prefix;
static size_t prefix_len;
static long delay_us;
static atomic_long opens;
static atomic_long in_flight;
static atomic_long peak;

__attribute__((constructor)) static void shim_init(void) {
    prefix = getenv("LATENCY_PREFIX");
    prefix_len = prefix ? strlen(prefix) : 0;
    const char *d = getenv("LATENCY_OPEN_US");
    delay_us = d ? atol(d) : 0;
}

__attribute__((destructor)) static void shim_report(void) {
    if (!prefix_len) {
        return;
    }
    struct rusage ru;
    getrusage(RUSAGE_SELF, &ru);
#ifdef __APPLE__
    double rss_mb = (double)ru.ru_maxrss / (1024.0 * 1024.0); /* bytes */
#else
    double rss_mb = (double)ru.ru_maxrss / 1024.0; /* kilobytes */
#endif
    long n = atomic_load(&opens);
    fprintf(stderr,
            "latency-shim: opens=%ld peak_in_flight=%ld serial_equiv_s=%.3f "
            "maxrss_mb=%.1f delay_us=%ld\n",
            n, atomic_load(&peak), (double)n * (double)delay_us / 1e6, rss_mb,
            delay_us);
}

static void maybe_delay(const char *path) {
    if (!prefix_len || !path || strncmp(path, prefix, prefix_len) != 0) {
        return;
    }
    atomic_fetch_add(&opens, 1);
    long now = atomic_fetch_add(&in_flight, 1) + 1;
    long seen = atomic_load(&peak);
    while (now > seen && !atomic_compare_exchange_weak(&peak, &seen, now)) {
    }
    if (delay_us > 0) {
        struct timespec ts = {delay_us / 1000000, (delay_us % 1000000) * 1000};
        while (nanosleep(&ts, &ts) != 0) {
        }
    }
    atomic_fetch_sub(&in_flight, 1);
}

/* open()'s mode argument is only present when the flags ask to create a file. */
static int wants_mode(int flags) {
#ifdef O_TMPFILE
    return (flags & O_CREAT) || ((flags & O_TMPFILE) == O_TMPFILE);
#else
    return flags & O_CREAT;
#endif
}

#ifdef __APPLE__

/* dyld rebinds every image's calls to open() to shim_open(); calls made from this
 * image itself are left alone, so open() below is the real one. */
static int shim_open(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (wants_mode(flags)) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    maybe_delay(path);
    return open(path, flags, mode);
}

static int shim_openat(int dirfd, const char *path, int flags, ...) {
    mode_t mode = 0;
    if (wants_mode(flags)) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    /* Only absolute paths can be matched against the prefix without resolving dirfd. */
    maybe_delay(path);
    return openat(dirfd, path, flags, mode);
}

__attribute__((used)) static struct {
    const void *replacement;
    const void *replacee;
} interposers[] __attribute__((section("__DATA,__interpose"))) = {
    {(const void *)shim_open, (const void *)open},
    {(const void *)shim_openat, (const void *)openat},
};

#else /* Linux, through LD_PRELOAD */

#define SHIM_FORWARD(name, ...)                                                \
    static int (*real)(__VA_ARGS__);                                           \
    if (!real) {                                                               \
        real = dlsym(RTLD_NEXT, name);                                         \
    }

int open(const char *path, int flags, ...) {
    SHIM_FORWARD("open", const char *, int, ...);
    mode_t mode = 0;
    if (wants_mode(flags)) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    maybe_delay(path);
    return real(path, flags, mode);
}

int open64(const char *path, int flags, ...) {
    SHIM_FORWARD("open64", const char *, int, ...);
    mode_t mode = 0;
    if (wants_mode(flags)) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    maybe_delay(path);
    return real(path, flags, mode);
}

int openat(int dirfd, const char *path, int flags, ...) {
    SHIM_FORWARD("openat", int, const char *, int, ...);
    mode_t mode = 0;
    if (wants_mode(flags)) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    maybe_delay(path);
    return real(dirfd, path, flags, mode);
}

int openat64(int dirfd, const char *path, int flags, ...) {
    SHIM_FORWARD("openat64", int, const char *, int, ...);
    mode_t mode = 0;
    if (wants_mode(flags)) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    maybe_delay(path);
    return real(dirfd, path, flags, mode);
}

#endif
