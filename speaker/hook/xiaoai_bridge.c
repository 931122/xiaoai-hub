#define _GNU_SOURCE
#include <arpa/inet.h>
#include <ctype.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <syslog.h>
#include <time.h>
#include <unistd.h>

/* Standard protobuf-c v1.x public reflection types */
#define PROTOBUF_C_MESSAGE_DESCRIPTOR_MAGIC 0x28aaeef9u

typedef struct {
    size_t len;
    uint8_t *data;
} ProtobufCBinaryData;

typedef struct {
    const char *name;
    uint32_t id;
    int label;
    int type;
    unsigned quantifier_offset;
    unsigned offset;
    const void *descriptor;
    const void *default_value;
    uint32_t flags;
    unsigned reserved_flags;
    void *reserved2;
    void *reserved3;
} ProtobufCFieldDescriptor;

typedef struct {
    uint32_t magic;
    const char *name;
    const char *short_name;
    const char *c_name;
    const char *package_name;
    size_t sizeof_message;
    unsigned n_fields;
    const ProtobufCFieldDescriptor *fields;
    const unsigned *fields_sorted_by_name;
    unsigned n_field_ranges;
    const void *field_ranges;
    void *message_init;
    void *reserved1;
    void *reserved2;
    void *reserved3;
} ProtobufCMessageDescriptor;

/* C++11 libstdc++ SSO std::string ABI layout on 32-bit ARM */
typedef struct {
    const char *ptr;
    size_t len;
    union {
        char local_buf[16];
        size_t cap;
    } u;
} Cxx11String;

enum {
    MODE_NATIVE = 0,
    MODE_LLM_TEXT = 1,
    MODE_LLM_AUDIO = 2
};

enum {
    SPEECH_TYPE_UPWARD = 0,
    SPEECH_TYPE_DOWNWARD = 1,

    UP_REGISTER = 0,
    UP_STREAM_PREPARE = 1,
    UP_STREAM_CANCEL = 2,
    UP_STREAM_TRANSMITTING = 3,
    UP_STREAM_END = 4,

    DOWN_STREAM_PREPARE_RESPONSE = 1,
    DOWN_STOP_CAPTURE = 2,
    DOWN_EXPECT_SPEECH = 3,
    DOWN_DIALOG_FINISH = 5,

    STREAM_ASR = 2
};

#define MODE_FILE       "/tmp/xiaoai_bridge_mode"
#define NAS_FILE        "/tmp/xiaoai_bridge_nas"
#define TOKEN_FILE      "/tmp/xiaoai_bridge_token"
#define HIJACK_FILE     "/tmp/xiaoai_bridge_hijack"
#define BYPASS_FILE     "/tmp/xiaoai_bridge_bypass"
#define DUCK_VOL_FILE   "/tmp/xiaoai_bridge_duck_vol"
#define AUDIO_DUMP_FILE "/tmp/xiaoai_last_turn.audio"
#define TEXT_DUMP_FILE  "/tmp/xiaoai_last_asr.txt"
#define AIRPLAY_CONF    "/data/xiaoai/shairport-sync.conf"
#define OTA_HOOK_FILE   "/data/ota-hook.sh"
#define CTRL_UDP_PORT   19527
#define HUB_DEFAULT_PORT 19528
#define MAX_HIJACK_RULES 128
#define MAX_HIJACK_LEN   96

typedef ssize_t (*recvfrom_fn)(int, void *, size_t, int, struct sockaddr *, socklen_t *);
typedef ssize_t (*sendto_fn)(int, const void *, size_t, int, const struct sockaddr *, socklen_t);
typedef int (*bind_fn)(int, const struct sockaddr *, socklen_t);
typedef void *(*unpack_fn)(void *, size_t, const uint8_t *);
typedef void (*free_unpacked_fn)(void *, void *);
typedef int (*ir_decode_fn)(char **, int *, const char *, int);
typedef int (*inst_build_fn)(const Cxx11String *, void *);

static recvfrom_fn real_recvfrom_fn = NULL;
static sendto_fn real_sendto_fn = NULL;
static bind_fn real_bind_fn = NULL;
static unpack_fn real_speech_unpack_fn = NULL;
static free_unpacked_fn real_speech_free_fn = NULL;
static ir_decode_fn real_ir_decode_fn = NULL;
static inst_build_fn real_inst_build_fn = NULL;

static struct {
    int ready;
    unsigned msg_type_off;
    unsigned msg_upward_off;
    unsigned up_type_off;
    unsigned up_reg_off;
    unsigned up_prep_off;
    unsigned up_tx_off;
    unsigned reg_vendor_off;
    unsigned reg_codec_off;
    unsigned tx_type_off;
    unsigned tx_stream_off;
} g_refl;

static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static int g_speech_fd = -1;
static struct sockaddr_un g_mipns_peer;
static socklen_t g_mipns_peer_len = 0;
static char g_speech_codec[32] = "pcm16";
static char g_dialog_id[64] = "00000000000000000000000000000000";
static uint32_t g_turn_seq = 0;
static int g_llm_turn_active = 0;
static time_t g_turn_start_ts = 0;
static int g_udp_out_fd = -1;
static int g_audio_dump_fd = -1;

static char g_hijacked_dialog_id[64] = {0};
static char g_bypassed_dialog_id[64] = {0};
static char g_last_final_dialog_id[64] = {0};
static char g_hijack_rules[MAX_HIJACK_RULES][MAX_HIJACK_LEN];
static int g_hijack_rule_count = 0;
static char g_bypass_rules[MAX_HIJACK_RULES][MAX_HIJACK_LEN];
static int g_bypass_rule_count = 0;
static time_t g_native_followup_until = 0;

static char g_hw_model[32] = "UNKNOWN";
static char g_hw_rom[32] = "unknown";
static char g_hw_mac[24] = "unknown";

static const ProtobufCFieldDescriptor *find_field(const ProtobufCMessageDescriptor *desc, const char *name) {
    if (!desc || desc->magic != PROTOBUF_C_MESSAGE_DESCRIPTOR_MAGIC) return NULL;
    for (unsigned i = 0; i < desc->n_fields; i++) {
        if (desc->fields[i].name && strcmp(desc->fields[i].name, name) == 0) {
            return &desc->fields[i];
        }
    }
    return NULL;
}

static void init_reflection_once(void) {
    if (g_refl.ready) return;
    const ProtobufCMessageDescriptor *root =
        (const ProtobufCMessageDescriptor *)dlsym(RTLD_DEFAULT, "speech_message__descriptor");
    if (!root || root->magic != PROTOBUF_C_MESSAGE_DESCRIPTOR_MAGIC) return;

    const ProtobufCFieldDescriptor *f_type = find_field(root, "type");
    const ProtobufCFieldDescriptor *f_up = find_field(root, "upward");
    if (!f_type || !f_up || !f_up->descriptor) return;

    const ProtobufCMessageDescriptor *up_desc = (const ProtobufCMessageDescriptor *)f_up->descriptor;
    const ProtobufCFieldDescriptor *f_up_type = find_field(up_desc, "type");
    const ProtobufCFieldDescriptor *f_reg = find_field(up_desc, "register_request");
    const ProtobufCFieldDescriptor *f_prep = find_field(up_desc, "stream_prepare_request");
    const ProtobufCFieldDescriptor *f_tx = find_field(up_desc, "stream_transmitting");
    if (!f_up_type || !f_reg || !f_prep || !f_tx) return;

    const ProtobufCMessageDescriptor *reg_desc = (const ProtobufCMessageDescriptor *)f_reg->descriptor;
    const ProtobufCMessageDescriptor *tx_desc = (const ProtobufCMessageDescriptor *)f_tx->descriptor;

    const ProtobufCFieldDescriptor *f_vendor = find_field(reg_desc, "speech_vendor");
    const ProtobufCFieldDescriptor *f_codec = find_field(reg_desc, "speech_codec");
    const ProtobufCFieldDescriptor *f_tx_type = find_field(tx_desc, "type");
    const ProtobufCFieldDescriptor *f_stream = find_field(tx_desc, "stream");
    if (!f_vendor || !f_codec || !f_tx_type || !f_stream) return;

    g_refl.msg_type_off = f_type->offset;
    g_refl.msg_upward_off = f_up->offset;
    g_refl.up_type_off = f_up_type->offset;
    g_refl.up_reg_off = f_reg->offset;
    g_refl.up_prep_off = f_prep->offset;
    g_refl.up_tx_off = f_tx->offset;
    g_refl.reg_vendor_off = f_vendor->offset;
    g_refl.reg_codec_off = f_codec->offset;
    g_refl.tx_type_off = f_tx_type->offset;
    g_refl.tx_stream_off = f_stream->offset;
    g_refl.ready = 1;
}

static void resolve_symbols(void) {
    if (!real_recvfrom_fn) real_recvfrom_fn = (recvfrom_fn)dlsym(RTLD_NEXT, "recvfrom");
    if (!real_sendto_fn) real_sendto_fn = (sendto_fn)dlsym(RTLD_NEXT, "sendto");
    if (!real_bind_fn) real_bind_fn = (bind_fn)dlsym(RTLD_NEXT, "bind");
    if (!real_speech_unpack_fn) real_speech_unpack_fn = (unpack_fn)dlsym(RTLD_DEFAULT, "speech_message__unpack");
    if (!real_speech_free_fn) real_speech_free_fn = (free_unpacked_fn)dlsym(RTLD_DEFAULT, "speech_message__free_unpacked");
    if (!real_ir_decode_fn) real_ir_decode_fn = (ir_decode_fn)dlsym(RTLD_NEXT, "ir_code_decode");
    if (!real_inst_build_fn) {
        real_inst_build_fn = (inst_build_fn)dlsym(
            RTLD_NEXT,
            "_ZN4aivs11Instruction5buildERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEERSt10shared_ptrIS0_E");
    }
}

static void read_trimmed_file(const char *path, char *out, size_t sz) {
    out[0] = '\0';
    int fd = open(path, O_RDONLY);
    if (fd < 0) return;
    ssize_t n = read(fd, out, sz - 1);
    close(fd);
    if (n <= 0) {
        out[0] = '\0';
        return;
    }
    out[n] = '\0';
    char *nl = strpbrk(out, "\r\n");
    if (nl) *nl = '\0';
}

