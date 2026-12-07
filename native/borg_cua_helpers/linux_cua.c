/* borg-cua-linux entry point: serve NDJSON computer-use requests on
 * stdin/stdout until stdin closes, then tear down the private display. */
#include <signal.h>
#include <unistd.h>

#include "cua_helper.h"

#ifdef CUA_HAVE_DBUS
#include <dbus/dbus.h>
#endif

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    cua_helper *h = cua_helper_new(NULL);
    int status = cua_serve(h, STDIN_FILENO, STDOUT_FILENO);
    cua_helper_free(h);
#ifdef CUA_HAVE_DBUS
    dbus_shutdown();
#endif
    return status;
}
