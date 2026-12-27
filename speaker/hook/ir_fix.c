#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>

typedef int (*ir_decode_fn)(char **, int *, const char *, int);
static ir_decode_fn real_ir_decode_fn = NULL;

/*
 * Optional, self-yielding hotfix for legacy Xiaomi libir-agent-codec.so
 * (observed on LX06 1.94.41 / OH2P 1.62.41):
 *   Stock ir_code_decode() allocates *out_buf without NUL-termination, causing
 *   miio_helper / mico_ir_agent to pass trailing heap garbage into gpio-ir-tx.ko
 *   and trigger a hardware watchdog reboot.
 *
 * Forward-compatibility:
 *   - If stock firmware already NUL-terminates *out_buf within *out_len, or
 *     changes the output format away from ASCII pulse CSV, this wrapper does
 *     nothing and avoids touching the buffer.
 *   - Can be cleanly disabled or removed anytime (`/data/init.sh ir-fix disable`
 *     or deleting /data/xiaoai/libir_fix.so) with zero impact on xiaoai-hub.
 */
int ir_code_decode(char **out_buf, int *out_len, const char *b64_code, int hint_len) {
    if (!real_ir_decode_fn) {
        real_ir_decode_fn = (ir_decode_fn)dlsym(RTLD_NEXT, "ir_code_decode");
    }
    if (!real_ir_decode_fn) return -1;

    int ret = real_ir_decode_fn(out_buf, out_len, b64_code, hint_len);
    if (ret < 0 || !out_buf || !*out_buf || !out_len || *out_len <= 0) {
        return ret;
    }

    const char *buf = *out_buf;
    size_t len = (size_t)(*out_len);

    /* Already NUL-terminated by an updated official library: pass through untouched */
    if (memchr(buf, '\0', len) != NULL) {
        return ret;
    }

    /* Only patch buffers that clearly look like ASCII pulse CSV ("9000,4500,...") */
    if (buf[0] < '0' || buf[0] > '9') {
        return ret;
    }
    size_t valid = 0;
    int commas = 0;
    while (valid < len) {
        char c = buf[valid];
        if (c >= '0' && c <= '9') {
            valid++;
        } else if (c == ',') {
            commas++;
            valid++;
        } else {
            break;
        }
    }
    if (commas == 0 || valid < 4) {
        return ret;
    }

    char *grown = (char *)realloc(*out_buf, len + 1);
    if (grown) {
        grown[valid] = '\0';
        *out_buf = grown;
    }
    return ret;
}