static void parse_uci_option(const char *text, const char *opt_name, char *out, size_t out_sz) {
    char pat[64];
    snprintf(pat, sizeof(pat), "option %s", opt_name);
    const char *p = strstr(text, pat);
    if (!p) return;
    p += strlen(pat);
    while (*p == ' ' || *p == '\t') p++;
    char quote = 0;
    if (*p == '\'' || *p == '"') quote = *p++;
    size_t o = 0;
    while (*p && o + 1 < out_sz) {
        if (quote ? (*p == quote) : (*p == ' ' || *p == '\t' || *p == '\r' || *p == '\n')) break;
        out[o++] = *p++;
    }
    out[o] = '\0';
}

static void init_device_identity(void) {
    char ver_buf[1024];
    ver_buf[0] = '\0';
    int fd = open("/usr/share/mico/version", O_RDONLY);
    if (fd < 0) fd = open("/etc/mico_version", O_RDONLY);
    if (fd >= 0) {
        ssize_t n = read(fd, ver_buf, sizeof(ver_buf) - 1);
        close(fd);
        if (n > 0) {
            ver_buf[n] = '\0';
            char model[32] = {0};
            char rom[32] = {0};
            parse_uci_option(ver_buf, "HARDWARE", model, sizeof(model));
            parse_uci_option(ver_buf, "ROM", rom, sizeof(rom));
            if (model[0]) {
                for (size_t i = 0; model[i]; i++) {
                    model[i] = (char)toupper((unsigned char)model[i]);
                }
                strncpy(g_hw_model, model, sizeof(g_hw_model) - 1);
            }
            if (rom[0]) {
                strncpy(g_hw_rom, rom, sizeof(g_hw_rom) - 1);
            }
        }
    }

    const char *mac_paths[] = {
        "/sys/class/net/wlan0/address",
        "/sys/class/net/eth0/address",
        "/sys/class/net/br-lan/address",
        NULL
    };
    for (int i = 0; mac_paths[i]; i++) {
        char mac[32];
        read_trimmed_file(mac_paths[i], mac, sizeof(mac));
        if (strlen(mac) == 17 && mac[2] == ':') {
            for (size_t j = 0; mac[j]; j++) {
                mac[j] = (char)tolower((unsigned char)mac[j]);
            }
            strncpy(g_hw_mac, mac, sizeof(g_hw_mac) - 1);
            break;
        }
    }
}

static void read_encoded_device_name(char *out, size_t out_sz) {
    char raw_name[64] = {0};
    FILE *fp = fopen(AIRPLAY_CONF, "r");
    if (fp) {
        char line[192];
        while (fgets(line, sizeof(line), fp)) {
            char *p = line;
            while (*p == ' ' || *p == '\t') p++;
            if (strncmp(p, "name", 4) == 0 && (p[4] == ' ' || p[4] == '\t' || p[4] == '=')) {
                char *q1 = strchr(p, '"');
                char *q2 = q1 ? strchr(q1 + 1, '"') : NULL;
                if (q1 && q2 && q2 > q1 + 1) {
                    size_t len = (size_t)(q2 - (q1 + 1));
                    if (len >= sizeof(raw_name)) len = sizeof(raw_name) - 1;
                    memcpy(raw_name, q1 + 1, len);
                    raw_name[len] = '\0';
                    break;
                }
            }
        }
        fclose(fp);
    }
    if (!raw_name[0]) {
        if (strcmp(g_hw_model, "LX06") == 0) {
            strcpy(raw_name, "小爱音箱Pro");
        } else if (strcmp(g_hw_model, "OH2P") == 0) {
            strcpy(raw_name, "Xiaomi智能音箱Pro");
        } else {
            strncpy(raw_name, g_hw_model, sizeof(raw_name) - 1);
        }
    }
    size_t o = 0;
    for (const unsigned char *s = (const unsigned char *)raw_name; *s && o + 4 < out_sz; s++) {
        if (*s == ' ' || *s == '\t') {
            memcpy(out + o, "%20", 3);
            o += 3;
        } else if (*s == '%') {
            memcpy(out + o, "%25", 3);
            o += 3;
        } else if (*s >= 0x21) {
            out[o++] = (char)*s;
        }
    }
    out[o] = '\0';
}

static int is_token_required(void) {
    char expected[128];
    read_trimmed_file(TOKEN_FILE, expected, sizeof(expected));
    if (expected[0]) return 1;
    const char *env = getenv("XIAOAI_BRIDGE_TOKEN");
    return (env && *env) ? 1 : 0;
}

static void read_current_nas(char *out, size_t out_sz) {
    read_trimmed_file(NAS_FILE, out, out_sz);
    if (!out[0]) {
        const char *env = getenv("XIAOAI_NAS_ADDR");
        if (env && *env) strncpy(out, env, out_sz - 1);
    }
}

static int get_mode(void) {
    char buf[32];
    read_trimmed_file(MODE_FILE, buf, sizeof(buf));
    if (strcmp(buf, "llm_audio") == 0) return MODE_LLM_AUDIO;
    if (strcmp(buf, "llm") == 0 || strcmp(buf, "llm_text") == 0) return MODE_LLM_TEXT;
    return MODE_NATIVE;
}

static const char *mode_name(int m) {
    if (m == MODE_LLM_TEXT) return "llm";
    if (m == MODE_LLM_AUDIO) return "llm_audio";
    return "native";
}

static void set_mode(const char *mode) {
    int fd = open(MODE_FILE, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
        write(fd, mode, strlen(mode));
        write(fd, "\n", 1);
        close(fd);
    }
    syslog(LOG_INFO, "[xiaoai_bridge] mode=%s", mode);
}

static void save_rule_table_locked(const char *path, char rules[][MAX_HIJACK_LEN], int count) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return;
    for (int i = 0; i < count; i++) {
        size_t len = strlen(rules[i]);
        if (len > 0) {
            write(fd, rules[i], len);
            write(fd, "\n", 1);
        }
    }
    close(fd);
}

static void add_rule_to_table_locked(char rules[][MAX_HIJACK_LEN], int *count, const char *rule, size_t len) {
    while (len > 0 && (rule[0] == ' ' || rule[0] == '\t' || rule[0] == '\r' || rule[0] == '\n')) {
        rule++;
        len--;
    }
    while (len > 0 && (rule[len - 1] == ' ' || rule[len - 1] == '\t' || rule[len - 1] == '\r' || rule[len - 1] == '\n')) {
        len--;
    }
    if (len == 0 || len >= MAX_HIJACK_LEN || *count >= MAX_HIJACK_RULES) return;

    char tmp[MAX_HIJACK_LEN];
    memcpy(tmp, rule, len);
    tmp[len] = '\0';
    for (int i = 0; i < *count; i++) {
        if (strcmp(rules[i], tmp) == 0) return;
    }
    memcpy(rules[*count], tmp, len + 1);
    (*count)++;
}

static void load_rule_table_locked(const char *path, char rules[][MAX_HIJACK_LEN], int *count) {
    *count = 0;
    FILE *fp = fopen(path, "r");
    if (!fp) return;
    char line[MAX_HIJACK_LEN + 16];
    while (fgets(line, sizeof(line), fp) != NULL && *count < MAX_HIJACK_RULES) {
        add_rule_to_table_locked(rules, count, line, strlen(line));
    }
    fclose(fp);
}

static void save_hijack_rules_locked(void) {
    save_rule_table_locked(HIJACK_FILE, g_hijack_rules, g_hijack_rule_count);
}

static void add_hijack_rule_locked(const char *rule, size_t len) {
    add_rule_to_table_locked(g_hijack_rules, &g_hijack_rule_count, rule, len);
}

static void load_hijack_rules_locked(void) {
    load_rule_table_locked(HIJACK_FILE, g_hijack_rules, &g_hijack_rule_count);
}

static void save_bypass_rules_locked(void) {
    save_rule_table_locked(BYPASS_FILE, g_bypass_rules, g_bypass_rule_count);
}

static void add_bypass_rule_locked(const char *rule, size_t len) {
    add_rule_to_table_locked(g_bypass_rules, &g_bypass_rule_count, rule, len);
}

static void load_bypass_rules_locked(void) {
    load_rule_table_locked(BYPASS_FILE, g_bypass_rules, &g_bypass_rule_count);
}

static void strip_utterance_edges(const char *src, char *dst, size_t dst_sz) {
    if (!src || !dst || dst_sz == 0) return;
    while (*src == ' ' || *src == '\t' || *src == '\r' || *src == '\n') src++;
    size_t len = strlen(src);
    if (len >= dst_sz) len = dst_sz - 1;
    memcpy(dst, src, len);
    dst[len] = '\0';

    while (len > 0) {
        unsigned char c = (unsigned char)dst[len - 1];
        if (c == ' ' || c == '\t' || c == '\r' || c == '\n' ||
            c == '.' || c == '!' || c == '?' || c == ',' || c == ';') {
            dst[--len] = '\0';
            continue;
        }
        /* Strip UTF-8 Chinese trailing punctuation: 。(E3 80 82), ！(EF BC 81), ？(EF BC 9F), ，(EF BC 8C) */
        if (len >= 3) {
            unsigned char b0 = (unsigned char)dst[len - 3];
            unsigned char b1 = (unsigned char)dst[len - 2];
            unsigned char b2 = (unsigned char)dst[len - 1];
            if ((b0 == 0xE3 && b1 == 0x80 && b2 == 0x82) ||
                (b0 == 0xEF && b1 == 0xBC && (b2 == 0x81 || b2 == 0x9F || b2 == 0x8C))) {
                len -= 3;
                dst[len] = '\0';
                continue;
            }
        }
        break;
    }
}

static int match_rule_table_locked(char rules[][MAX_HIJACK_LEN], int count, const char *text) {
    if (!text || !*text || count <= 0) return 0;
    char clean[512];
    strip_utterance_edges(text, clean, sizeof(clean));
    if (!clean[0]) return 0;

    for (int i = 0; i < count; i++) {
        const char *r = rules[i];
        if (r[0] == '^') {
            const char *pat = r + 1;
            size_t plen = strlen(pat);
            if (plen > 0 && strncmp(clean, pat, plen) == 0) return 1;
        } else if (r[0] == '=') {
            const char *pat = r + 1;
            if (pat[0] && strcmp(clean, pat) == 0) return 1;
        } else {
            if (r[0] && strstr(clean, r) != NULL) return 1;
        }
    }
    return 0;
}

