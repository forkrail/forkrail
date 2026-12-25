// GNU make 4.3 starts every command with posix_spawn and POSIX_SPAWN_RESETIDS, which sets the
// process's user and group to the ones it has already. Lambda refuses those calls whatever they
// ask, so make could start nothing: `make: printf: Operation not permitted`. Preloaded into make
// alone (its script in layers.py), this leaves the flag out.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <spawn.h>
#include <stdlib.h>

// make's own commands start without it.
__attribute__((constructor)) static void once(void) { unsetenv("LD_PRELOAD"); }

int posix_spawnattr_setflags(posix_spawnattr_t *attr, short flags) {
    int (*next)(posix_spawnattr_t *, short) = (int (*)(posix_spawnattr_t *, short))dlsym(RTLD_NEXT, "posix_spawnattr_setflags");
    return next(attr, flags & ~POSIX_SPAWN_RESETIDS);
}
