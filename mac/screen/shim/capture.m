/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import "media_shim.h"
#import "../../host/include/guesthouse_core.h"
#import <AVFoundation/AVFoundation.h>
#import <CoreAudio/CoreAudio.h>
#import <VideoToolbox/VideoToolbox.h>
#import <QuartzCore/QuartzCore.h>

static const AudioObjectPropertyAddress kDefaultInputAddress = {
    kAudioHardwarePropertyDefaultInputDevice,
    kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyElementMain
};

static const NSUInteger kMaxDefaultInputResolveAttempts = 8;
static const int64_t kDefaultInputResolveDelayNs = 50 * NSEC_PER_MSEC;
static const NSUInteger kMaxDisconnectRebinds = 4;

static NSString *consumeCoreError(char *error) {
    if (!error) return nil;
    NSString *message = [NSString stringWithUTF8String:error];
    guesthouse_string_free(error);
    return message;
}

// A delegate queue for each device also orders its permission reply, USB
// attach/detach and samples. No frames are retained across delegate calls.
@interface GHPeripheralCapture : NSObject <AVCaptureAudioDataOutputSampleBufferDelegate,
                                            AVCaptureVideoDataOutputSampleBufferDelegate>
- (instancetype)initWithID:(NSString *)identifier camera:(BOOL)camera;
- (void)toggle;
- (BOOL)readEnabled:(bool *)enabled busy:(bool *)busy notice:(char **)notice;
- (void)shutdown;
@end

@implementation GHPeripheralCapture {
    NSString *_identifier;
    BOOL _camera, _busy, _enabled, _closed, _dirty;
    NSString *_notice;
    dispatch_queue_t _queue;
    AVCaptureSession *_session;
    AVCaptureDevice *_currentDevice;
    AVCaptureDeviceInput *_currentInput;
    AVCaptureDeviceRotationCoordinator *_rotation;
    AVCaptureConnection *_videoConnection;
    id _runtimeObserver, _disconnectObserver;
    AudioObjectPropertyListenerBlock _defaultInputBlock;
    NSUInteger _rebindGeneration;
    NSUInteger _disconnectRebindCount;
    GuesthouseCamera *_cameraLink;
    GuesthouseMicrophone *_micLink;
    VTPixelTransferSessionRef _transfer;
    CVPixelBufferRef _destination;
    NSMutableData *_storage;
    CFTimeInterval _nextFrame;
}

- (instancetype)initWithID:(NSString *)identifier camera:(BOOL)camera {
    self = [super init];
    if (self) {
        _identifier = [identifier copy];
        _camera = camera;
        _dirty = YES;
        _queue = dispatch_queue_create(camera ? "com.ruxn.guesthouse.screen.camera" :
                                                "com.ruxn.guesthouse.screen.microphone", DISPATCH_QUEUE_SERIAL);
    }
    return self;
}

// The Rust viewer can read state without waiting for camera configuration or QMP.
- (BOOL)readEnabled:(bool *)enabled busy:(bool *)busy notice:(char **)notice {
    @synchronized (self) {
        if (!_dirty) return NO;
        _dirty = NO;
        *enabled = _enabled;
        *busy = _busy;
        *notice = _notice ? strdup(_notice.UTF8String) : NULL;
        return YES;
    }
}

- (void)setEnabled:(BOOL)enabled notice:(NSString *)notice {
    @synchronized (self) {
        _enabled = enabled;
        _busy = NO;
        _notice = [notice copy];
        _dirty = YES;
    }
}

- (BOOL)isClosed {
    @synchronized (self) { return _closed; }
}

