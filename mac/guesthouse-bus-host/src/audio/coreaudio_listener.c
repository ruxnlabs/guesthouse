/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
/* CoreAudio default-output device change listener using a serial GCD queue
 * so callbacks fire in kqueue-based processes without a CFRunLoop. */

#include <CoreAudio/CoreAudio.h>
#include <dispatch/dispatch.h>

typedef void (*gh_audio_output_changed_fn)(void);

OSStatus gh_coreaudio_register_default_output_listener(gh_audio_output_changed_fn callback) {
    if (!callback) {
        return kAudioHardwareIllegalOperationError;
    }

    dispatch_queue_t queue =
        dispatch_queue_create("com.ruxn.guesthouse.audio.default-output", DISPATCH_QUEUE_SERIAL);
    if (!queue) {
        return kAudioHardwareUnspecifiedError;
    }

    static const AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };

    AudioObjectPropertyListenerBlock block =
        ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            callback();
        };

    OSStatus rc = AudioObjectAddPropertyListenerBlock(
        kAudioObjectSystemObject,
        &addr,
        queue,
        block
    );
    if (rc != noErr) {
        dispatch_release(queue);
    }
    return rc;
}
