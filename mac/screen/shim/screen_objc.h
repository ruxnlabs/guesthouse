/* SPDX-License-Identifier: GPL-2.0-or-later */
#ifndef GH_SCREEN_OBJC_H
#define GH_SCREEN_OBJC_H

#import "screen_shim.h"

#import <AppKit/AppKit.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>

NS_ASSUME_NONNULL_BEGIN

@interface GHMetalPresenter : NSObject
@property (nonatomic, strong, nullable) CAMetalLayer *metalLayer;
@property (nonatomic, strong) CALayer *pictureLayer;
@property (nonatomic, strong, nullable) id<MTLSharedEvent> sharedEvent;
- (nullable instancetype)initWithParentLayer:(nullable CALayer *)parentLayer;
- (GHPixelFormat)updateSlotsGeneration:(uint32_t)gen width:(uint32_t)w height:(uint32_t)h count:(uint32_t)cnt surfaces:(IOSurfaceRef const _Nonnull * _Nullable)surfaces;
- (void)clearSlots;
- (BOOL)presentLayerSurface:(nullable IOSurfaceRef)surface format:(GHPixelFormat)fmt;
- (BOOL)presentMetalSlot:(uint32_t)slot
              generation:(uint32_t)gen
               waitValue:(uint64_t)waitValue
                hostTime:(uint64_t)hostTime
             onCompleted:(void (* _Nullable)(void * _Nullable, uint32_t, uint32_t))onCompleted
             onPresented:(void (* _Nullable)(void * _Nullable, uint64_t, double))onPresented
                   cbCtx:(void * _Nullable)cbCtx;
- (void)clear;
@end

@interface GHPillView : NSView
@property (nonatomic, assign) GHScreenCallbacks cb;
- (instancetype)initWithTitle:(nullable NSString *)title callbacks:(GHScreenCallbacks)cb;
- (void)setMachineTitle:(nullable NSString *)title;
- (void)setCaptureCaptured:(BOOL)captured pointerTaken:(BOOL)pointerTaken systemName:(nullable NSString *)sys;
- (void)setHasInput:(BOOL)hasInput pointerTaken:(BOOL)pointerTaken running:(BOOL)running hideBar:(BOOL)hideBar statsOn:(BOOL)statsOn hasPicture:(BOOL)hasPicture;
- (void)updateSendKeyTitles:(nullable NSArray<NSString *> *)titles;
- (void)setFullscreen:(BOOL)fullscreen;
- (void)updatePointerY:(CGFloat)viewY inside:(BOOL)inside pointerLocked:(BOOL)locked;
- (BOOL)containsWindowPoint:(NSPoint)viewPt;
- (void)invalidateTimers;
@end

@interface GHAppDelegate : NSObject <NSApplicationDelegate>
@property (nonatomic, assign) double quitAfterSecs;
@property (nonatomic, assign, nullable) void (*onReady)(void * _Nullable);
@property (nonatomic, assign, nullable) void *readyCtx;
@property (nonatomic, assign, nullable) void (*onWillTerminate)(void * _Nullable);
@property (nonatomic, assign, nullable) void *termCtx;
@end

@interface GHScreenView : NSView
@property (nonatomic, assign) GHScreenCallbacks cb;
@property (nonatomic, strong) GHMetalPresenter *presenter;
@property (nonatomic, strong) GHPillView *pillView;
@property (nonatomic, strong, nullable) CADisplayLink *displayLink;
@property (nonatomic, strong) NSMutableArray<id> *windowObservers;
@property (nonatomic, strong, nullable) id motionMonitor;
@property (nonatomic, assign) BOOL captured;
@property (nonatomic, assign) BOOL pointerTaken;
@property (nonatomic, assign) int cursorAppearance;
@property (nonatomic, strong, nullable) NSCursor *cachedGuestCursor;
@property (nonatomic, strong) NSCursor *hiddenCursor;
@property (nonatomic, assign) uint32_t cursorKeyW, cursorKeyH, cursorKeyHx, cursorKeyHy;
@property (nonatomic, assign) double cursorKeyScale;
@property (nonatomic, strong, nullable) NSData *cursorKeyData;
@property (nonatomic, strong) NSView *emptyOverlay;
@property (nonatomic, strong) NSTextField *emptyLabel;
@property (nonatomic, strong) NSButton *emptyActionBtn;
@property (nonatomic, assign) int emptyActionKind;
@property (nonatomic, strong) NSView *statsPill;
@property (nonatomic, strong) NSTextField *statsLabel;
@property (nonatomic, strong) NSView *notePill;
@property (nonatomic, strong) NSTextField *noteLabel;
@property (nonatomic, strong) NSView *viewerPill;
@property (nonatomic, strong) NSTextField *viewerLabel;
- (instancetype)initWithTitle:(nullable NSString *)title callbacks:(GHScreenCallbacks)cb;
@end

struct GHScreenUI {
    GHScreenView * _Nullable view;
    NSWindow * _Nullable window;
    GHMetalPresenter * _Nullable presenter;
};

NS_ASSUME_NONNULL_END

#endif