- (void)toggle {
    BOOL stop;
    @synchronized (self) {
        if (_busy || _closed) return;
        _busy = YES;
        _dirty = YES;
        _notice = nil;
        stop = _enabled;
    }
    if (stop) {
        dispatch_async(_queue, ^{ [self finish:nil]; });
        return;
    }
    AVMediaType type = _camera ? AVMediaTypeVideo : AVMediaTypeAudio;
    [AVCaptureDevice requestAccessForMediaType:type completionHandler:^(BOOL granted) {
        dispatch_async(self->_queue, ^{
            if (self.isClosed) return;
            if (!granted) {
                NSString *message = self->_camera ?
                    @"Allow Guesthouse camera access in System Settings → Privacy & Security → Camera." :
                    @"Allow Guesthouse microphone access in System Settings → Privacy & Security → Microphone.";
                [self setEnabled:NO notice:message];
                return;
            }
            NSString *reason = [self start:type];
            if (reason) [self finish:reason];
            else [self setEnabled:YES notice:nil];
        });
    }];
}

- (NSString *)prepareVideo {
    if (VTPixelTransferSessionCreate(NULL, &_transfer) != noErr ||
        VTSessionSetProperty(_transfer, kVTPixelTransferPropertyKey_ScalingMode, kVTScalingMode_Letterbox) != noErr ||
        VTSessionSetProperty(_transfer, kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
                             kCVImageBufferYCbCrMatrix_ITU_R_601_4) != noErr ||
        CVPixelBufferCreate(NULL, 640, 480, kCVPixelFormatType_422YpCbCr8_yuvs,
                            (__bridge CFDictionaryRef)@{(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey:@{}},
                            &_destination) != kCVReturnSuccess) {
        return @"The Mac could not prepare the VM camera format.";
    }
    _storage = [NSMutableData dataWithLength:640 * 480 * 2];
    return nil;
}

- (NSString *)start:(AVMediaType)type {
    NSString *preferredUID = _camera ? nil : [self coreAudioDefaultInputUID];
    AVCaptureDevice *device = [self connectedDefaultDeviceForType:type
                                                     preferredUID:preferredUID
                                                     excludingUID:nil];
    if (!device) return _camera ? @"No Mac camera is available." : @"No Mac microphone is available.";
    NSError *error = nil;
    AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:device error:&error];
    if (!input) return error.localizedDescription ?: @"The Mac capture device could not be opened.";
    _session = [[AVCaptureSession alloc] init];
    [_session beginConfiguration];
    if (_camera) {
        [self applyVideoPresetForDevice:device];
    }
    AVCaptureOutput *output;
    if (_camera) {
        AVCaptureVideoDataOutput *video = [[AVCaptureVideoDataOutput alloc] init];
        video.alwaysDiscardsLateVideoFrames = YES;
        [video setSampleBufferDelegate:self queue:_queue];
        output = video;
    } else {
        AVCaptureAudioDataOutput *audio = [[AVCaptureAudioDataOutput alloc] init];
        audio.audioSettings = @{AVFormatIDKey:@(kAudioFormatLinearPCM), AVSampleRateKey:@48000,
                                AVNumberOfChannelsKey:@1, AVLinearPCMBitDepthKey:@16,
                                AVLinearPCMIsFloatKey:@NO, AVLinearPCMIsBigEndianKey:@NO,
                                AVLinearPCMIsNonInterleaved:@NO};
        [audio setSampleBufferDelegate:self queue:_queue];
        output = audio;
    }
    if (![_session canAddInput:input]) {
        [_session commitConfiguration];
        return @"The Mac could not use this capture input.";
    }
    [_session addInput:input];
    _currentDevice = device;
    _currentInput = input;
    if (![_session canAddOutput:output]) {
        [_session commitConfiguration];
        return @"The Mac could not configure capture output.";
    }
    [_session addOutput:output];
    if (_camera) {
        [self configureVideoForDevice:device output:output];
    }
    [_session commitConfiguration];
    if (_camera) {
        NSString *failure = [self prepareVideo];
        if (failure) return failure;
    } else {
        _storage = [NSMutableData data];
    }
    if (self.isClosed) return @"Capture was cancelled.";
    char *openError = NULL;
    if (_camera) _cameraLink = guesthouse_camera_open(_identifier.UTF8String, &openError);
    else _micLink = guesthouse_mic_open(_identifier.UTF8String, &openError);
    if (!_cameraLink && !_micLink) return consumeCoreError(openError) ?: @"Could not connect the VM capture device.";
    if (self.isClosed) return @"Capture was cancelled.";

    __weak GHPeripheralCapture *weakSelf = self;
    AVCaptureSession *session = _session;
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    _runtimeObserver = [center addObserverForName:AVCaptureSessionRuntimeErrorNotification object:session
            queue:nil usingBlock:^(NSNotification *note) {
        NSError *cause = note.userInfo[AVCaptureSessionErrorKey];
        if ([cause.domain isEqualToString:AVFoundationErrorDomain] &&
            cause.code == AVErrorDeviceWasDisconnected) {
            [weakSelf scheduleRebindForSession:session
                                  preferredUID:nil
                                  excludingUID:nil
                           disconnectTriggered:YES
                                fallbackReason:cause.localizedDescription ?: @"The Mac capture device was disconnected."];
            return;
        }
        [weakSelf failSession:session reason:cause.localizedDescription ?: @"Capture stopped."];
    }];
    [self observeDisconnectForDevice:device session:session];
    if (!_camera) {
        _defaultInputBlock = ^(__unused UInt32 count, __unused const AudioObjectPropertyAddress *addresses) {
            GHPeripheralCapture *strongSelf = weakSelf;
            if (!strongSelf) return;
            NSString *nextUID = [strongSelf coreAudioDefaultInputUID];
            [strongSelf scheduleRebindForSession:session
                                    preferredUID:nextUID
                                    excludingUID:nil
                             disconnectTriggered:NO
                                  fallbackReason:@"No Mac microphone is available."];
        };
        if (AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &kDefaultInputAddress,
                                                _queue, _defaultInputBlock) != noErr) {
            _defaultInputBlock = nil;
        }
    }
    [_session startRunning];
    return _session.isRunning ? nil : @"The Mac capture device did not start.";
}