static int match_native_hijack_locked(const char *text) {
    return match_rule_table_locked(g_hijack_rules, g_hijack_rule_count, text);
}

static int match_llm_bypass_locked(const char *text) {
    return match_rule_table_locked(g_bypass_rules, g_bypass_rule_count, text);
}

static size_t json_escape(const char *src, char *dst, size_t dst_sz) {
    size_t o = 0;
    for (const unsigned char *p = (const unsigned char *)src; *p && o + 2 < dst_sz; p++) {
        unsigned char c = *p;
        if (c == '"' || c == '\\') {
            if (o + 3 >= dst_sz) break;
            dst[o++] = '\\';
            dst[o++] = (char)c;
        } else if (c == '\n') {
            if (o + 3 >= dst_sz) break;
            dst[o++] = '\\';
            dst[o++] = 'n';
        } else if (c == '\r' || c == '\t') {
            dst[o++] = ' ';
        } else if (c >= 0x20) {
            dst[o++] = (char)c;
        }
    }
    dst[o] = '\0';
    return o;
}

/* Safe double-fork execvp (zero shell injection, zero zombies) */
static int spawn_execv_detached(char *const argv[]) {
    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        pid_t pid2 = fork();
        if (pid2 == 0) {
            int nullfd = open("/dev/null", O_RDWR);
            if (nullfd >= 0) {
                dup2(nullfd, STDIN_FILENO);
                dup2(nullfd, STDOUT_FILENO);
                dup2(nullfd, STDERR_FILENO);
                if (nullfd > 2) close(nullfd);
            }
            unsetenv("LD_PRELOAD");
            execvp(argv[0], argv);
            _exit(127);
        }
        _exit(0);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    return 0;
}

/* Synchronous execvp capturing stdout safely (no shell) */
static int run_execv_capture(char *const argv[], char *out, size_t out_sz) {
    if (out && out_sz > 0) out[0] = '\0';
    int pfd[2];
    if (pipe(pfd) < 0) return -1;

    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return -1;
    }
    if (pid == 0) {
        close(pfd[0]);
        dup2(pfd[1], STDOUT_FILENO);
        int nullfd = open("/dev/null", O_RDWR);
        if (nullfd >= 0) {
            dup2(nullfd, STDIN_FILENO);
            dup2(nullfd, STDERR_FILENO);
            if (nullfd > 2) close(nullfd);
        }
        close(pfd[1]);
        unsetenv("LD_PRELOAD");
        execvp(argv[0], argv);
        _exit(127);
    }
    close(pfd[1]);
    size_t total = 0;
    if (out && out_sz > 1) {
        ssize_t n;
        while ((n = read(pfd[0], out + total, out_sz - 1 - total)) > 0) {
            total += (size_t)n;
            if (total >= out_sz - 1) break;
        }
        out[total] = '\0';
    }
    close(pfd[0]);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static int spawn_ubus_call(const char *object, const char *method, const char *json_arg) {
    if (json_arg && *json_arg) {
        char *argv[] = {"ubus", "-t", "5", "call", (char *)object, (char *)method, (char *)json_arg, NULL};
        return spawn_execv_detached(argv);
    }
    char *argv[] = {"ubus", "-t", "5", "call", (char *)object, (char *)method, NULL};
    return spawn_execv_detached(argv);
}

static void exec_tts_async(const char *text) {
    if (!text || !*text) return;
    char esc[1536];
    char payload[1600];
    json_escape(text, esc, sizeof(esc));
    snprintf(payload, sizeof(payload), "{\"text\":\"%s\"}", esc);
    spawn_ubus_call("mibrain", "text_to_speech", payload);
}

static int json_extract_string(const char *js, size_t len, const char *key, char *out, size_t out_sz);

typedef struct {
    int cfd;
    struct sockaddr_in peer;
    socklen_t plen;
    char text[1536];
} TtsSyncTask;

/* Runs TTS synthesis + synchronous miplayer playback in a detached thread, then replies OK tts_done */
static void *tts_sync_worker(void *arg) {
    TtsSyncTask *t = (TtsSyncTask *)arg;
    char esc[1536];
    char payload[1600];
    json_escape(t->text, esc, sizeof(esc));
    snprintf(payload, sizeof(payload), "{\"text\":\"%s\",\"save\":1}", esc);

    char ubus_out[1024];
    char *ubus_argv[] = {"ubus", "-t", "10", "-S", "call", "mibrain", "text_to_speech", payload, NULL};
    int rc = run_execv_capture(ubus_argv, ubus_out, sizeof(ubus_out));

    char path[256] = {0};
    if (rc == 0) {
        /* ubus -S returns nested escaped JSON, e.g. {"code":0,"info":"{ \"path\": \"\\\/tmp\\\/tts\\\/xxx.mp3\" }"} */
        const char *p = strstr(ubus_out, "/tmp");
        if (p) {
            size_t o = 0;
            while (*p && o + 1 < sizeof(path)) {
                if (*p == '\\') {
                    while (*p == '\\') p++;
                    if (*p == '/') {
                        if (o == 0 || path[o - 1] != '/') path[o++] = '/';
                        p++;
                        continue;
                    }
                    break;
                }
                if (*p == '"' || *p == ' ' || *p == '\n' || *p == '}') break;
                path[o++] = *p++;
            }
            path[o] = '\0';
        }
    }

    const char *reply = "ERR tts_failed\n";
    if (path[0] && access(path, R_OK) == 0) {
        char *play_argv[] = {"miplayer", "-f", path, NULL};
        run_execv_capture(play_argv, NULL, 0);
        unlink(path);
        reply = "OK tts_done\n";
    } else {
        /* Fallback to direct mibrain text_to_speech without save */
        exec_tts_async(t->text);
        reply = "OK tts_async_fallback\n";
    }

    resolve_symbols();
    if (real_sendto_fn) {
        real_sendto_fn(t->cfd, reply, strlen(reply), 0, (const struct sockaddr *)&t->peer, t->plen);
    }
    free(t);
    return NULL;
}

static void exec_play_url(const char *url) {
    if (!url || !*url) return;
    char esc[1024];
    char payload[1100];
    json_escape(url, esc, sizeof(esc));
    snprintf(payload, sizeof(payload), "{\"url\":\"%s\",\"type\":1}", esc);
    spawn_ubus_call("mediaplayer", "player_play_url", payload);
}

static int exec_media_op(const char *op) {
    if (!op) return -1;
    if (strcmp(op, "play") != 0 && strcmp(op, "pause") != 0 &&
        strcmp(op, "stop") != 0 && strcmp(op, "next") != 0 &&
        strcmp(op, "prev") != 0 && strcmp(op, "toggle") != 0) {
        return -1;
    }
    char payload[64];
    snprintf(payload, sizeof(payload), "{\"action\":\"%s\"}", op);
    return spawn_ubus_call("mediaplayer", "player_play_operation", payload);
}

static int exec_volume(int vol) {
    if (vol < 0) vol = 0;
    if (vol > 100) vol = 100;
    char payload[64];
    snprintf(payload, sizeof(payload), "{\"volume\":%d,\"media\":\"common\"}", vol);
    return spawn_ubus_call("mediaplayer", "player_set_volume", payload);
}

static int exec_led(int on, int id) {
    if (id <= 0 || id > 30) return -1;
    char id_str[8];
    snprintf(id_str, sizeof(id_str), "%d", id);
    char *argv[] = {on ? "/bin/show_led" : "/bin/shut_led", id_str, NULL};
    return spawn_execv_detached(argv);
}

static void exec_abort_output(void) {
    char *k1[] = {"killall", "miplayer", NULL};
    spawn_execv_detached(k1);
}

static int exec_duck(int pct) {
    if (pct < 5) pct = 5;
    if (pct > 100) pct = 100;
    int cur = -1;
    char out[512];
    char *get_argv[] = {"amixer", "sget", "mysoftvol", NULL};
    if (run_execv_capture(get_argv, out, sizeof(out)) == 0) {
        char *lb = strchr(out, '[');
        if (lb) {
            int parsed = atoi(lb + 1);
            if (parsed > 0 && parsed <= 100) {
                cur = parsed;
                if (access(DUCK_VOL_FILE, F_OK) != 0) {
                    char buf[16];
                    int fd = open(DUCK_VOL_FILE, O_WRONLY | O_CREAT | O_TRUNC, 0644);
                    if (fd >= 0) {
                        int n = snprintf(buf, sizeof(buf), "%d\n", cur);
                        write(fd, buf, (size_t)n);
                        close(fd);
                    }
                }
            }
        }
    }
    int target_pct = pct;
    if (cur > 0) {
        /* Treat pct as relative ratio of current volume, never louder than cur */
        target_pct = (cur * pct) / 100;
        if (target_pct < 5) target_pct = (cur < 5) ? cur : 5;
        if (target_pct > cur) target_pct = cur;
    }
    char target[16];
    snprintf(target, sizeof(target), "%d%%", target_pct);
    char *set_argv[] = {"amixer", "sset", "mysoftvol", target, NULL};
    return spawn_execv_detached(set_argv);
}

static int exec_unduck(void) {
    char buf[16];
    read_trimmed_file(DUCK_VOL_FILE, buf, sizeof(buf));
    unlink(DUCK_VOL_FILE);
    int prev = atoi(buf);
    if (prev <= 0 || prev > 100) return 0;
    char target[16];
    snprintf(target, sizeof(target), "%d%%", prev);
    char *set_argv[] = {"amixer", "sset", "mysoftvol", target, NULL};
    return spawn_execv_detached(set_argv);
}

static int validate_ir_csv(const char *csv) {
    if (!csv || !*csv) return 0;
    int count = 0;
    int in_num = 0;
    for (const char *p = csv; *p; p++) {
        if (*p >= '0' && *p <= '9') {
            if (!in_num) {
                count++;
                in_num = 1;
            }
        } else if (*p == ',') {
            if (!in_num) return 0;
            in_num = 0;
        } else {
            return 0;
        }
    }
    return (in_num && count >= 2 && (count % 2) == 0);
}

