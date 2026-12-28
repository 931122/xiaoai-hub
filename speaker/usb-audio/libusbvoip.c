#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <unistd.h>
#include <string.h>
#include <signal.h>
#include <stdarg.h>
#include <sys/stat.h>

#define VOIP_FIFO "/tmp/mico-voip-audio.fifo"
#define USB_FIFO  "/tmp/dsp_to_usb.fifo"

static int (*real_open)(const char *, int, ...);
static int (*real_open64)(const char *, int, ...);
static int (*real_openat)(int, const char *, int, ...);

__attribute__((constructor))
static void init_usbvoip(void)
{
    signal(SIGPIPE, SIG_IGN);
    real_open = dlsym(RTLD_NEXT, "open");
    real_open64 = dlsym(RTLD_NEXT, "open64");
    real_openat = dlsym(RTLD_NEXT, "openat");
}

static const char *map_path(const char *path)
{
    if (path && strcmp(path, VOIP_FIFO) == 0 &&
        access(USB_FIFO, F_OK) == 0) {
        return USB_FIFO;
    }
    return path;
}

int open(const char *path, int flags, ...)
{
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = va_arg(ap, mode_t);
        va_end(ap);
    }
    if (!real_open) real_open = dlsym(RTLD_NEXT, "open");
    return real_open(map_path(path), flags, mode);
}

int open64(const char *path, int flags, ...)
{
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = va_arg(ap, mode_t);
        va_end(ap);
    }
    if (!real_open64) real_open64 = dlsym(RTLD_NEXT, "open64");
    return real_open64(map_path(path), flags, mode);
}

int openat(int dirfd, const char *path, int flags, ...)
{
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = va_arg(ap, mode_t);
        va_end(ap);
    }
    if (!real_openat) real_openat = dlsym(RTLD_NEXT, "openat");
    return real_openat(dirfd, map_path(path), flags, mode);
}