- (void)applyVideoPresetForDevice:(AVCaptureDevice *)device {
    if ([device supportsAVCaptureSessionPreset:AVCaptureSessionPreset640x480] &&
        [_session canSetSessionPreset:AVCaptureSessionPreset640x480]) {
        _session.sessionPreset = AVCaptureSessionPreset640x480;
    } else if ([_session canSetSessionPreset:AVCaptureSessionPresetHigh]) {
        _session.sessionPreset = AVCaptureSessionPresetHigh;
    }
}

- (AVCaptureOutput *)videoOutputForSession:(AVCaptureSession *)session {
    for (AVCaptureOutput *output in session.outputs) {
        if ([output isKindOfClass:AVCaptureVideoDataOutput.class]) {
            return output;
        }
    }
    return nil;
}

- (NSString *)coreAudioDefaultInputUID {
    AudioDeviceID deviceID = kAudioObjectUnknown;
    UInt32 size = sizeof(deviceID);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &kDefaultInputAddress,
                                   0, NULL, &size, &deviceID) != noErr ||
        deviceID == kAudioObjectUnknown) {
        return nil;
    }
    static const AudioObjectPropertyAddress uidAddress = {
        kAudioDevicePropertyDeviceUID,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    CFStringRef uid = NULL;
    UInt32 uidSize = sizeof(uid);
    if (AudioObjectGetPropertyData(deviceID, &uidAddress, 0, NULL, &uidSize, &uid) != noErr || !uid) {
        return nil;
    }
    return CFBridgingRelease(uid);
}

- (AVCaptureDevice *)connectedDeviceWithUID:(NSString *)uid
                                    forType:(AVMediaType)type
                               excludingUID:(NSString *)excludingUID {
    if (uid.length == 0 || (excludingUID && [uid isEqualToString:excludingUID])) return nil;
    AVCaptureDevice *device = [AVCaptureDevice deviceWithUniqueID:uid];
    if (device && device.isConnected && [device hasMediaType:type]) return device;
    return nil;
}

