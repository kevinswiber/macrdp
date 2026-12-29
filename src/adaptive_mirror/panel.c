// Keep Core Foundation ownership on this side of the boundary. Mode IDs are
// meaningful only on the panel that reported them. Never save a preference.
#include <ApplicationServices/ApplicationServices.h>
#include <stdint.h>
#include <unistd.h>

typedef struct {
    uint32_t screen;
    int32_t id;
    uint32_t width, height;
    double hz;
} PanelMode;

static PanelMode describe(CGDirectDisplayID screen, CGDisplayModeRef mode) {
    return (PanelMode){screen, CGDisplayModeGetIODisplayModeID(mode),
                       (uint32_t)CGDisplayModeGetPixelWidth(mode),
                       (uint32_t)CGDisplayModeGetPixelHeight(mode),
                       CGDisplayModeGetRefreshRate(mode)};
}

static bool retina(CGDisplayModeRef mode) {
    return CGDisplayModeIsUsableForDesktopGUI(mode) &&
           CGDisplayModeGetPixelWidth(mode) == 2 * CGDisplayModeGetWidth(mode) &&
           CGDisplayModeGetPixelHeight(mode) == 2 * CGDisplayModeGetHeight(mode);
}

static bool local_panel(CGDirectDisplayID screen) {
    uint32_t n = 0;
    if (!screen || CGGetOnlineDisplayList(0, NULL, &n) || n != 1 ||
        !CGDisplayIsBuiltin(screen) || !CGDisplayIsActive(screen) ||
        CGDisplayIsAsleep(screen) || CGDisplayIsInMirrorSet(screen) ||
        CGDisplayRotation(screen) != 0)
        return false;
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) return false;
    bool local = CFDictionaryGetValue(session, kCGSessionOnConsoleKey) == kCFBooleanTrue &&
                 CFDictionaryGetValue(session, kCGSessionLoginDoneKey) == kCFBooleanTrue &&
                 CFDictionaryGetValue(session, CFSTR("CGSSessionScreenIsLocked")) != kCFBooleanTrue;
    CFRelease(session);
    return local;
}

bool macrdp_panel_current(PanelMode *out) {
    CGDirectDisplayID screen = CGMainDisplayID();
    if (!local_panel(screen)) return false;
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(screen);
    if (!mode) return false;
    bool ok = retina(mode);
    if (ok) *out = describe(screen, mode);
    CGDisplayModeRelease(mode);
    return ok;
}

static CFArrayRef modes(CGDirectDisplayID screen) {
    const void *key = kCGDisplayShowDuplicateLowResolutionModes;
    const void *value = kCFBooleanTrue;
    CFDictionaryRef options = CFDictionaryCreate(NULL, &key, &value, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (!options) return NULL;
    CFArrayRef list = CGDisplayCopyAllDisplayModes(screen, options);
    CFRelease(options);
    return list;
}

size_t macrdp_panel_list(uint32_t screen, PanelMode *out, size_t capacity) {
    CFArrayRef list = modes(screen);
    if (!list) return 0;
    size_t count = 0;
    for (CFIndex i = 0; i < CFArrayGetCount(list) && count < capacity; ++i) {
        CGDisplayModeRef m = (CGDisplayModeRef)CFArrayGetValueAtIndex(list, i);
        if (retina(m)) out[count++] = describe(screen, m);
    }
    CFRelease(list);
    return count;
}

static bool matches(CGDisplayModeRef mode, const PanelMode *wanted) {
    return CGDisplayModeGetIODisplayModeID(mode) == wanted->id &&
           CGDisplayModeGetPixelWidth(mode) == wanted->width &&
           CGDisplayModeGetPixelHeight(mode) == wanted->height &&
           CGDisplayModeGetRefreshRate(mode) == wanted->hz && retina(mode);
}

int32_t macrdp_panel_change(const PanelMode *from, const PanelMode *to) {
    CGDirectDisplayID screen = from->screen;
    if (screen != to->screen || screen != CGMainDisplayID() || !local_panel(screen))
        return kCGErrorInvalidOperation;
    CFArrayRef list = modes(screen);
    if (!list) return kCGErrorFailure;
    CGError result = kCGErrorIllegalArgument;
    for (CFIndex i = 0; i < CFArrayGetCount(list); ++i) {
        CGDisplayModeRef m = (CGDisplayModeRef)CFArrayGetValueAtIndex(list, i);
        if (!matches(m, to)) continue;
        CGDisplayModeRef current = CGDisplayCopyDisplayMode(screen);
        if (!current) break;
        bool same = matches(current, from);
        CGDisplayModeRelease(current);
        if (!same) break;
        CGDisplayConfigRef config = NULL;
        result = CGBeginDisplayConfiguration(&config);
        if (result != kCGErrorSuccess) break;
        result = CGConfigureDisplayWithDisplayMode(config, screen, m, NULL);
        if (result == kCGErrorSuccess)
            result = CGCompleteDisplayConfiguration(config, kCGConfigureForAppOnly);
        else
            CGCancelDisplayConfiguration(config);
        break;
    }
    CFRelease(list);
    return result;
}
