/*
 * Maps the snap's private graphics variables to the names Mesa, glvnd and the
 * Vulkan loader read, for the editor process only.
 *
 * zed-launch exports ZED_SNAP_* instead of the real variables. This library is
 * attached as a DT_NEEDED dependency of usr/libexec/zed-editor.real (not
 * LD_PRELOAD), so the mapping applies inside the editor and the libraries it
 * dlopens, and never reaches child processes. The private variables stay in
 * environ so cx.restart() re-execs the editor without zed-launch.
 */
#define _GNU_SOURCE

#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>

static const struct {
    const char *name;
    const char *private_name;
} overrides[] = {
    {"VK_DRIVER_FILES", "ZED_SNAP_VK_DRIVER_FILES"},
    {"__EGL_VENDOR_LIBRARY_FILENAMES", "ZED_SNAP_EGL_VENDOR_FILENAMES"},
    {"GBM_BACKENDS_PATH", "ZED_SNAP_GBM_BACKENDS_PATH"},
};

static char *(*real_getenv)(const char *);
static char *(*real_secure_getenv)(const char *);

__attribute__((constructor)) static void zed_snap_env_init(void) {
    real_getenv = dlsym(RTLD_NEXT, "getenv");
    real_secure_getenv = dlsym(RTLD_NEXT, "secure_getenv");
}

static char *lookup_or_delegate(
    const char *name,
    char *(**real_fn)(const char *),
    const char *symbol
) {
    if (!*real_fn) {
        *real_fn = dlsym(RTLD_NEXT, symbol);
    }
    if (!*real_fn) {
        return NULL;
    }
    if (name && !getauxval(AT_SECURE)) {
        for (size_t i = 0; i < sizeof(overrides) / sizeof(overrides[0]); i++) {
            if (strcmp(name, overrides[i].name) == 0) {
                char *value = (*real_fn)(overrides[i].private_name);
                return value ? value : (*real_fn)(name);
            }
        }
    }
    return (*real_fn)(name);
}

char *getenv(const char *name) {
    return lookup_or_delegate(name, &real_getenv, "getenv");
}

char *secure_getenv(const char *name) {
    return lookup_or_delegate(name, &real_secure_getenv, "secure_getenv");
}