- (void)configureVideoForDevice:(AVCaptureDevice *)device output:(AVCaptureOutput *)output {
    if (_rotation) [_rotation removeObserver:self forKeyPath:@"videoRotationAngleForHorizonLevelCapture"];
    _rotation = nil;
    _videoConnection = [output connectionWithMediaType:AVMediaTypeVideo];
    if (_videoConnection.isVideoMirroringSupported) {
        _videoConnection.automaticallyAdjustsVideoMirroring = NO;
        _videoConnection.videoMirrored = NO;
    }
    _rotation = [[AVCaptureDeviceRotationCoordinator alloc] initWithDevice:device previewLayer:nil];
    [self updateRotation];
    [_rotation addObserver:self forKeyPath:@"videoRotationAngleForHorizonLevelCapture"
                   options:0 context:NULL];
}

- (void)observeDisconnectForDevice:(AVCaptureDevice *)device session:(AVCaptureSession *)session {
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    if (_disconnectObserver) [center removeObserver:_disconnectObserver];
    __weak GHPeripheralCapture *weakSelf = self;
    NSString *disconnectedUID = [device.uniqueID copy];
    _disconnectObserver = [center addObserverForName:AVCaptureDeviceWasDisconnectedNotification object:device
            queue:nil usingBlock:^(__unused NSNotification *note) {
        [weakSelf scheduleRebindForSession:session
                              preferredUID:nil
                              excludingUID:disconnectedUID
                       disconnectTriggered:YES
                            fallbackReason:@"The Mac capture device was disconnected."];
    }];
}

- (AVCaptureDevice *)connectedDefaultDeviceForType:(AVMediaType)type
                                      preferredUID:(NSString *)preferredUID
                                      excludingUID:(NSString *)excludingUID {
    AVCaptureDevice *preferred = [self connectedDeviceWithUID:preferredUID
                                                      forType:type
                                                 excludingUID:excludingUID];
    if (preferred) return preferred;
    AVCaptureDevice *device = [AVCaptureDevice defaultDeviceWithMediaType:type];
    if (device && device.isConnected &&
        (!excludingUID || ![device.uniqueID isEqualToString:excludingUID])) {
        return device;
    }
    NSArray<AVCaptureDeviceType> *types = [type isEqualToString:AVMediaTypeVideo]
        ? @[AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVCaptureDeviceTypeExternal,
            AVCaptureDeviceTypeContinuityCamera]
        : @[AVCaptureDeviceTypeMicrophone,
            AVCaptureDeviceTypeExternal];
    AVCaptureDeviceDiscoverySession *discovery =
        [AVCaptureDeviceDiscoverySession discoverySessionWithDeviceTypes:types
                                                               mediaType:type
                                                                position:AVCaptureDevicePositionUnspecified];
    for (AVCaptureDevice *candidate in discovery.devices) {
        if (candidate.isConnected &&
            (!excludingUID || ![candidate.uniqueID isEqualToString:excludingUID])) {
            return candidate;
        }
    }
    return nil;
}

- (void)scheduleRebindForSession:(AVCaptureSession *)session
                    preferredUID:(NSString *)preferredUID
                    excludingUID:(NSString *)excludingUID
             disconnectTriggered:(BOOL)disconnectTriggered
                  fallbackReason:(NSString *)fallbackReason {
    dispatch_async(_queue, ^{
        if (self.isClosed || self->_session != session) return;
        if (disconnectTriggered && excludingUID && self->_currentDevice &&
            ![self->_currentDevice.uniqueID isEqualToString:excludingUID]) {
            return;
        }
        NSUInteger generation = ++self->_rebindGeneration;
        NSString *effectiveExclude = excludingUID;
        if (disconnectTriggered) {
            if (!effectiveExclude) effectiveExclude = [self->_currentDevice.uniqueID copy];
            if (++self->_disconnectRebindCount > kMaxDisconnectRebinds) {
                [self finish:fallbackReason];
                return;
            }
        }
        NSString *targetUID = preferredUID;
        if (!self->_camera && targetUID.length == 0) {
            targetUID = [self coreAudioDefaultInputUID];
        }
        [self rebindInputForSession:session
                       preferredUID:targetUID
                       excludingUID:effectiveExclude
                disconnectTriggered:disconnectTriggered
                         generation:generation
                            attempt:0
                     fallbackReason:fallbackReason];
    });
}