static int exec_ir_play(const char *csv) {
    if (!validate_ir_csv(csv)) return -1;
    char payload[2048];
    if (strlen(csv) > 1900) return -1;
    snprintf(payload, sizeof(payload), "{\"freq\":38000,\"code\":\"%s\"}", csv);
    return spawn_ubus_call("ir_agent", "play", payload);
}

static int validate_ir_key(const char *key) {
    if (!key || !*key) return 0;
    size_t len = 0;
    for (const char *p = key; *p; p++) {
        char c = *p;
        if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
              (c >= '0' && c <= '9') || c == '_' || c == '-')) {
            return 0;
        }
        if (++len > 32) return 0;
    }
    return 1;
}

static int extract_clean_ir_csv(const char *raw, char *out, size_t out_sz) {
    if (!raw || !out || out_sz < 16) return 0;
    out[0] = '\0';
    while (*raw && (*raw < '0' || *raw > '9')) raw++;
    size_t o = 0;
    int count = 0;
    int in_num = 0;
    for (const char *p = raw; *p && o + 10 < out_sz; p++) {
        if (*p >= '0' && *p <= '9') {
            if (!in_num) {
                count++;
                in_num = 1;
            }
            out[o++] = *p;
        } else if (*p == ',') {
            if (!in_num) break;
            in_num = 0;
            out[o++] = ',';
        } else {
            break;
        }
    }
    while (o > 0 && out[o - 1] == ',') {
        o--;
    }
    out[o] = '\0';
    if (count < 4) {
        out[0] = '\0';
        return 0;
    }
    if ((count % 2) != 0 && o + 8 < out_sz) {
        memcpy(out + o, ",100000", 8);
    }
    return validate_ir_csv(out);
}

static int read_ir_csv_file(const char *path, char *out, size_t out_sz) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    char buf[2048];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return 0;
    buf[n] = '\0';
    return extract_clean_ir_csv(buf, out, out_sz);
}

static int exec_ir_learn_start(const char *key) {
    if (!validate_ir_key(key)) return -1;
    char payload[96];
    snprintf(payload, sizeof(payload), "{\"key\":\"%s\"}", key);
    char out[256];
    char *argv[] = {"ubus", "-t", "3", "-S", "call", "ir_agent", "learn", payload, NULL};
    return (run_execv_capture(argv, out, sizeof(out)) == 0 && strstr(out, "\"code\":0") != NULL) ? 0 : -1;
}

static int exec_ir_learn_stop(const char *key) {
    if (!validate_ir_key(key)) return -1;
    char payload[96];
    snprintf(payload, sizeof(payload), "{\"key\":\"%s\"}", key);
    char out[256];
    char *argv[] = {"ubus", "-t", "3", "-S", "call", "ir_agent", "learn_stop", payload, NULL};
    run_execv_capture(argv, out, sizeof(out));
    return 0;
}

/* Returns: 1 = captured CSV in out, 0 = still waiting, -1 = error/timeout */
static int exec_ir_learn_read(const char *key, char *out, size_t out_sz) {
    if (!validate_ir_key(key)) return -1;
    char payload[96];
    snprintf(payload, sizeof(payload), "{\"key\":\"%s\"}", key);
    char ubus_out[2200];
    char *argv[] = {"ubus", "-t", "3", "-S", "call", "ir_agent", "read", payload, NULL};
    if (run_execv_capture(argv, ubus_out, sizeof(ubus_out)) != 0) return -1;
    if (strstr(ubus_out, "\"code\":0") == NULL) return -1;

    char info[2048] = {0};
    json_extract_string(ubus_out, strlen(ubus_out), "info", info, sizeof(info));
    if (info[0] == '/') {
        if (read_ir_csv_file(info, out, out_sz)) return 1;
    } else if (info[0] >= '0' && info[0] <= '9') {
        if (extract_clean_ir_csv(info, out, out_sz)) return 1;
    }
    char fallback_path[96];
    snprintf(fallback_path, sizeof(fallback_path), "/tmp/ir-agent/%s", key);
    if (read_ir_csv_file(fallback_path, out, out_sz)) return 1;
    return 0;
}

static int json_extract_string(const char *js, size_t len, const char *key, char *out, size_t out_sz) {
    if (!js || !key || !out || out_sz == 0) return 0;
    out[0] = '\0';
    char pat[64];
    int plen = snprintf(pat, sizeof(pat), "\"%s\"", key);
    if (plen <= 0) return 0;

    const char *end = js + len;
    const char *p = js;
    while (p + plen < end) {
        const char *hit = (const char *)memmem(p, (size_t)(end - p), pat, (size_t)plen);
        if (!hit) return 0;
        const char *q = hit + plen;
        while (q < end && (*q == ' ' || *q == '\t' || *q == '\r' || *q == '\n')) q++;
        if (q < end && *q == ':') {
            q++;
            while (q < end && (*q == ' ' || *q == '\t' || *q == '\r' || *q == '\n')) q++;
            if (q < end && *q == '"') {
                q++;
                size_t o = 0;
                while (q < end && *q != '"' && o + 1 < out_sz) {
                    if (*q == '\\' && q + 1 < end) q++;
                    out[o++] = *q++;
                }
                out[o] = '\0';
                return 1;
            }
        }
        p = hit + plen;
    }
    return 0;
}

static int json_field_is_true(const char *js, size_t len, const char *key) {
    char pat[64];
    int plen = snprintf(pat, sizeof(pat), "\"%s\"", key);
    if (plen <= 0) return 0;
    const char *end = js + len;
    const char *hit = (const char *)memmem(js, len, pat, (size_t)plen);
    if (!hit) return 0;
    const char *q = hit + plen;
    while (q < end && (*q == ' ' || *q == '\t' || *q == '\r' || *q == '\n')) q++;
    if (q < end && *q == ':') {
        q++;
        while (q < end && (*q == ' ' || *q == '\t' || *q == '\r' || *q == '\n')) q++;
        if (end - q >= 4 && memcmp(q, "true", 4) == 0) return 1;
    }
    return 0;
}

static void forward_to_nas(const char *tag, const char *dialog_id, const uint8_t *payload, size_t len) {
    char addr_buf[64];
    read_trimmed_file(NAS_FILE, addr_buf, sizeof(addr_buf));
    if (!addr_buf[0]) {
        const char *env = getenv("XIAOAI_NAS_ADDR");
        if (env && *env) strncpy(addr_buf, env, sizeof(addr_buf) - 1);
    }
    if (!addr_buf[0]) return;

    char *colon = strchr(addr_buf, ':');
    if (!colon) return;
    *colon = '\0';
    int port = atoi(colon + 1);
    if (port <= 0) return;

    if (g_udp_out_fd < 0) {
        g_udp_out_fd = socket(AF_INET, SOCK_DGRAM, 0);
    }
    if (g_udp_out_fd < 0) return;

    struct sockaddr_in dst;
    memset(&dst, 0, sizeof(dst));
    dst.sin_family = AF_INET;
    dst.sin_port = htons((uint16_t)port);
    if (inet_pton(AF_INET, addr_buf, &dst.sin_addr) != 1) return;

    uint8_t pkt[4096];
    const char *did = (dialog_id && *dialog_id) ? dialog_id : "-";
    int hdr_len = snprintf((char *)pkt, 192, "XIAOAI2 %s %s %u %s\n", tag, did, g_turn_seq, g_speech_codec);
    if (hdr_len <= 0) return;
    size_t copy_len = len;
    if ((size_t)hdr_len + copy_len > sizeof(pkt)) {
        copy_len = sizeof(pkt) - (size_t)hdr_len;
    }
    if (copy_len > 0 && payload) {
        memcpy(pkt + hdr_len, payload, copy_len);
    }
    resolve_symbols();
    if (real_sendto_fn) {
        real_sendto_fn(g_udp_out_fd, pkt, (size_t)hdr_len + copy_len, 0,
                       (const struct sockaddr *)&dst, sizeof(dst));
    }
}

/* Minimal protobuf wire encoder for downward SpeechMessage responses */
static size_t put_varint(uint8_t *dst, uint64_t v) {
    size_t i = 0;
    while (v >= 0x80) {
        dst[i++] = (uint8_t)((v & 0x7f) | 0x80);
        v >>= 7;
    }
    dst[i++] = (uint8_t)v;
    return i;
}

static size_t put_tag(uint8_t *dst, uint32_t field, uint32_t wire) {
    return put_varint(dst, ((uint64_t)field << 3) | wire);
}

static size_t put_bytes_field(uint8_t *dst, uint32_t field, const uint8_t *src, size_t len) {
    size_t n = put_tag(dst, field, 2);
    n += put_varint(dst + n, len);
    if (len > 0) memcpy(dst + n, src, len);
    return n + len;
}

static void send_mipns_downward(uint32_t down_type, const char *dialog_id,
                                uint32_t body_field, const uint8_t *body, size_t body_len) {
    resolve_symbols();
    if (g_speech_fd < 0 || g_mipns_peer_len == 0 || !real_sendto_fn) return;

    uint8_t down[128];
    size_t dn = 0;
    dn += put_tag(down + dn, 1, 0);
    dn += put_varint(down + dn, down_type);
    if (dialog_id && *dialog_id) {
        dn += put_bytes_field(down + dn, 2, (const uint8_t *)dialog_id, strlen(dialog_id));
    }
    if (body && body_len > 0 && body_field > 0) {
        dn += put_bytes_field(down + dn, body_field, body, body_len);
    }

    uint8_t outer[192];
    size_t on = 0;
    on += put_tag(outer + on, 1, 0);
    on += put_varint(outer + on, SPEECH_TYPE_DOWNWARD);
    on += put_bytes_field(outer + on, 3, down, dn);

    real_sendto_fn(g_speech_fd, outer, on, 0, (const struct sockaddr *)&g_mipns_peer, g_mipns_peer_len);
}

static void make_new_dialog_id(void) {
    unsigned int seed = (unsigned int)time(NULL) ^ (unsigned int)getpid() ^ (++g_turn_seq * 2654435761u);
    snprintf(g_dialog_id, sizeof(g_dialog_id), "%08x%08x%08x%08x",
             seed, seed ^ 0xa5a5a5a5u, g_turn_seq, (unsigned int)time(NULL));
}

