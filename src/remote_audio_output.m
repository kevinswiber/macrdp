// Optional local output suppression. The existing ScreenCaptureKit stream
// remains the only source of RDP audio. There is no change to device volume.
#import <Foundation/Foundation.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#include <stdlib.h>

typedef struct {
    AudioObjectID tap;
    AudioObjectID aggregate;
    AudioDeviceIOProcID proc;
    BOOL started;
} OutputTap;

// No sample reads, storage, allocations or references to session state on
// the real-time callback. Stopping the reader restores the original route.
static OSStatus discard(AudioObjectID device, const AudioTimeStamp *now,
                        const AudioBufferList *input, const AudioTimeStamp *inputTime,
                        AudioBufferList *output, const AudioTimeStamp *outputTime, void *user) {
    (void)device; (void)now; (void)input; (void)inputTime;
    (void)output; (void)outputTime; (void)user;
    return noErr;
}

static void report(NSString *step, OSStatus status) {
    if (status != noErr)
        NSLog(@"macrdp audio output: %@ returned %d", step, (int)status);
}

void macrdp_output_destroy(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        OutputTap *out = handle;
        if (out->started)
            report(@"stop reader", AudioDeviceStop(out->aggregate, out->proc));
        if (out->proc)
            report(@"remove reader", AudioDeviceDestroyIOProcID(out->aggregate, out->proc));
        if (out->aggregate)
            report(@"remove aggregate", AudioHardwareDestroyAggregateDevice(out->aggregate));
        if (@available(macOS 14.2, *)) {
            if (out->tap) report(@"remove tap", AudioHardwareDestroyProcessTap(out->tap));
        }
        free(out);
    }
}

static OSStatus prepare(OutputTap *out) API_AVAILABLE(macos(14.2)) {
    CATapDescription *desc = [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:@[]];
    if (!desc) return kAudioHardwareUnspecifiedError;
    desc.name = @"macrdp remote audio output";
    desc.privateTap = YES;
    desc.muteBehavior = CATapMutedWhenTapped;
    OSStatus rc = AudioHardwareCreateProcessTap(desc, &out->tap);
    if (rc != noErr) return rc;
    NSDictionary *properties = @{
        @kAudioAggregateDeviceNameKey: @"macrdp private output",
        @kAudioAggregateDeviceUIDKey: NSUUID.UUID.UUIDString,
        @kAudioAggregateDeviceIsPrivateKey: @YES,
        @kAudioAggregateDeviceTapListKey: @[@{@kAudioSubTapUIDKey: desc.UUID.UUIDString}]
    };
    rc = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)properties, &out->aggregate);
    if (rc != noErr) return rc;
    return AudioDeviceCreateIOProcID(out->aggregate, discard, NULL, &out->proc);
}

void *macrdp_output_prepare(void) {
    if (@available(macOS 14.2, *)) {
        @autoreleasepool {
            OutputTap *out = calloc(1, sizeof(*out));
            if (!out) return NULL;
            @try {
                OSStatus status = prepare(out);
                if (status == noErr) return out;
                report(@"prepare private output tap", status);
            } @catch (NSException *exception) {
                NSLog(@"macrdp audio output: could not prepare private tap (%@)", exception.name);
            }
            macrdp_output_destroy(out);
        }
    }
    return NULL;
}

int32_t macrdp_output_start(void *handle) {
    @autoreleasepool {
        OutputTap *out = handle;
        if (!out || !out->proc || out->started) return kAudioHardwareIllegalOperationError;
        OSStatus rc = AudioDeviceStart(out->aggregate, out->proc);
        out->started = (rc == noErr);
        return rc;
    }
}
