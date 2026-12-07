/* borg-evdev helper; see borg_evdev.h. Contract: tui_capture_contract.md §7.5. */
#define _GNU_SOURCE
#include "borg_evdev.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

bool borg_evdev_bitmask_has_bit(const char *mask, unsigned bit) {
    const unsigned word_bits = sizeof(unsigned long) * 8;
    unsigned long words[64];
    int n = 0;
    for (const char *p = mask; *p && n < 64;) {
        char *end;
        unsigned long w = strtoul(p, &end, 16);
        if (end == p) {
            p++;
            continue;
        }
        words[n++] = w;
        p = end;
    }
    unsigned from_lsb = bit / word_bits;
    if ((int)from_lsb >= n) return false;
    return (words[n - 1 - from_lsb] >> (bit % word_bits)) & 1UL;
}

static bool read_small(const char *path, char *buf, size_t cap) {
    FILE *f = fopen(path, "r");
    if (!f) return false;
    size_t n = fread(buf, 1, cap - 1, f);
    fclose(f);
    buf[n] = 0;
    return true;
}

unsigned borg_evdev_probe(const char *sysfs_root, const char *node) {
    char path[512], buf[1024];
    unsigned caps = 0;
    snprintf(path, sizeof path, "%s/%s/device/capabilities/key", sysfs_root, node);
    if (read_small(path, buf, sizeof buf)) {
        if (borg_evdev_bitmask_has_bit(buf, BORG_BTN_SIDE)) caps |= BORG_EVDEV_SIDE;
        if (borg_evdev_bitmask_has_bit(buf, BORG_BTN_EXTRA)) caps |= BORG_EVDEV_EXTRA;
    }
    snprintf(path, sizeof path, "%s/%s/device/capabilities/rel", sysfs_root, node);
    if (read_small(path, buf, sizeof buf) && borg_evdev_bitmask_has_bit(buf, BORG_REL_WHEEL))
        caps |= BORG_EVDEV_WHEEL;
    return caps;
}

int borg_evdev_open(borg_evdev *ev, const char *sysfs_root, const char *dev_root) {
    ev->n = 0;
    int opened = 0;
    DIR *d = opendir(sysfs_root);
    if (!d) return 0;
    for (struct dirent *e; (e = readdir(d)) && ev->n < BORG_EVDEV_MAX;) {
        if (strncmp(e->d_name, "event", 5) != 0 || strlen(e->d_name) >= sizeof ev->dev[0].node) continue;
        unsigned caps = borg_evdev_probe(sysfs_root, e->d_name);
        if (!caps) continue;
        borg_evdev_dev *dv = &ev->dev[ev->n++];
        char path[512];
        memcpy(dv->node, e->d_name, strlen(e->d_name) + 1); /* length checked above */
        snprintf(path, sizeof path, "%s/%s", dev_root, e->d_name);
        dv->caps = caps;
        dv->fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC); /* never EVIOCGRAB */
        dv->open_errno = dv->fd < 0 ? errno : 0;
        opened += dv->fd >= 0;
    }
    closedir(d);
    borg_evdev_read_wheel(ev); /* drop scrolls queued before we started */
    return opened;
}

bool borg_evdev_pressed(const borg_evdev *ev, unsigned code) {
    for (int i = 0; i < ev->n; i++) {
        unsigned char keys[96] = {0}; /* (KEY_MAX + 8) / 8 */
        if (ev->dev[i].fd < 0 || !(ev->dev[i].caps & (BORG_EVDEV_SIDE | BORG_EVDEV_EXTRA))) continue;
        if (ioctl(ev->dev[i].fd, EVIOCGKEY(sizeof keys), keys) >= 0 && (keys[code / 8] >> (code % 8)) & 1)
            return true;
    }
    return false;
}

int borg_evdev_read_wheel(borg_evdev *ev) {
    int delta = 0;
    for (int i = 0; i < ev->n; i++) {
        if (ev->dev[i].fd < 0 || !(ev->dev[i].caps & BORG_EVDEV_WHEEL)) continue;
        struct input_event buf[32];
        ssize_t n;
        while ((n = read(ev->dev[i].fd, buf, sizeof buf)) > 0) {
            for (size_t k = 0; k < (size_t)n / sizeof buf[0]; k++)
                if (buf[k].type == EV_REL && buf[k].code == REL_WHEEL && buf[k].value != 0)
                    delta += buf[k].value > 0 ? -1 : 1;
            if ((size_t)n < sizeof buf) break;
        }
    }
    return delta;
}