static void finish_llm_turn_locked(int send_stop, int continue_dialog) {
    if (!g_llm_turn_active && !continue_dialog) return;
    if (send_stop && g_llm_turn_active) {
        send_mipns_downward(DOWN_STOP_CAPTURE, g_dialog_id, 0, NULL, 0);
    }
    if (continue_dialog) {
        /* expect_speech_message: enable_wakeup=false (field 2 = 0) */
        uint8_t exp[4];
        size_t en = 0;
        en += put_tag(exp + en, 2, 0);
        en += put_varint(exp + en, 0);
        send_mipns_downward(DOWN_EXPECT_SPEECH, g_dialog_id, 4, exp, en);
    }
    uint8_t fin[12];
    size_t fn = 0;
    fn += put_tag(fin + fn, 1, 0); fn += put_varint(fin + fn, 0);
    fn += put_tag(fin + fn, 2, 0); fn += put_varint(fin + fn, continue_dialog ? 1 : 0);
    fn += put_tag(fin + fn, 3, 0); fn += put_varint(fin + fn, 1);
    send_mipns_downward(DOWN_DIALOG_FINISH, g_dialog_id, 6, fin, fn);

    if (g_audio_dump_fd >= 0) {
        close(g_audio_dump_fd);
        g_audio_dump_fd = -1;
    }
    g_llm_turn_active = 0;
}

static void *followup_trigger_worker(void *arg) {
    (void)arg;
    usleep(120 * 1000);
    spawn_ubus_call("pnshelper", "event_notify", "{\"src\":1,\"event\":0}");
    return NULL;
}

static void trigger_followup_capture(int timeout_secs) {
    if (timeout_secs <= 0) timeout_secs = 15;
    pthread_mutex_lock(&g_lock);
    int mode = get_mode();
    if (mode == MODE_LLM_AUDIO) {
        finish_llm_turn_locked(1, 1);
    } else if (mode == MODE_NATIVE) {
        g_native_followup_until = time(NULL) + timeout_secs;
    }
    pthread_mutex_unlock(&g_lock);

    pthread_t tid;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    pthread_create(&tid, &attr, followup_trigger_worker, NULL);
    pthread_attr_destroy(&attr);
}

static int check_is_speech_socket(int fd) {
    if (fd < 0) return 0;
    if (fd == g_speech_fd) return 1;
    struct sockaddr_un sa;
    socklen_t slen = sizeof(sa);
    memset(&sa, 0, sizeof(sa));
    if (getsockname(fd, (struct sockaddr *)&sa, &slen) == 0 && sa.sun_family == AF_UNIX) {
        if (strstr(sa.sun_path, "speech.usock") != NULL) {
            g_speech_fd = fd;
            return 1;
        }
    }
    return 0;
}

static int inspect_or_intercept_speech(int fd, const uint8_t *buf, size_t len,
                                       const struct sockaddr *src_addr, socklen_t addrlen) {
    resolve_symbols();
    init_reflection_once();
    if (!g_refl.ready || !real_speech_unpack_fn || !real_speech_free_fn) return 0;

    void *msg = real_speech_unpack_fn(NULL, len, buf);
    if (!msg) return 0;

    int intercept = 0;
    const uint8_t *base = (const uint8_t *)msg;
    uint32_t msg_type = *(const uint32_t *)(base + g_refl.msg_type_off);
    const uint8_t *up = *(const uint8_t *const *)(base + g_refl.msg_upward_off);

    if (msg_type == SPEECH_TYPE_UPWARD && up != NULL) {
        uint32_t up_type = *(const uint32_t *)(up + g_refl.up_type_off);

        pthread_mutex_lock(&g_lock);
        if (src_addr && addrlen > 0 && addrlen <= sizeof(g_mipns_peer)) {
            memcpy(&g_mipns_peer, src_addr, addrlen);
            g_mipns_peer_len = addrlen;
        }
        g_speech_fd = fd;

        if (up_type == UP_REGISTER) {
            const uint8_t *reg = *(const uint8_t *const *)(up + g_refl.up_reg_off);
            if (reg) {
                const char *codec = *(const char *const *)(reg + g_refl.reg_codec_off);
                if (codec && *codec) {
                    strncpy(g_speech_codec, codec, sizeof(g_speech_codec) - 1);
                }
            }
            intercept = 0;
        } else if (get_mode() == MODE_LLM_AUDIO) {
            if (up_type == UP_STREAM_PREPARE) {
                if (g_llm_turn_active) finish_llm_turn_locked(1, 0);
                make_new_dialog_id();
                g_llm_turn_active = 1;
                g_turn_start_ts = time(NULL);
                if (g_audio_dump_fd >= 0) close(g_audio_dump_fd);
                g_audio_dump_fd = open(AUDIO_DUMP_FILE, O_WRONLY | O_CREAT | O_TRUNC, 0644);

                uint8_t resp[4];
                size_t rn = 0;
                rn += put_tag(resp + rn, 1, 0);
                rn += put_varint(resp + rn, 1);
                send_mipns_downward(DOWN_STREAM_PREPARE_RESPONSE, g_dialog_id, 3, resp, rn);

                forward_to_nas("PREPARE", g_dialog_id, (const uint8_t *)g_dialog_id, strlen(g_dialog_id));
                intercept = 1;
            } else if (up_type == UP_STREAM_TRANSMITTING) {
                const uint8_t *tx = *(const uint8_t *const *)(up + g_refl.up_tx_off);
                if (tx) {
                    uint32_t tx_type = *(const uint32_t *)(tx + g_refl.tx_type_off);
                    const ProtobufCBinaryData *stream =
                        (const ProtobufCBinaryData *)(tx + g_refl.tx_stream_off);
                    if (tx_type == STREAM_ASR && stream && stream->data && stream->len > 0) {
                        if (g_audio_dump_fd >= 0) write(g_audio_dump_fd, stream->data, stream->len);
                        forward_to_nas("AUDIO", g_dialog_id, stream->data, stream->len);
                    }
                }
                if (g_llm_turn_active && (time(NULL) - g_turn_start_ts) >= 15) {
                    forward_to_nas("END", g_dialog_id, NULL, 0);
                    finish_llm_turn_locked(1, 0);
                }
                intercept = 1;
            } else if (up_type == UP_STREAM_END || up_type == UP_STREAM_CANCEL) {
                forward_to_nas(up_type == UP_STREAM_END ? "END" : "CANCEL", g_dialog_id, NULL, 0);
                finish_llm_turn_locked(0, 0);
                intercept = 1;
            }
        } else if (get_mode() == MODE_LLM_TEXT && up_type == UP_STREAM_PREPARE) {
            /* Notify NAS immediately on wake so music pause/duck & TTS abort happen right away */
            forward_to_nas("WAKE", "-", NULL, 0);
            intercept = 0;
        }
        pthread_mutex_unlock(&g_lock);
    }

    real_speech_free_fn(msg, NULL);
    return intercept;
}

int bind(int sockfd, const struct sockaddr *addr, socklen_t addrlen) {
    resolve_symbols();
    int rc = real_bind_fn(sockfd, addr, addrlen);
    if (rc == 0 && addr && addr->sa_family == AF_UNIX) {
        const struct sockaddr_un *un = (const struct sockaddr_un *)addr;
        if (strstr(un->sun_path, "speech.usock") != NULL) {
            g_speech_fd = sockfd;
        }
    }
    return rc;
}

ssize_t recvfrom(int sockfd, void *buf, size_t len, int flags,
                 struct sockaddr *src_addr, socklen_t *addrlen) {
    resolve_symbols();
    for (;;) {
        struct sockaddr_storage tmp_addr;
        socklen_t tmp_len = sizeof(tmp_addr);
        struct sockaddr *use_addr = src_addr ? src_addr : (struct sockaddr *)&tmp_addr;
        socklen_t *use_len = addrlen ? addrlen : &tmp_len;
        socklen_t orig_len = addrlen ? *addrlen : sizeof(tmp_addr);
        if (addrlen) *addrlen = orig_len;

        ssize_t n = real_recvfrom_fn(sockfd, buf, len, flags, use_addr, use_len);
        if (n <= 0) return n;

        if (check_is_speech_socket(sockfd)) {
            if (inspect_or_intercept_speech(sockfd, (const uint8_t *)buf, (size_t)n, use_addr, *use_len)) {
                int fl = fcntl(sockfd, F_GETFL, 0);
                if (fl >= 0 && (fl & O_NONBLOCK)) {
                    errno = EAGAIN;
                    return -1;
                }
                continue;
            }
        }
        return n;
    }
}

