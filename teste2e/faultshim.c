/*
 * LD_PRELOAD library used by the e2e tests to inject I/O errors.
 *
 * FAULT_OPEN_MATCH=s   open() of a path containing s fails once
 * FAULT_OPEN_ERRNO=n   errno for the failed open (default EMFILE)
 * FAULT_FSYNC_MATCH=s  fsync() of a file whose path ends with s fails
 *                      once with EIO
 * FAULT_MARKER=path    created when a fault is injected
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int open_fired = 0;
static int fsync_fired = 0;

static void mark(void) {
    const char *marker = getenv("FAULT_MARKER");
    if (marker) {
        FILE *f = fopen(marker, "w");
        if (f) {
            fclose(f);
        }
    }
}

static int open_fails(const char *path) {
    const char *match = getenv("FAULT_OPEN_MATCH");
    if (open_fired || !match || !strstr(path, match)) {
        return 0;
    }
    open_fired = 1;
    mark();
    const char *err = getenv("FAULT_OPEN_ERRNO");
    errno = err ? atoi(err) : EMFILE;
    return 1;
}

#define WRAP_OPEN(name)                                              \
    int name(const char *path, int flags, ...) {                     \
        static int (*real)(const char *, int, ...) = 0;              \
        if (!real) real = dlsym(RTLD_NEXT, #name);                   \
        va_list args;                                                \
        va_start(args, flags);                                       \
        int mode = va_arg(args, int);                                \
        va_end(args);                                                \
        if (open_fails(path)) return -1;                             \
        return real(path, flags, mode);                              \
    }

WRAP_OPEN(open)
WRAP_OPEN(open64)

int fsync(int fd) {
    static int (*real)(int) = 0;
    if (!real) real = dlsym(RTLD_NEXT, "fsync");
    const char *match = getenv("FAULT_FSYNC_MATCH");
    if (!fsync_fired && match) {
        char link[64];
        char path[4096];
        snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
        ssize_t len = readlink(link, path, sizeof(path) - 1);
        size_t match_len = strlen(match);
        if (len >= (ssize_t)match_len) {
            path[len] = 0;
            if (strcmp(path + len - match_len, match) == 0) {
                fsync_fired = 1;
                mark();
                errno = EIO;
                return -1;
            }
        }
    }
    return real(fd);
}