void borg_evdev_close(borg_evdev *ev) {
    for (int i = 0; i < ev->n; i++)
        if (ev->dev[i].fd >= 0) close(ev->dev[i].fd);
    ev->n = 0;
}

#ifndef BORG_EVDEV_NO_MAIN
#include <grp.h>
#include <signal.h>

static void json_str(const char *s) {
    putchar('"');
    for (; *s; s++) {
        unsigned char c = (unsigned char)*s;
        if (c == '"' || c == '\\') printf("\\%c", c);
        else if (c < 0x20) printf("\\u%04x", c);
        else putchar(c);
    }
    putchar('"');
}

static int doctor(void) {
    borg_evdev ev;
    borg_evdev_open(&ev, "/sys/class/input", "/dev/input");
    int hold = 0, wheel = 0, denied = 0;
    printf("{\"devices\":[");
    for (int i = 0; i < ev.n; i++) {
        borg_evdev_dev *dv = &ev.dev[i];
        char path[512], name[256] = "";
        snprintf(path, sizeof path, "/sys/class/input/%s/device/name", dv->node);
        read_small(path, name, sizeof name);
        name[strcspn(name, "\n")] = 0;
        printf("%s{\"node\":\"/dev/input/%s\",\"name\":", i ? "," : "", dv->node);
        json_str(name);
        printf(",\"extra\":%s,\"side\":%s,\"wheel\":%s,\"readable\":%s", dv->caps & BORG_EVDEV_EXTRA ? "true" : "false",
               dv->caps & BORG_EVDEV_SIDE ? "true" : "false", dv->caps & BORG_EVDEV_WHEEL ? "true" : "false",
               dv->fd >= 0 ? "true" : "false");
        if (dv->fd < 0) {
            printf(",\"error\":");
            json_str(strerror(dv->open_errno));
            denied += dv->open_errno == EACCES || dv->open_errno == EPERM;
        } else {
            hold += (dv->caps & (BORG_EVDEV_EXTRA | BORG_EVDEV_SIDE)) != 0;
            wheel += (dv->caps & BORG_EVDEV_WHEEL) != 0;
        }
        printf("}");
    }
    bool in_input = false;
    struct group *g = getgrnam("input");
    gid_t groups[256];
    int ng = getgroups(256, groups);
    for (int i = 0; g && i < ng; i++) in_input |= groups[i] == g->gr_gid;
    bool ok = hold > 0 && denied == 0;
    printf("],\"hold_devices\":%d,\"wheel_devices\":%d,\"permission_denied\":%d,\"input_group\":%s,\"grab\":false,\"ok\":%s",
           hold, wheel, denied, in_input ? "true" : "false", ok ? "true" : "false");
    if (denied)
        printf(",\"hint\":\"add the user to the 'input' group or install a udev uaccess rule for mouse event devices\"");
    else if (!ev.n)
        printf(",\"hint\":\"no device reports BTN_EXTRA/BTN_SIDE or REL_WHEEL\"");
    printf("}\n");
    borg_evdev_close(&ev);
    return ok ? 0 : 1;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--doctor") == 0) return doctor();
    if (argc > 1) {
        fprintf(stderr, "usage: borg-evdev [--doctor]\n");
        return 2;
    }
    signal(SIGPIPE, SIG_IGN);
    borg_evdev ev;
    borg_evdev_open(&ev, "/sys/class/input", "/dev/input");
    static const struct { unsigned code; const char *name; } btns[] = {{BORG_BTN_EXTRA, "extra"}, {BORG_BTN_SIDE, "side"}};
    int last[2] = {-1, -1};
    for (;;) {
        for (int b = 0; b < 2; b++) {
            int down = borg_evdev_pressed(&ev, btns[b].code);
            if (down != last[b]) printf("{\"btn\":\"%s\",\"down\":%s}\n", btns[b].name, down ? "true" : "false");
            last[b] = down;
        }
        for (int d = borg_evdev_read_wheel(&ev); d != 0; d += d > 0 ? -1 : 1) printf("{\"wheel\":%d}\n", d > 0 ? 1 : -1);
        if (fflush(stdout) != 0) break;
        struct pollfd p = {STDIN_FILENO, POLLIN, 0};
        if (poll(&p, 1, 10) > 0) {
            char sink[256];
            ssize_t n = read(STDIN_FILENO, sink, sizeof sink);
            if (n == 0 || (n < 0 && errno != EINTR && errno != EAGAIN)) break; /* stdin EOF: exit */
        }
    }
    borg_evdev_close(&ev);
    return 0;
}
#endif