/* Valve 2: aivs::Instruction::build (dialog_id dedup + zero-leak suppression) */
int _ZN4aivs11Instruction5buildERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEERSt10shared_ptrIS0_E(
    const Cxx11String *json_str, void *out_shared_ptr) {
    resolve_symbols();
    if (!json_str || !json_str->ptr || json_str->len == 0) {
        return real_inst_build_fn ? real_inst_build_fn(json_str, out_shared_ptr) : 0;
    }

    const char *js = json_str->ptr;
    size_t jlen = json_str->len;

    char ns[64] = {0};
    char name[64] = {0};
    char dialog_id[64] = {0};
    json_extract_string(js, jlen, "namespace", ns, sizeof(ns));
    json_extract_string(js, jlen, "name", name, sizeof(name));
    json_extract_string(js, jlen, "dialog_id", dialog_id, sizeof(dialog_id));

    int mode = get_mode();

    if (strcmp(ns, "SpeechRecognizer") == 0 && strcmp(name, "RecognizeResult") == 0) {
        char text[512] = {0};
        json_extract_string(js, jlen, "text", text, sizeof(text));
        int is_final = json_field_is_true(js, jlen, "is_final");

        if (text[0]) {
            if (is_final) {
                pthread_mutex_lock(&g_lock);
                int is_dup = (dialog_id[0] != '\0' && strcmp(dialog_id, g_last_final_dialog_id) == 0);
                if (!is_dup) {
                    strncpy(g_last_final_dialog_id, dialog_id, sizeof(g_last_final_dialog_id) - 1);
                    g_turn_seq++;
                }
                pthread_mutex_unlock(&g_lock);

                if (!is_dup) {
                    int tfd = open(TEXT_DUMP_FILE, O_WRONLY | O_CREAT | O_TRUNC, 0644);
                    if (tfd >= 0) {
                        write(tfd, text, strlen(text));
                        write(tfd, "\n", 1);
                        close(tfd);
                    }
                    syslog(LOG_INFO, "[xiaoai_bridge] [ASR_FINAL] mode=%s dialog=%s text=%s",
                           mode_name(mode), dialog_id, text);

                    if (mode == MODE_LLM_TEXT) {
                        int should_bypass = 0;
                        pthread_mutex_lock(&g_lock);
                        should_bypass = match_llm_bypass_locked(text);
                        if (should_bypass) {
                            strncpy(g_bypassed_dialog_id, dialog_id, sizeof(g_bypassed_dialog_id) - 1);
                            if (strcmp(g_hijacked_dialog_id, dialog_id) == 0) {
                                g_hijacked_dialog_id[0] = '\0';
                            }
                        } else {
                            strncpy(g_hijacked_dialog_id, dialog_id, sizeof(g_hijacked_dialog_id) - 1);
                            if (strcmp(g_bypassed_dialog_id, dialog_id) == 0) {
                                g_bypassed_dialog_id[0] = '\0';
                            }
                        }
                        pthread_mutex_unlock(&g_lock);

                        if (should_bypass) {
                            syslog(LOG_INFO, "[xiaoai_bridge] [LLM_BYPASS] dialog=%s text=%s",
                                   dialog_id, text);
                            forward_to_nas("LLM_BYPASS", dialog_id, (const uint8_t *)text, strlen(text));
                        } else {
                            forward_to_nas("ASR_FINAL", dialog_id, (const uint8_t *)text, strlen(text));
                        }
                    } else {
                        int should_hijack = 0;
                        pthread_mutex_lock(&g_lock);
                        time_t now = time(NULL);
                        if (g_native_followup_until > 0 && now <= g_native_followup_until) {
                            should_hijack = 1;
                            g_native_followup_until = 0;
                        } else {
                            g_native_followup_until = 0;
                            should_hijack = match_native_hijack_locked(text);
                        }
                        if (should_hijack) {
                            strncpy(g_hijacked_dialog_id, dialog_id, sizeof(g_hijacked_dialog_id) - 1);
                        }
                        pthread_mutex_unlock(&g_lock);

                        if (should_hijack) {
                            syslog(LOG_INFO, "[xiaoai_bridge] [NATIVE_HIJACK] dialog=%s text=%s",
                                   dialog_id, text);
                            forward_to_nas("NATIVE_HIJACK", dialog_id, (const uint8_t *)text, strlen(text));
                        } else {
                            forward_to_nas("NATIVE_ASR", dialog_id, (const uint8_t *)text, strlen(text));
                        }
                    }
                }
            } else if (mode == MODE_LLM_TEXT) {
                if (dialog_id[0]) {
                    pthread_mutex_lock(&g_lock);
                    strncpy(g_hijacked_dialog_id, dialog_id, sizeof(g_hijacked_dialog_id) - 1);
                    pthread_mutex_unlock(&g_lock);
                }
                forward_to_nas("ASR_PARTIAL", dialog_id, (const uint8_t *)text, strlen(text));
            }
        } else if (mode == MODE_LLM_TEXT && dialog_id[0]) {
            /* Empty ASR RecognizeResult (silence/noise): still mark dialog hijacked so native "没听清" TTS is suppressed */
            pthread_mutex_lock(&g_lock);
            if (strcmp(g_bypassed_dialog_id, dialog_id) != 0) {
                strncpy(g_hijacked_dialog_id, dialog_id, sizeof(g_hijacked_dialog_id) - 1);
            }
            pthread_mutex_unlock(&g_lock);
        }
        return real_inst_build_fn ? real_inst_build_fn(json_str, out_shared_ptr) : 0;
    }

    if (mode == MODE_LLM_TEXT && dialog_id[0] != '\0' &&
        strcmp(ns, "SpeechRecognizer") == 0 && strcmp(name, "StopCapture") == 0) {
        pthread_mutex_lock(&g_lock);
        if (strcmp(g_bypassed_dialog_id, dialog_id) != 0) {
            strncpy(g_hijacked_dialog_id, dialog_id, sizeof(g_hijacked_dialog_id) - 1);
        }
        pthread_mutex_unlock(&g_lock);
    }

    int is_hijacked_dialog = 0;
    int is_bypassed_dialog = 0;
    if (dialog_id[0] != '\0') {
        pthread_mutex_lock(&g_lock);
        is_hijacked_dialog = (g_hijacked_dialog_id[0] != '\0' &&
                              strcmp(dialog_id, g_hijacked_dialog_id) == 0);
        is_bypassed_dialog = (g_bypassed_dialog_id[0] != '\0' &&
                              strcmp(dialog_id, g_bypassed_dialog_id) == 0);
        pthread_mutex_unlock(&g_lock);
    }

    if (is_bypassed_dialog) {
        if (strcmp(ns, "Dialog") == 0 && strcmp(name, "Finish") == 0) {
            pthread_mutex_lock(&g_lock);
            g_bypassed_dialog_id[0] = '\0';
            pthread_mutex_unlock(&g_lock);
        }
        return real_inst_build_fn ? real_inst_build_fn(json_str, out_shared_ptr) : 0;
    }

    /* Only suppress voice-originated hijacked dialogs; NEVER suppress Application.GenerateSpeak (mibrain text_to_speech) */
    if (is_hijacked_dialog) {
        if ((strcmp(ns, "SpeechRecognizer") == 0 && strcmp(name, "StopCapture") == 0) ||
            (strcmp(ns, "Nlp") == 0 && (strcmp(name, "StartAnswer") == 0 || strcmp(name, "FinishAnswer") == 0)) ||
            (strcmp(ns, "Dialog") == 0 && strcmp(name, "Finish") == 0)) {
            if (strcmp(ns, "Dialog") == 0 && strcmp(name, "Finish") == 0) {
                pthread_mutex_lock(&g_lock);
                g_hijacked_dialog_id[0] = '\0';
                pthread_mutex_unlock(&g_lock);
            }
            return real_inst_build_fn ? real_inst_build_fn(json_str, out_shared_ptr) : 0;
        }
        return 0;
    }

    return real_inst_build_fn ? real_inst_build_fn(json_str, out_shared_ptr) : 0;
}

