#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>

typedef int (*ir_decode_fn)(char **, int *, const char *, int);
static ir_decode_fn real_ir_decode_fn = NULL;

/*
 * Minimal hotfix for Xiaomi's libir-agent-codec.so ir_code_decode bug:
 * The stock implementation allocates *out_buf without NUL-termination, causing
 * callers (miio_helper, mico_ir_agent, mico_aivs_lab) to pass trailing heap
 * garbage into gpio-ir-tx.ko and trigger a ~20-minute spin_lock_irqsave hang
 * followed by a hardware watchdog reboot.
 */
int ir_code_decode(char **out_buf, int *out_len, const char *b64_code, int hint_len) {
    if (!real_ir_decode_fn) {
        real_ir_decode_fn = (ir_decode_fn)dlsym(RTLD_NEXT, "ir_code_decode");
    }
    if (!real_ir_decode_fn) return -1;

    int ret = real_ir_decode_fn(out_buf, out_len, b64_code, hint_len);
    if (ret >= 0 && out_buf && *out_buf && out_len && *out_len > 0) {
        char *grown = (char *)realloc(*out_buf, (size_t)(*out_len) + 1);
        if (grown) {
            *out_buf = grown;
            int valid = 0;
            while (valid < *out_len) {
                char c = grown[valid];
                if ((c >= '0' && c <= '9') || c == ',') {
                    valid++;
                } else {
                    break;
                }
            }
            grown[valid] = '\0';
        }
    }
    return ret;
}
