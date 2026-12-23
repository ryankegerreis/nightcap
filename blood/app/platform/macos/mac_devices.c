// Blood's FFI uses scalar arguments here. Zero IDs and negative reads mean unavailable.
#include <stdint.h>
#ifdef __APPLE__
#include <CoreAudio/CoreAudio.h>
#include <CoreGraphics/CoreGraphics.h>
#include <dlfcn.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>

static int32_t (*get_brightness)(uint32_t, float *);
static int32_t (*set_brightness)(uint32_t, float);
static pthread_once_t display_once = PTHREAD_ONCE_INIT;

static void load_display_services(void) {
    // Optional private API, as in the Rust app. Keep it loaded for the process lifetime.
    void *lib = dlopen("/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices",
                       RTLD_LAZY | RTLD_LOCAL);
    if (lib) {
        get_brightness = dlsym(lib, "DisplayServicesGetBrightness");
        set_brightness = dlsym(lib, "DisplayServicesSetBrightness");
    }
}

static const AudioObjectPropertyAddress volume = {
    'vmvc', kAudioDevicePropertyScopeOutput, kAudioObjectPropertyElementMain
};

uint32_t nightcap_device(uint32_t audio) {
    if (!audio) {
        // Exercise the fallback on a Mac with native brightness without hardware writes.
        const char *force = getenv("NIGHTCAP_FORCE_OVERLAY");
        if (force && strcmp(force, "1") == 0) return 0;
        pthread_once(&display_once, load_display_services);
        return get_brightness && set_brightness ? CGMainDisplayID() : 0;
    }
    const AudioObjectPropertyAddress output = {
        kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioDeviceID id = 0;
    UInt32 size = sizeof(id);
    Boolean writable = false;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &output, 0, NULL, &size, &id)
        || size != sizeof(id) || !id
        || AudioObjectIsPropertySettable(id, &volume, &writable) || !writable) return 0;
    return id;
}

float nightcap_read(uint32_t audio, uint32_t id) {
    float level = -1;
    if (!id) return -1;
    if (audio) {
        UInt32 size = sizeof(level);
        if (AudioObjectGetPropertyData(id, &volume, 0, NULL, &size, &level)
            || size != sizeof(level)) return -1;
    } else if (!get_brightness || get_brightness(id, &level)) return -1;
    return level;
}

int32_t nightcap_write(uint32_t audio, uint32_t id, float level) {
    if (!id || !(level >= 0 && level <= 1)) return -1;
    if (audio) return AudioObjectSetPropertyData(id, &volume, 0, NULL, sizeof(level), &level);
    return set_brightness ? set_brightness(id, level) : -1;
}
#else
// The shared entry point references both platforms even in unoptimized builds.
uint32_t nightcap_device(uint32_t audio) { return 0; }
float nightcap_read(uint32_t audio, uint32_t id) { return -1; }
int32_t nightcap_write(uint32_t audio, uint32_t id, float level) { return -1; }
void nightcap_watch(void) {}
void nightcap_unwatch(void) {}
uint32_t nightcap_take_wake(void) { return 0; }
void nightcap_running(uint32_t running) {}
uint32_t nightcap_desktop_open(void) { return 0; }
void nightcap_desktop_close(void) {}
void nightcap_finish_quit(void) {}
int32_t nightcap_menu_next(void) { return 0; }
void nightcap_menu_title(const char *time, const char *status, uint32_t rebuild) {}
void nightcap_menu_row(int32_t tag, const char *label, uint32_t enabled, const char *key) {}
void nightcap_front(uint32_t settings) {}
void nightcap_dim(float alpha) {}
#endif