/* Valve 3: Hotfix Xiaomi's ir_code_decode missing NUL-termination bug */
int ir_code_decode(char **out_buf, int *out_len, const char *b64_code, int hint_len) {
    resolve_symbols();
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

static const char *check_auth_and_strip(const char *raw) {
    char expected[128];
    read_trimmed_file(TOKEN_FILE, expected, sizeof(expected));
    if (!expected[0]) {
        const char *env = getenv("XIAOAI_BRIDGE_TOKEN");
        if (env && *env) strncpy(expected, env, sizeof(expected) - 1);
    }
    if (!expected[0]) {
        if (strncmp(raw, "TOK=", 4) == 0) {
            const char *sp = strchr(raw, ' ');
            return sp ? (sp + 1) : NULL;
        }
        return raw;
    }
    if (strncmp(raw, "TOK=", 4) != 0) return NULL;
    const char *sp = strchr(raw, ' ');
    if (!sp) return NULL;
    size_t tlen = (size_t)(sp - (raw + 4));
    if (tlen != strlen(expected) || memcmp(raw + 4, expected, tlen) != 0) return NULL;
    return sp + 1;
}

static void *control_thread_main(void *arg) {
    (void)arg;
    int cfd = socket(AF_INET, SOCK_DGRAM, 0);
    if (cfd < 0) return NULL;
    int opt = 1;
    setsockopt(cfd, SOL_SOCKET, SO_REUSEADDR, &opt, sizeof(opt));

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_ANY);
    addr.sin_port = htons(CTRL_UDP_PORT);
    resolve_symbols();
    if (real_bind_fn(cfd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        close(cfd);
        return NULL;
    }

    char raw[2560];
    struct sockaddr_in peer;
    for (;;) {
        socklen_t plen = sizeof(peer);
        ssize_t n = real_recvfrom_fn(cfd, raw, sizeof(raw) - 1, 0, (struct sockaddr *)&peer, &plen);
        if (n <= 0) continue;
        raw[n] = '\0';
        char *nl = strpbrk(raw, "\r\n");
        if (nl) *nl = '\0';

        char reply_buf[2560];
        const char *reply = "ERR unknown\n";
        int deferred_reply = 0;

        /* Allow read-only LAN discovery probe with or without TOK= header */
        const char *probe_raw = raw;
        if (strncmp(probe_raw, "TOK=", 4) == 0) {
            const char *sp = strchr(probe_raw, ' ');
            if (sp) probe_raw = sp + 1;
        }
        if (strcmp(probe_raw, "XIAOAI_DISCOVER") == 0 || strncmp(probe_raw, "XIAOAI_DISCOVER ", 16) == 0) {
            const char *nonce = (strncmp(probe_raw, "XIAOAI_DISCOVER ", 16) == 0) ? (probe_raw + 16) : "-";
            char safe_nonce[48] = {0};
            size_t ni = 0;
            for (const char *p = nonce; *p && ni + 1 < sizeof(safe_nonce); p++) {
                if (isalnum((unsigned char)*p) || *p == '-' || *p == '_') safe_nonce[ni++] = *p;
            }
            if (!safe_nonce[0]) strcpy(safe_nonce, "-");
            char nas_buf[64];
            read_current_nas(nas_buf, sizeof(nas_buf));
            char dev_name[128];
            read_encoded_device_name(dev_name, sizeof(dev_name));
            snprintf(reply_buf, sizeof(reply_buf),
                     "OK discover proto=1 model=%s rom=%s mac=%s name=%s mode=%s auth=%d ctrl=%d nas=%s nonce=%s\n",
                     g_hw_model, g_hw_rom, g_hw_mac, dev_name, mode_name(get_mode()),
                     is_token_required(), CTRL_UDP_PORT, nas_buf[0] ? nas_buf : "unset", safe_nonce);
            if (real_sendto_fn) {
                real_sendto_fn(cfd, reply_buf, strlen(reply_buf), 0, (const struct sockaddr *)&peer, plen);
            }
            continue;
        }

        const char *cmd = check_auth_and_strip(raw);

        if (!cmd) {
            reply = "ERR unauthorized\n";
        } else if (strcmp(cmd, "CONNECT") == 0 || strncmp(cmd, "CONNECT ", 8) == 0) {
            int hub_port = HUB_DEFAULT_PORT;
            if (strncmp(cmd, "CONNECT ", 8) == 0) {
                int parsed = atoi(cmd + 8);
                if (parsed > 0 && parsed <= 65535) hub_port = parsed;
            }
            char sender_ip[INET_ADDRSTRLEN] = {0};
            if (inet_ntop(AF_INET, &peer.sin_addr, sender_ip, sizeof(sender_ip)) && sender_ip[0]) {
                char target[64];
                int tlen = snprintf(target, sizeof(target), "%s:%d", sender_ip, hub_port);
                int nfd = open(NAS_FILE, O_WRONLY | O_CREAT | O_TRUNC, 0644);
                if (nfd >= 0 && tlen > 0) {
                    write(nfd, target, (size_t)tlen);
                    write(nfd, "\n", 1);
                    close(nfd);
                }
                syslog(LOG_INFO, "[xiaoai_bridge] connected to hub %s", target);
                char dev_name[128];
                read_encoded_device_name(dev_name, sizeof(dev_name));
                snprintf(reply_buf, sizeof(reply_buf),
                         "OK connected nas=%s model=%s rom=%s mac=%s name=%s mode=%s\n",
                         target, g_hw_model, g_hw_rom, g_hw_mac, dev_name, mode_name(get_mode()));
                reply = reply_buf;
            } else {
                reply = "ERR invalid_peer\n";
            }
        } else if (strcmp(cmd, "DISCONNECT") == 0) {
            unlink(NAS_FILE);
            pthread_mutex_lock(&g_lock);
            g_hijack_rule_count = 0;
            g_bypass_rule_count = 0;
            g_hijacked_dialog_id[0] = '\0';
            g_bypassed_dialog_id[0] = '\0';
            g_native_followup_until = 0;
            save_hijack_rules_locked();
            save_bypass_rules_locked();
            pthread_mutex_unlock(&g_lock);
            set_mode("native");
            reply = "OK disconnected\n";
        } else if (strcmp(cmd, "MODE llm") == 0 || strcmp(cmd, "MODE llm_text") == 0) {
            set_mode("llm");
            reply = "OK mode=llm\n";
        } else if (strcmp(cmd, "MODE llm_audio") == 0) {
            set_mode("llm_audio");
            reply = "OK mode=llm_audio\n";
        } else if (strcmp(cmd, "MODE native") == 0) {
            pthread_mutex_lock(&g_lock);
            finish_llm_turn_locked(1, 0);
            g_native_followup_until = 0;
            g_hijacked_dialog_id[0] = '\0';
            g_bypassed_dialog_id[0] = '\0';
            pthread_mutex_unlock(&g_lock);
            set_mode("native");
            reply = "OK mode=native\n";
        } else if (strcmp(cmd, "STATUS") == 0) {
            char nas_buf[64];
            read_current_nas(nas_buf, sizeof(nas_buf));
            const char *nas_str = nas_buf[0] ? nas_buf : "unset";
            char dev_name[128];
            read_encoded_device_name(dev_name, sizeof(dev_name));
            pthread_mutex_lock(&g_lock);
            int hcnt = g_hijack_rule_count;
            int bcnt = g_bypass_rule_count;
            pthread_mutex_unlock(&g_lock);
            int ota_on = (access(OTA_HOOK_FILE, X_OK) == 0) ? 1 : 0;
            snprintf(reply_buf, sizeof(reply_buf),
                     "OK mode=%s speech_fd=%d codec=%s turn=%u hijack=%d bypass=%d ota_hook=%d mac=%s model=%s rom=%s name=%s nas=%s\n",
                     mode_name(get_mode()), g_speech_fd, g_speech_codec, g_turn_seq, hcnt, bcnt, ota_on,
                     g_hw_mac, g_hw_model, g_hw_rom, dev_name, nas_str);
            reply = reply_buf;
        } else if (strcmp(cmd, "OTA_HOOK_DISABLE") == 0) {
            unlink(OTA_HOOK_FILE);
            syslog(LOG_INFO, "[xiaoai_bridge] ota_hook disabled");
            reply = "OK ota_hook=0\n";
        } else if (strncmp(cmd, "OTA_HOOK_ENABLE ", 16) == 0) {
            const char *arg = cmd + 16;
            while (*arg == ' ') arg++;
            char url_buf[256] = {0};
            char tok_buf[256] = {0};
            const char *sp = strchr(arg, ' ');
            size_t ulen = sp ? (size_t)(sp - arg) : strlen(arg);
            if (ulen >= sizeof(url_buf)) ulen = sizeof(url_buf) - 1;
            memcpy(url_buf, arg, ulen);
            url_buf[ulen] = '\0';
            if (sp) {
                while (*sp == ' ') sp++;
                strncpy(tok_buf, sp, sizeof(tok_buf) - 1);
            }
            if (strncmp(url_buf, "http://", 7) != 0 && strncmp(url_buf, "https://", 8) != 0) {
                reply = "ERR invalid_ota_url\n";
            } else {
                char out[256];
                int rc;
                if (tok_buf[0]) {
                    char *argv[] = {"/data/init.sh", "ota-hook", "enable", url_buf, tok_buf, NULL};
                    rc = run_execv_capture(argv, out, sizeof(out));
                } else {
                    char *argv[] = {"/data/init.sh", "ota-hook", "enable", url_buf, NULL};
                    rc = run_execv_capture(argv, out, sizeof(out));
                }
                if (rc == 0 && access(OTA_HOOK_FILE, X_OK) == 0) {
                    syslog(LOG_INFO, "[xiaoai_bridge] ota_hook enabled hub=%s", url_buf);
                    reply = "OK ota_hook=1\n";
                } else {
                    reply = "ERR ota_hook_enable_failed\n";
                }
            }
        } else if (strcmp(cmd, "HIJACK_CLEAR") == 0) {
            pthread_mutex_lock(&g_lock);
            g_hijack_rule_count = 0;
            g_native_followup_until = 0;
            save_hijack_rules_locked();
            pthread_mutex_unlock(&g_lock);
            reply = "OK hijack_cleared\n";
        } else if (strncmp(cmd, "HIJACK_ADD ", 11) == 0) {
            const char *p = cmd + 11;
            pthread_mutex_lock(&g_lock);
            while (*p) {
                const char *sep = strchr(p, '\t');
                size_t len = sep ? (size_t)(sep - p) : strlen(p);
                add_hijack_rule_locked(p, len);
                if (!sep) break;
                p = sep + 1;
            }
            save_hijack_rules_locked();
            int hcnt = g_hijack_rule_count;
            pthread_mutex_unlock(&g_lock);
            snprintf(reply_buf, sizeof(reply_buf), "OK hijack_count=%d\n", hcnt);
            reply = reply_buf;
        } else if (strcmp(cmd, "HIJACK_LIST") == 0) {
            pthread_mutex_lock(&g_lock);
            int off = snprintf(reply_buf, sizeof(reply_buf), "OK %d", g_hijack_rule_count);
            if (off < 0) off = 0;
            if (off >= (int)sizeof(reply_buf) - 2) off = (int)sizeof(reply_buf) - 2;
            for (int i = 0; i < g_hijack_rule_count; i++) {
                int rem = (int)sizeof(reply_buf) - off - 2;
                if (rem <= 1) break;
                int wrote = snprintf(reply_buf + off, (size_t)rem + 1, "%c%s",
                                     i == 0 ? ' ' : '\t', g_hijack_rules[i]);
                if (wrote <= 0 || wrote >= rem) {
                    reply_buf[off] = '\0';
                    break;
                }
                off += wrote;
            }
            reply_buf[off++] = '\n';
            reply_buf[off] = '\0';
            pthread_mutex_unlock(&g_lock);
            reply = reply_buf;
        } else if (strncmp(cmd, "HIJACK_TEST ", 12) == 0) {
            pthread_mutex_lock(&g_lock);
            int matched = match_native_hijack_locked(cmd + 12);
            pthread_mutex_unlock(&g_lock);
            snprintf(reply_buf, sizeof(reply_buf), "OK match=%d\n", matched);
            reply = reply_buf;
        } else if (strcmp(cmd, "BYPASS_CLEAR") == 0) {
            pthread_mutex_lock(&g_lock);
            g_bypass_rule_count = 0;
            g_bypassed_dialog_id[0] = '\0';
            save_bypass_rules_locked();
            pthread_mutex_unlock(&g_lock);
            reply = "OK bypass_cleared\n";
        } else if (strncmp(cmd, "BYPASS_ADD ", 11) == 0) {
            const char *p = cmd + 11;
            pthread_mutex_lock(&g_lock);
            while (*p) {
                const char *sep = strchr(p, '\t');
                size_t len = sep ? (size_t)(sep - p) : strlen(p);
                add_bypass_rule_locked(p, len);
                if (!sep) break;
                p = sep + 1;
            }
            save_bypass_rules_locked();
            int bcnt = g_bypass_rule_count;
            pthread_mutex_unlock(&g_lock);
            snprintf(reply_buf, sizeof(reply_buf), "OK bypass_count=%d\n", bcnt);
            reply = reply_buf;
        } else if (strcmp(cmd, "BYPASS_LIST") == 0) {
            pthread_mutex_lock(&g_lock);
            int off = snprintf(reply_buf, sizeof(reply_buf), "OK %d", g_bypass_rule_count);
            if (off < 0) off = 0;
            if (off >= (int)sizeof(reply_buf) - 2) off = (int)sizeof(reply_buf) - 2;
            for (int i = 0; i < g_bypass_rule_count; i++) {
                int rem = (int)sizeof(reply_buf) - off - 2;
                if (rem <= 1) break;
                int wrote = snprintf(reply_buf + off, (size_t)rem + 1, "%c%s",
                                     i == 0 ? ' ' : '\t', g_bypass_rules[i]);
                if (wrote <= 0 || wrote >= rem) {
                    reply_buf[off] = '\0';
                    break;
                }
                off += wrote;
            }
            reply_buf[off++] = '\n';
            reply_buf[off] = '\0';
            pthread_mutex_unlock(&g_lock);
            reply = reply_buf;
        } else if (strncmp(cmd, "BYPASS_TEST ", 12) == 0) {
            pthread_mutex_lock(&g_lock);
            int matched = match_llm_bypass_locked(cmd + 12);
            pthread_mutex_unlock(&g_lock);
            snprintf(reply_buf, sizeof(reply_buf), "OK match=%d\n", matched);
            reply = reply_buf;
        } else if (strcmp(cmd, "PLAY_STATUS") == 0) {
            char st_out[768];
            char *argv[] = {"ubus", "-t", "2", "-S", "call", "mediaplayer", "player_get_play_status", NULL};
            if (run_execv_capture(argv, st_out, sizeof(st_out)) == 0 && st_out[0]) {
                char *lf = strpbrk(st_out, "\r\n");
                if (lf) *lf = '\0';
                snprintf(reply_buf, sizeof(reply_buf), "OK %s\n", st_out);
                reply = reply_buf;
            } else {
                reply = "ERR play_status\n";
            }
        } else if (strncmp(cmd, "NAS ", 4) == 0) {
            int nfd = open(NAS_FILE, O_WRONLY | O_CREAT | O_TRUNC, 0644);
            if (nfd >= 0) {
                write(nfd, cmd + 4, strlen(cmd + 4));
                close(nfd);
            }
            reply = "OK nas_updated\n";
        } else if (strncmp(cmd, "TTS_SYNC ", 9) == 0) {
            TtsSyncTask *task = (TtsSyncTask *)calloc(1, sizeof(TtsSyncTask));
            if (task) {
                task->cfd = cfd;
                task->peer = peer;
                task->plen = plen;
                strncpy(task->text, cmd + 9, sizeof(task->text) - 1);
                pthread_t tid;
                pthread_attr_t attr;
                pthread_attr_init(&attr);
                pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
                if (pthread_create(&tid, &attr, tts_sync_worker, task) == 0) {
                    deferred_reply = 1;
                } else {
                    free(task);
                    reply = "ERR tts_thread\n";
                }
                pthread_attr_destroy(&attr);
            } else {
                reply = "ERR oom\n";
            }
        } else if (strncmp(cmd, "TTS ", 4) == 0) {
            exec_tts_async(cmd + 4);
            reply = "OK tts\n";
        } else if (strncmp(cmd, "PLAY ", 5) == 0) {
            exec_play_url(cmd + 5);
            reply = "OK play\n";
        } else if (strncmp(cmd, "MEDIA ", 6) == 0) {
            reply = (exec_media_op(cmd + 6) == 0) ? "OK media\n" : "ERR invalid_media_op\n";
        } else if (strncmp(cmd, "VOL ", 4) == 0) {
            exec_volume(atoi(cmd + 4));
            reply = "OK vol\n";
        } else if (strncmp(cmd, "DUCK ", 5) == 0) {
            exec_duck(atoi(cmd + 5));
            reply = "OK duck\n";
        } else if (strcmp(cmd, "UNDUCK") == 0) {
            exec_unduck();
            reply = "OK unduck\n";
        } else if (strncmp(cmd, "LED ", 4) == 0) {
            reply = (exec_led(1, atoi(cmd + 4)) == 0) ? "OK led\n" : "ERR invalid_led\n";
        } else if (strncmp(cmd, "SHUT_LED ", 9) == 0) {
            reply = (exec_led(0, atoi(cmd + 9)) == 0) ? "OK shut_led\n" : "ERR invalid_led\n";
        } else if (strcmp(cmd, "ABORT") == 0) {
            exec_abort_output();
            reply = "OK abort\n";
        } else if (strncmp(cmd, "IR ", 3) == 0) {
            reply = (exec_ir_play(cmd + 3) == 0) ? "OK ir\n" : "ERR invalid_ir_csv\n";
        } else if (strncmp(cmd, "IR_LEARN ", 9) == 0) {
            reply = (exec_ir_learn_start(cmd + 9) == 0) ? "OK learn_started\n" : "ERR ir_learn\n";
        } else if (strncmp(cmd, "IR_STOP ", 8) == 0) {
            exec_ir_learn_stop(cmd + 8);
            reply = "OK learn_stopped\n";
        } else if (strncmp(cmd, "IR_READ ", 8) == 0) {
            char csv[2048];
            int st = exec_ir_learn_read(cmd + 8, csv, sizeof(csv));
            if (st == 1) {
                snprintf(reply_buf, sizeof(reply_buf), "OK code=%s\n", csv);
                reply = reply_buf;
            } else if (st == 0) {
                reply = "OK waiting\n";
            } else {
                reply = "ERR ir_timeout\n";
            }
        } else if (strcmp(cmd, "IR_LAST") == 0) {
            char csv[2048];
            if (read_ir_csv_file("/tmp/ir-agent/ir_play0", csv, sizeof(csv))) {
                snprintf(reply_buf, sizeof(reply_buf), "OK code=%s\n", csv);
                reply = reply_buf;
            } else {
                reply = "ERR no_last_ir\n";
            }
        } else if (strcmp(cmd, "STOP_CAPTURE") == 0) {
            pthread_mutex_lock(&g_lock);
            send_mipns_downward(DOWN_STOP_CAPTURE, g_dialog_id, 0, NULL, 0);
            pthread_mutex_unlock(&g_lock);
            reply = "OK stop_capture\n";
        } else if (strcmp(cmd, "FINISH_DIALOG") == 0) {
            pthread_mutex_lock(&g_lock);
            finish_llm_turn_locked(1, 0);
            g_native_followup_until = 0;
            pthread_mutex_unlock(&g_lock);
            reply = "OK finish_dialog\n";
        } else if (strcmp(cmd, "CONTINUE_DIALOG") == 0) {
            trigger_followup_capture(15);
            reply = "OK continue_dialog\n";
        } else if (strncmp(cmd, "CONTINUE_DIALOG ", 16) == 0) {
            trigger_followup_capture(atoi(cmd + 16));
            reply = "OK continue_dialog\n";
        }

        if (!deferred_reply && real_sendto_fn) {
            real_sendto_fn(cfd, reply, strlen(reply), 0, (const struct sockaddr *)&peer, plen);
        }
    }
    return NULL;
}

static void broadcast_announce_once(int bfd) {
    resolve_symbols();
    if (!real_sendto_fn) return;
    char dev_name[128];
    read_encoded_device_name(dev_name, sizeof(dev_name));
    char pkt[512];
    int len = snprintf(pkt, sizeof(pkt),
                       "XIAOAI2 ANNOUNCE - 0 pcm16\nproto=1 model=%s rom=%s mac=%s name=%s mode=%s auth=%d ctrl=%d",
                       g_hw_model, g_hw_rom, g_hw_mac, dev_name, mode_name(get_mode()),
                       is_token_required(), CTRL_UDP_PORT);
    if (len <= 0) return;

    struct ifaddrs *ifap = NULL;
    if (getifaddrs(&ifap) == 0 && ifap) {
        for (struct ifaddrs *ifa = ifap; ifa; ifa = ifa->ifa_next) {
            if (!ifa->ifa_addr || ifa->ifa_addr->sa_family != AF_INET) continue;
            if ((ifa->ifa_flags & IFF_LOOPBACK) || !(ifa->ifa_flags & IFF_UP)) continue;
            if ((ifa->ifa_flags & IFF_BROADCAST) && ifa->ifa_broadaddr &&
                ifa->ifa_broadaddr->sa_family == AF_INET) {
                struct sockaddr_in dst = *(struct sockaddr_in *)ifa->ifa_broadaddr;
                dst.sin_port = htons(HUB_DEFAULT_PORT);
                real_sendto_fn(bfd, pkt, (size_t)len, 0, (const struct sockaddr *)&dst, sizeof(dst));
            }
        }
        freeifaddrs(ifap);
    }

    struct sockaddr_in global_bcast;
    memset(&global_bcast, 0, sizeof(global_bcast));
    global_bcast.sin_family = AF_INET;
    global_bcast.sin_port = htons(HUB_DEFAULT_PORT);
    global_bcast.sin_addr.s_addr = htonl(INADDR_BROADCAST);
    real_sendto_fn(bfd, pkt, (size_t)len, 0, (const struct sockaddr *)&global_bcast, sizeof(global_bcast));
}

static void *announce_beacon_main(void *arg) {
    (void)arg;
    int bfd = socket(AF_INET, SOCK_DGRAM, 0);
    if (bfd < 0) return NULL;
    int opt = 1;
    setsockopt(bfd, SOL_SOCKET, SO_BROADCAST, &opt, sizeof(opt));

    const int delays[] = {2, 5, 10, 45};
    int step = 0;
    for (;;) {
        int wait_s = delays[step < 3 ? step : 3];
        if (step < 3) step++;
        sleep((unsigned int)wait_s);

        char nas_buf[64];
        read_current_nas(nas_buf, sizeof(nas_buf));
        /* Only announce when unbound; once Hub connects, zero background LAN broadcast */
        if (!nas_buf[0]) {
            broadcast_announce_once(bfd);
        }
    }
    return NULL;
}

__attribute__((constructor))
static void xiaoai_bridge_init(void) {
    /* Only initialize inside mico_aivs_lab; never hijack child utilities like ubus/miplayer */
    char comm[64] = {0};
    read_trimmed_file("/proc/self/comm", comm, sizeof(comm));
    if (comm[0] && strstr(comm, "mico_aivs") == NULL) {
        return;
    }
    openlog("xiaoai_bridge", LOG_PID | LOG_NDELAY, LOG_DAEMON);
    resolve_symbols();
    init_reflection_once();
    init_device_identity();
    if (access(MODE_FILE, F_OK) != 0) {
        set_mode("native");
    }
    pthread_mutex_lock(&g_lock);
    load_hijack_rules_locked();
    load_bypass_rules_locked();
    pthread_mutex_unlock(&g_lock);
    pthread_t tid, btid;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    pthread_create(&tid, &attr, control_thread_main, NULL);
    pthread_create(&btid, &attr, announce_beacon_main, NULL);
    pthread_attr_destroy(&attr);
}