- (void)rebindInputForSession:(AVCaptureSession *)session
                 preferredUID:(NSString *)preferredUID
                 excludingUID:(NSString *)excludingUID
          disconnectTriggered:(BOOL)disconnectTriggered
                   generation:(NSUInteger)generation
                      attempt:(NSUInteger)attempt
               fallbackReason:(NSString *)fallbackReason {
    if (self.isClosed || _session != session || generation != _rebindGeneration) return;
    AVMediaType type = _camera ? AVMediaTypeVideo : AVMediaTypeAudio;
    NSString *wantedUID = (preferredUID.length > 0 &&
                           (!excludingUID || ![preferredUID isEqualToString:excludingUID]))
        ? preferredUID
        : nil;

    if (!disconnectTriggered && wantedUID && _currentDevice && _currentDevice.isConnected &&
        [_currentDevice.uniqueID isEqualToString:wantedUID]) {
        if (!_session.isRunning) [_session startRunning];
        if (!_session.isRunning) [self finish:fallbackReason];
        return;
    }

    AVCaptureDevice *next = nil;
    if (wantedUID) {
        next = [self connectedDeviceWithUID:wantedUID forType:type excludingUID:excludingUID];
        if (!next && attempt < kMaxDefaultInputResolveAttempts) {
            __weak GHPeripheralCapture *weakSelf = self;
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, kDefaultInputResolveDelayNs), _queue, ^{
                [weakSelf rebindInputForSession:session
                                   preferredUID:wantedUID
                                   excludingUID:excludingUID
                            disconnectTriggered:disconnectTriggered
                                     generation:generation
                                        attempt:attempt + 1
                                 fallbackReason:fallbackReason];
            });
            return;
        }
    }

    if (!next) {
        next = [self connectedDefaultDeviceForType:type
                                      preferredUID:wantedUID
                                      excludingUID:excludingUID];
    }
    if (!next) {
        [self finish:fallbackReason];
        return;
    }

    if (!disconnectTriggered && _currentDevice && _currentDevice.isConnected &&
        [next.uniqueID isEqualToString:_currentDevice.uniqueID]) {
        if (!_session.isRunning) [_session startRunning];
        if (!_session.isRunning) [self finish:fallbackReason];
        return;
    }

    NSError *error = nil;
    AVCaptureDeviceInput *newInput = [AVCaptureDeviceInput deviceInputWithDevice:next error:&error];
    if (!newInput) {
        if (!disconnectTriggered && _currentDevice && _currentDevice.isConnected) {
            if (!_session.isRunning) [_session startRunning];
            if (_session.isRunning) return;
        }
        [self finish:error.localizedDescription ?: @"The Mac capture device could not be opened."];
        return;
    }

    [_session beginConfiguration];
    if (_currentInput) [_session removeInput:_currentInput];
    AVCaptureSessionPreset prevPreset = _session.sessionPreset;
    if (_camera) {
        [self applyVideoPresetForDevice:next];
    }
    if (![_session canAddInput:newInput]) {
        BOOL rolledBack = NO;
        if (_camera && [_session canSetSessionPreset:prevPreset]) {
            _session.sessionPreset = prevPreset;
        }
        if (_currentInput && _currentDevice.isConnected && [_session canAddInput:_currentInput]) {
            [_session addInput:_currentInput];
            rolledBack = YES;
            if (_camera) {
                AVCaptureOutput *videoOutput = [self videoOutputForSession:_session];
                if (videoOutput) {
                    [self configureVideoForDevice:_currentDevice output:videoOutput];
                }
            }
        }
        [_session commitConfiguration];
        if (rolledBack) {
            if (!_session.isRunning) [_session startRunning];
            if (_session.isRunning) return;
        }
        [self finish:@"The Mac could not use the new capture input."];
        return;
    }
    [_session addInput:newInput];
    _currentDevice = next;
    _currentInput = newInput;
    if (_camera) {
        AVCaptureOutput *videoOutput = [self videoOutputForSession:_session];
        if (videoOutput) {
            [self configureVideoForDevice:next output:videoOutput];
        }
    }
    [_session commitConfiguration];
    [self observeDisconnectForDevice:next session:session];
    if (!_session.isRunning) [_session startRunning];
    if (!_session.isRunning) {
        [self finish:fallbackReason];
        return;
    }
}

