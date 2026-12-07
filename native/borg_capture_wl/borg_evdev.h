/* borg-evdev: zero-grab evdev hold-button and wheel reader for `borg capture`.
 * Devices are opened O_RDONLY|O_NONBLOCK and are never grabbed (no EVIOCGRAB),
 * so the compositor keeps receiving every button and wheel event. */
#ifndef BORG_EVDEV_H
#define BORG_EVDEV_H

#include <stdbool.h>

#define BORG_BTN_SIDE 0x113  /* back */
#define BORG_BTN_EXTRA 0x114 /* forward */
#define BORG_REL_WHEEL 8

enum { BORG_EVDEV_SIDE = 1, BORG_EVDEV_EXTRA = 2, BORG_EVDEV_WHEEL = 4 };

#define BORG_EVDEV_MAX 64

typedef struct {
    int fd;          /* -1 when open failed */
    int open_errno;  /* errno of the failed open, else 0 */
    unsigned caps;   /* BORG_EVDEV_* bits */
    char node[32];   /* "event3" */
} borg_evdev_dev;

typedef struct {
    borg_evdev_dev dev[BORG_EVDEV_MAX];
    int n;
} borg_evdev;

/* Test bit `bit` of a sysfs capability mask (space-separated MSB-first hex
 * words of `unsigned long` width). */
bool borg_evdev_bitmask_has_bit(const char *mask, unsigned bit);

/* Capability bits of `<sysfs_root>/<node>/device/capabilities/{key,rel}`. */
unsigned borg_evdev_probe(const char *sysfs_root, const char *node);

/* Discover every hold/wheel device under `sysfs_root` (normally
 * "/sys/class/input") and open it from `dev_root` ("/dev/input").
 * Pending wheel events are drained. Returns the number of opened devices. */
int borg_evdev_open(borg_evdev *ev, const char *sysfs_root, const char *dev_root);

/* True when `code` (BORG_BTN_EXTRA/SIDE) is down on any open device (EVIOCGKEY). */
bool borg_evdev_pressed(const borg_evdev *ev, unsigned code);

/* Read queued wheel events; returns the summed selection delta
 * (wheel up => -1 previous, wheel down => +1 next). */
int borg_evdev_read_wheel(borg_evdev *ev);

void borg_evdev_close(borg_evdev *ev);

#endif
