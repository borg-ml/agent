/* Interop helper for tests/pairing.test.ts: drives native/borg_push's pairing codec.
 *   pair_vector encode       -> URIs of the fixed "full" and "minimal" vectors, one per line
 *   pair_vector decode URI   -> rc, then the decoded fields one per line (hex / decimal / text) */
#include "borg_push.h"

#include <inttypes.h>
#include <stdio.h>
#include <string.h>

static void fill(BorgPairInfo *p, int full) {
    memset(p, 0, sizeof *p);
    p->version = BORG_PAIR_VERSION;
    p->suite = full ? BORG_PUSH_SUITE_HIGH : BORG_PUSH_SUITE_STANDARD;
    for (int i = 0; i < 16; i++) p->host_id[i] = (uint8_t)i;
    for (int i = 0; i < 32; i++) p->root_pubkey_sha256[i] = (uint8_t)(0x20 + i);
    for (int i = 0; i < 32; i++) p->psk[i] = (uint8_t)(0x40 + i);
    p->expires_ms = 1790000000123ull;
    if (!full) return;
    strcpy(p->relay_url, "https://relay.borg.example/v2");
    strcpy(p->lan_hint, "192.168.1.42:7443");
    strcpy(p->tailscale_hint, "[fd7a:115c:a1e0::1]:7443");
    strcpy(p->host_label, "Ana\xe2\x80\x99s MacBook \xf0\x9f\x92\xbb");
}

static void hex(const uint8_t *b, size_t n) {
    for (size_t i = 0; i < n; i++) printf("%02x", b[i]);
    printf("\n");
}

int main(int argc, char **argv) {
    char uri[BORG_PAIR_URI_MAX_LEN + 1];
    size_t n = 0;
    BorgPairInfo p;
    if (argc == 2 && strcmp(argv[1], "encode") == 0) {
        for (int full = 1; full >= 0; full--) {
            fill(&p, full);
            if (borg_pair_encode_uri(&p, uri, sizeof uri, &n) != BORG_PUSH_OK) return 1;
            printf("%s\n", uri);
        }
        return 0;
    }
    if (argc == 3 && strcmp(argv[1], "decode") == 0) {
        int rc = borg_pair_decode_uri(argv[2], strlen(argv[2]), &p);
        printf("%d\n", rc);
        if (rc != BORG_PUSH_OK) return 0;
        printf("%u\n%u\n", p.version, p.suite);
        hex(p.host_id, 16);
        hex(p.root_pubkey_sha256, 32);
        hex(p.psk, 32);
        printf("%" PRIu64 "\n%s\n%s\n%s\n%s\n", p.expires_ms, p.relay_url, p.lan_hint, p.tailscale_hint, p.host_label);
        return 0;
    }
    fprintf(stderr, "usage: pair_vector encode | decode URI\n");
    return 2;
}