- (void)failSession:(AVCaptureSession *)session reason:(NSString *)reason {
    dispatch_async(_queue, ^{ if (self->_session == session) [self finish:reason]; });
}

- (void)updateRotation {
    CGFloat degrees = _rotation.videoRotationAngleForHorizonLevelCapture;
    if ([_videoConnection isVideoRotationAngleSupported:degrees]) _videoConnection.videoRotationAngle = degrees;
}

- (void)observeValueForKeyPath:(NSString *)keyPath ofObject:(id)object
                         change:(__unused NSDictionary *)change context:(void *)context {
    if ([keyPath isEqualToString:@"videoRotationAngleForHorizonLevelCapture"]) {
        dispatch_async(_queue, ^{ if (self->_rotation == object) [self updateRotation]; });
    } else {
        [super observeValueForKeyPath:keyPath ofObject:object change:change context:context];
    }
}

- (NSString *)sendPicture:(CMSampleBufferRef)sample {
    // Drop excess frames without accumulating drift when the camera delivers
    // 30/60 Hz and the guest consumes 10 Hz. Only the current picture is sent.
    CFTimeInterval now = CACurrentMediaTime();
    if (now < _nextFrame) return nil;
    _nextFrame = _nextFrame > now - 0.1 ? _nextFrame + 0.1 : now + 0.1;
    CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image || VTPixelTransferSessionTransferImage(_transfer, image, _destination) != noErr ||
        CVPixelBufferLockBaseAddress(_destination, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        return @"The Mac could not convert the camera picture.";
    const size_t row = 640 * 2, count = row * 480;
    size_t stride = CVPixelBufferGetBytesPerRow(_destination);
    const uint8_t *base = CVPixelBufferGetBaseAddress(_destination);
    bool sent = false;
    if (base && stride >= row) {
        if (stride != row) {
            uint8_t *packed = _storage.mutableBytes;
            for (size_t y = 0; y < 480; ++y) memcpy(packed + y * row, base + y * stride, row);
            base = packed;
        }
        sent = guesthouse_camera_write(_cameraLink, base, count);
    }
    CVPixelBufferUnlockBaseAddress(_destination, kCVPixelBufferLock_ReadOnly);
    return sent ? nil : @"The VM stopped receiving the camera picture.";
}

- (NSString *)sendAudio:(CMSampleBufferRef)sample {
    CMAudioFormatDescriptionRef description = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *format = description ? CMAudioFormatDescriptionGetStreamBasicDescription(description) : NULL;
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!block || !format || format->mFormatID != kAudioFormatLinearPCM || format->mSampleRate != 48000 ||
        format->mChannelsPerFrame != 1 || format->mBytesPerFrame != 2 || format->mBitsPerChannel != 16 ||
        !(format->mFormatFlags & kAudioFormatFlagIsSignedInteger) ||
        (format->mFormatFlags & (kAudioFormatFlagIsBigEndian | kAudioFormatFlagIsFloat)))
        return @"The Mac did not deliver the requested microphone format.";
    size_t count = CMBlockBufferGetDataLength(block);
    if (!count) return nil;
    if (count > 192000 || count % 2) return @"The Mac delivered an invalid microphone buffer.";
    _storage.length = count;
    if (CMBlockBufferCopyDataBytes(block, 0, count, _storage.mutableBytes) != kCMBlockBufferNoErr ||
        !guesthouse_mic_write(_micLink, _storage.bytes, count)) return @"The VM stopped receiving microphone audio.";
    return nil;
}

- (void)captureOutput:(AVCaptureOutput *)output didOutputSampleBuffer:(CMSampleBufferRef)sample
       fromConnection:(__unused AVCaptureConnection *)connection {
    if (self.isClosed || ![_session.outputs containsObject:output]) return;
    _disconnectRebindCount = 0;
    NSString *failure = _camera ? [self sendPicture:sample] : [self sendAudio:sample];
    // Tear down outside the AVFoundation delegate invocation.
    if (failure) [self failSession:_session reason:failure];
}

- (void)finish:(NSString *)reason {
    _rebindGeneration++;
    _disconnectRebindCount = 0;
    if (_defaultInputBlock) {
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &kDefaultInputAddress,
                                               _queue, _defaultInputBlock);
        _defaultInputBlock = nil;
    }
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    if (_runtimeObserver) [center removeObserver:_runtimeObserver];
    if (_disconnectObserver) [center removeObserver:_disconnectObserver];
    _runtimeObserver = _disconnectObserver = nil;
    if (_rotation) [_rotation removeObserver:self forKeyPath:@"videoRotationAngleForHorizonLevelCapture"];
    _rotation = nil;
    _videoConnection = nil;
    for (AVCaptureOutput *output in _session.outputs) {
        if ([output isKindOfClass:AVCaptureVideoDataOutput.class])
            [(AVCaptureVideoDataOutput *)output setSampleBufferDelegate:nil queue:NULL];
        else if ([output isKindOfClass:AVCaptureAudioDataOutput.class])
            [(AVCaptureAudioDataOutput *)output setSampleBufferDelegate:nil queue:NULL];
    }
    if (_session.isRunning) [_session stopRunning];
    _session = nil;
    _currentDevice = nil;
    _currentInput = nil;
    if (_destination) CVPixelBufferRelease(_destination);
    _destination = NULL;
    if (_transfer) { VTPixelTransferSessionInvalidate(_transfer); CFRelease(_transfer); }
    _transfer = NULL;
    _storage = nil;
    _nextFrame = 0;
    char *error = _cameraLink ? guesthouse_camera_close(_cameraLink) : _micLink ? guesthouse_mic_close(_micLink) : NULL;
    _cameraLink = NULL;
    _micLink = NULL;
    NSString *closeError = consumeCoreError(error);
    [self setEnabled:NO notice:reason ?: closeError];
}

- (void)shutdown {
    @synchronized (self) { _closed = YES; }
    dispatch_sync(_queue, ^{ [self finish:nil]; });
}
@end

void *gh_capture_create(const char *machineID, bool camera) {
    @autoreleasepool {
        GHPeripheralCapture *capture = [[GHPeripheralCapture alloc] initWithID:[NSString stringWithUTF8String:machineID]
                                                                          camera:camera];
        return (__bridge_retained void *)capture;
    }
}
void gh_capture_toggle(void *capture) { [(__bridge GHPeripheralCapture *)capture toggle]; }
bool gh_capture_state(void *capture, bool *enabled, bool *busy, char **notice) {
    return [(__bridge GHPeripheralCapture *)capture readEnabled:enabled busy:busy notice:notice];
}
void gh_capture_destroy(void *capture) {
    GHPeripheralCapture *device = (__bridge_transfer GHPeripheralCapture *)capture;
    [device shutdown];
}
