/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import "screen_objc.h"
#import "osmose_icon.h"
#import <Carbon/Carbon.h>
#import <IOKit/hidsystem/IOLLEvent.h>

// One viewer per machine. This state and all AppKit objects belong to the main thread.
extern void gh_apps_action(const char *, const char *, int32_t, int32_t);
extern void gh_apps_point(void *, const char *, double, double, double, double);

@interface GHNotePillView : NSView
@end
@implementation GHNotePillView
- (NSView *)hitTest:(NSPoint)point { (void)point; return nil; }
@end

@interface GHQueuedInput : NSObject
@property(nonatomic,strong) NSEvent *event;
@property(nonatomic) uint16_t modifiers;
@end
@implementation GHQueuedInput
@end

@interface GHCellView : NSView <NSWindowDelegate, NSTextInputClient>
@property(nonatomic) GHScreenCallbacks cb;
@property(nonatomic,copy) NSDictionary *cell;
@property(nonatomic,strong) CAMetalLayer *picture;
@property(nonatomic,weak) GHMetalPresenter *presenter;
@property(nonatomic,strong) GHAppTarget *target;
@property(nonatomic) BOOL needsOrder;
@property(nonatomic) BOOL positioned;
@property(nonatomic,strong) NSImage *icon;
@property(nonatomic) double ratio;
@property(nonatomic,strong) NSTimer *resizeTimer;
@property(nonatomic) BOOL syncing;
@property(nonatomic) BOOL windowsRestored;
@property(nonatomic) double pinchRemainder;
@property(nonatomic,copy) NSString *markedText;
@property(nonatomic) NSRange markedSelectedRange;
@property(nonatomic) BOOL textInserted;
@property(nonatomic,strong) NSTextField *markedPill;
@property(nonatomic,strong) GHNotePillView *notePill;
@property(nonatomic,strong) NSTextField *noteLabel;
@property(nonatomic,copy) NSString *pendingDrop;
@property(nonatomic) NSUInteger pendingDropGen;
@property(nonatomic,strong) NSMutableArray<GHQueuedInput *> *pendingKeys;
@property(nonatomic) BOOL pendingKeysOverflow;
@property(nonatomic) NSUInteger pendingKeysGen;
@property(nonatomic) uint64_t windowSerial;
- (BOOL)hasConfirmedFocus;
- (void)handleKeyUp:(NSEvent *)event;
- (void)clearPendingKeys;
- (void)clearPendingDrop;
- (void)clearHovered;
- (void)discardMarked;
- (void)setNote:(NSString *)note;
- (void)requestFocus;
- (void)activateForInput;
- (void)acceptFocus;
- (void)tryDeliverPendingDrop;
- (BOOL)deliverPendingDropWhenReady:(BOOL)hostFocused;
- (BOOL)canAcceptDropBoard:(NSPasteboard *)board source:(id)source mask:(NSDragOperation)mask;
- (BOOL)dropFromBoard:(NSPasteboard *)board source:(id)source mask:(NSDragOperation)mask;
- (void)sendMenuShortcut:(unichar)ch;
@end

static NSMutableDictionary<NSString *, NSWindow *> *windows;
// Windows may report a covered program before it ever has a picture.
static NSMutableDictionary<NSString *, NSString *> *covered;
static NSMutableDictionary<NSString *, NSNumber *> *coveredPids;
static NSMutableDictionary<NSString *, NSNumber *> *coveredSerials;
static uint64_t nextWindowSerial;
static NSString *machineFolder;
static char *(*appPins)(const char *);
static NSImage *originalIcon;
static __weak NSWindow *lastFocus;
static __weak NSWindow *wantedFocus;
static __weak GHCellView *confirmedFocusView;
static BOOL blocked;
static BOOL layingOut;
static BOOL suspended;
static BOOL vmPaused;
static _Atomic bool appsCaptured;
static uint16_t physicalModifiers, sentModifiers;
static NSMutableSet<NSNumber *> *downKeys;
// Physical presses admitted in this focus, including keys translated to a chord or text.
static NSMutableSet<NSNumber *> *pressedKeys;
static NSMutableDictionary<NSNumber *, GHCellView *> *downButtons;
static id keyUpMonitor;
static NSString *connectionNotice;
static NSWindow *waiting;
static NSTextField *statusLabel;
static __weak GHScreenView *cursorHost;
static __weak GHCellView *hoveredCell;
static __weak GHCellView *noteCell;
static NSUInteger appsNoteGen;
static NSUInteger blurGen;
static BOOL errorSheetOpen;
static __weak NSWindow *errorSheetOwner;

static void showLocalNote(NSString *note);
static BOOL cancelPendingDropsWithReason(GHCellView *origin, NSString *reason);

void GHAppsSetCursorHost(GHScreenView *view) { cursorHost = view; }

// The Mac's sharpest screen, as a percentage Windows knows. Read by the controller, which must not
// wait for the main thread: at a quit that one waits for the controller.
static _Atomic int32_t backingPercent = 100;
int32_t gh_apps_backing_percent(void) { return backingPercent; }

static void readBackingPercent(void) {
    CGFloat most = 1;
    for (NSScreen *screen in NSScreen.screens) most = MAX(most, screen.backingScaleFactor);
    backingPercent = (int32_t)MIN(most, 3) * 100;
}

BOOL GHAppsActive(void) { return windows != nil; }
BOOL GHAppWindowFocused(void) {
    return !blocked && NSApp.active && NSApp.keyWindow && !NSApp.keyWindow.attachedSheet &&
           [windows.allValues containsObject:NSApp.keyWindow];
}

static void ask(NSString *action, NSString *key) {
    if (key.length) gh_apps_action(action.UTF8String, key.UTF8String, 0, 0);
}

// The guest chooses the program's picture. The viewer's own icon in its corner says whose it is.
static NSImage *dockIcon(NSImage *icon) {
    if (!icon) return originalIcon;
    static NSImage *own;
    if (!own) own = guesthouseBadge();
    return markedIcon(icon, own);
}

static GHCellView *viewOf(NSWindow *window) {
    return (GHCellView *)window.contentView;
}

static NSString *windowTitle(NSDictionary *cell, BOOL isPaused) {
    NSString *name = [cell[@"title"] length] ? cell[@"title"] : cell[@"exe"];
    NSString *base = name.length ? [@"Windows — " stringByAppendingString:name] : @"Windows";
    return isPaused ? [base stringByAppendingString:@" (Paused)"] : base;
}

static void forgetGuestInput(void) {
    sentModifiers = 0;
    [downButtons removeAllObjects];
    [pressedKeys removeAllObjects];
    [downKeys removeAllObjects];
    for (NSWindow *win in windows.allValues) [viewOf(win).pendingKeys removeAllObjects];
}

bool GHAppsOwnKeyboard(void) { return appsCaptured; }

// Called with the input lock held. Capture is on the main thread, but a pause can
// release from another thread. Never wait for AppKit or call back into the bridge.
void gh_apps_keyboard_capture(bool captured) {
    if (appsCaptured == captured) return;
    appsCaptured = captured;
    // A new capture may beat the queued reset. Clear the old state before accepting input.
    if (NSThread.isMainThread) forgetGuestInput();
    else dispatch_async(dispatch_get_main_queue(), ^{
        if (!appsCaptured) forgetGuestInput();
    });
}

static BOOL captureGuestKeyboard(GHScreenCallbacks cb) {
    if (!appsCaptured && cb.on_capture_keyboard) cb.on_capture_keyboard(cb.ctx);
    return appsCaptured;
}

static void releaseGuestKeyboard(GHScreenCallbacks cb) {
    physicalModifiers = 0;
    // The desktop window has it, as during a UAC prompt, and gives it up by itself.
    if (!appsCaptured) return;
    if (cb.on_key) {
        for (NSNumber *n in downKeys.allObjects) cb.on_key(cb.ctx, n.unsignedShortValue, false, false);
    }
    if (cb.on_release_keyboard) cb.on_release_keyboard(cb.ctx, true);
}

// Keep the device bits until the bridge needs the corresponding family flags.
enum {
    ShiftSides = NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK,
    ControlSides = NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK,
    OptionSides = NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK,
};

static uint16_t modifierSides(NSEventModifierFlags flags, uint16_t changed) {
    static const struct { NSEventModifierFlags flag; uint16_t left, right, lcode, rcode; } families[] = {
        { NSEventModifierFlagShift,   NX_DEVICELSHIFTKEYMASK, NX_DEVICERSHIFTKEYMASK, 56, 60 },
        { NSEventModifierFlagControl, NX_DEVICELCTLKEYMASK,   NX_DEVICERCTLKEYMASK,   59, 62 },
        { NSEventModifierFlagOption,  NX_DEVICELALTKEYMASK,   NX_DEVICERALTKEYMASK,   58, 61 },
    };
    uint16_t result = 0;
    for (size_t i = 0; i < sizeof(families) / sizeof(*families); i++) {
        if (!(flags & families[i].flag)) continue;
        uint16_t mask = families[i].left | families[i].right;
        uint16_t sides = flags & mask;
        if (!sides) {
            // Some events carry only the family. Preserve the known side if possible.
            sides = physicalModifiers & mask;
            if (changed == families[i].lcode) sides ^= families[i].left;
            if (changed == families[i].rcode) sides ^= families[i].right;
        }
        result |= sides ?: families[i].left;
    }
    return result;
}

// Option alone belongs to AppKit. Keep an Alt sent for a click or Ctrl+Option until its own release.
static uint16_t typingModifiers(uint16_t sides) {
    return (sides & ControlSides) ? sides : sides & (~OptionSides | sentModifiers);
}

static NSWindow *keyOsmoseWindow(void) {
    if (!windows) return nil;
    NSWindow *w = NSApp.keyWindow;
    if (w && [windows.allValues containsObject:w]) return w;
    for (NSWindow *cand in windows.allValues) {
        if (cand.keyWindow) return cand;
    }
    return nil;
}

static void handleKeyUpFromMonitor(NSEvent *event) {
    if (!windows) return;
    // NSApplication swallows NSEventTypeKeyUp while Command is held before it reaches the key window.
    if (!(event.modifierFlags & NSEventModifierFlagCommand)) return;
    NSWindow *win = event.window ?: keyOsmoseWindow();
    GHCellView *view = ([win.contentView isKindOfClass:GHCellView.class]) ? (GHCellView *)win.contentView : nil;
    if (view) {
        [view handleKeyUp:event];
    } else if ([downKeys containsObject:@(event.keyCode)]) {
        GHCellView *any = viewOf(windows.allValues.firstObject);
        if (any) [any handleKeyUp:event];
    }
}

static void installKeyUpMonitor(void) {
    if (keyUpMonitor) return;
    keyUpMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyUp handler:^NSEvent *(NSEvent *ev) {
        handleKeyUpFromMonitor(ev);
        return ev;
    }];
}

static void removeKeyUpMonitor(void) {
    if (!keyUpMonitor) return;
    [NSEvent removeMonitor:keyUpMonitor];
    keyUpMonitor = nil;
}

static void updatePausedState(BOOL isPaused) {
    vmPaused = isPaused;
    for (NSWindow *win in windows.allValues) {
        GHCellView *v = viewOf(win);
        if (v.cell && ![v.cell[@"popup"] boolValue]) {
            win.title = windowTitle(v.cell, vmPaused);
        }
    }
    NSString *suffix = @" (Paused)";
    for (NSString *key in covered.allKeys) {
        NSString *title = covered[key];
        BOOL has = [title hasSuffix:suffix];
        if (vmPaused && !has) covered[key] = [title stringByAppendingString:suffix];
        else if (!vmPaused && has) covered[key] = [title substringToIndex:title.length - suffix.length];
    }
}

static BOOL wakeIfPaused(GHCellView *view, NSEvent *event) {
    if (!vmPaused || !windows || !view.cell || blocked || view.inLiveResize ||
        view.window.miniaturized || view.window.attachedSheet) return NO;
    if (event) physicalModifiers = modifierSides(event.modifierFlags, 0);
    if (!event || event.type != NSEventTypeKeyDown || !event.isARepeat) {
        gh_apps_action("wake", "", 0, 0);
    }
    return YES;
}

// An occluded layer can wait a second for a drawable on the one thread all windows share.
static void publishTargets(GHMetalPresenter *presenter, GHScreenCallbacks cb) {
    if (!windows || layingOut) return;
    NSMutableArray *targets = [NSMutableArray array];
    if (!blocked && !NSApp.hidden) {
        for (NSWindow *win in windows.allValues) {
            GHAppTarget *target = viewOf(win).target;
            if (target && win.visible && !win.miniaturized && win.onActiveSpace &&
                (win.occlusionState & NSWindowOcclusionStateVisible)) [targets addObject:target];
        }
    }
    presenter.appTargets = blocked ? nil : targets;
    if (cb.on_app_targets) cb.on_app_targets(cb.ctx, targets.count > 0);
}

static void placeWindows(NSArray<NSWindow *> *ordered);
static void rememberWindow(NSWindow *win);
static NSRect insideScreen(NSRect frame, NSRect area);
static void cancelBlur(void);

static void applyFocus(void) {
    NSWindow *win = wantedFocus;
    if (!win || win == lastFocus || !NSApp.active || suspended || blocked || layingOut ||
        !win.visible || win.miniaturized || !viewOf(win).target) return;
    GHCellView *view = viewOf(win);
    BOOL alreadyKey = win.keyWindow;
    view.syncing = YES;
    [win makeKeyAndOrderFront:nil];
    view.syncing = NO;
    if (win.keyWindow) {
        lastFocus = win;
        if (alreadyKey) {
            cancelBlur();
            [win makeFirstResponder:view];
            NSApp.applicationIconImage = dockIcon(view.icon);
            if (view.cb.on_window_key_changed) view.cb.on_window_key_changed(view.cb.ctx, !win.attachedSheet);
            captureGuestKeyboard(view.cb);
            [view tryDeliverPendingDrop];
        }
    }
}

static void watchVisibility(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        void (^changed)(NSNotification *) = ^(NSNotification *note) {
            (void)note;
            GHCellView *view = viewOf(windows.allValues.firstObject);
            if (view && !layingOut && !blocked && !NSApp.hidden) placeWindows(windows.allValues);
            if (view) publishTargets(view.presenter, view.cb);
            if (view && !layingOut) applyFocus();
        };
        for (NSNotificationName name in @[NSApplicationDidHideNotification, NSApplicationDidUnhideNotification])
            [NSNotificationCenter.defaultCenter addObserverForName:name object:NSApp
                queue:NSOperationQueue.mainQueue usingBlock:changed];
        [NSWorkspace.sharedWorkspace.notificationCenter addObserverForName:NSWorkspaceActiveSpaceDidChangeNotification
            object:nil queue:NSOperationQueue.mainQueue usingBlock:changed];
        [NSNotificationCenter.defaultCenter addObserverForName:NSApplicationDidBecomeActiveNotification
            object:NSApp queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) {
                (void)note;
                applyFocus();
            }];
        [NSNotificationCenter.defaultCenter addObserverForName:NSApplicationWillTerminateNotification
            object:NSApp queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) {
                (void)note;
                for (NSWindow *win in windows.allValues) rememberWindow(win);
            }];
    });
}

static void cancelBlur(void) { blurGen++; }

static void setConfirmedFocus(GHCellView *view) {
    confirmedFocusView = view;
    for (NSWindow *win in windows.allValues) {
        GHCellView *v = viewOf(win);
        BOOL want = (v == view);
        if (v.cell && [v.cell[@"focus"] boolValue] != want) {
            NSMutableDictionary *copy = [v.cell mutableCopy];
            copy[@"focus"] = @(want);
            v.cell = copy;
        }
    }
}

static void clearConfirmedFocus(void) { setConfirmedFocus(nil); }

static void scheduleBlur(void) {
    if (!windows || blocked || suspended) return;
    NSUInteger gen = ++blurGen;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 80 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
        if (blurGen != gen || !windows || blocked || suspended) return;
        if (!GHAppWindowFocused()) {
            clearConfirmedFocus();
            gh_apps_action("blur", "", 0, 0);
        }
    });
}

void GHAppsApplicationActiveChanged(BOOL active, GHScreenCallbacks cb) {
    if (!windows) return;
    if (!active) {
        clearConfirmedFocus();
        for (NSWindow *win in windows.allValues) {
            GHCellView *v = viewOf(win);
            [v clearPendingKeys];
            [v clearPendingDrop];
            [v discardMarked];
        }
        [hoveredCell clearHovered];
        releaseGuestKeyboard(cb);
        scheduleBlur();
        return;
    }
    cancelBlur();
    if (!blocked && !suspended) applyFocus();
    if (!blocked && !suspended && GHAppWindowFocused()) {
        GHCellView *v = viewOf(NSApp.keyWindow);
        [NSApp.keyWindow makeFirstResponder:v];
        captureGuestKeyboard(cb);
        if (![v hasConfirmedFocus]) [v requestFocus];
        __weak GHCellView *weakV = v;
        dispatch_async(dispatch_get_main_queue(), ^{ [weakV tryDeliverPendingDrop]; });
    }
}

static uint32_t scrollGesturePhases(NSEventPhase phase, NSEventPhase momentum) {
    if (phase & (NSEventPhaseBegan | NSEventPhaseMayBegin)) return 1;
    if ((phase & NSEventPhaseCancelled) ||
        (momentum & (NSEventPhaseEnded | NSEventPhaseCancelled))) return 2;
    return 0;
}

static int pinchSteps(double *rem, NSEventPhase phase, double delta) {
    if (phase & (NSEventPhaseBegan | NSEventPhaseMayBegin)) *rem = 0;
    int steps = 0;
    if (isfinite(delta) && delta != 0) {
        if (*rem != 0 && ((*rem > 0) != (delta > 0))) *rem = 0;
        *rem += delta;
        const double step = 0.08;
        steps = (int)trunc(*rem / step);
        if (steps != 0) {
            *rem -= steps * step;
            if (steps > 10) steps = 10;
            if (steps < -10) steps = -10;
        }
    }
    if (phase & (NSEventPhaseEnded | NSEventPhaseCancelled)) *rem = 0;
    return steps;
}

static unichar translateKeyCode(uint16_t keyCode, UInt32 mods, const UCKeyboardLayout *layout) {
    if (!layout) return 0;
    UInt32 dead = 0;
    UniChar buf[4] = {0};
    UniCharCount len = 0;
    OSStatus st = UCKeyTranslate(layout, keyCode, kUCKeyActionDown, mods, LMGetKbdType(),
                                 kUCKeyTranslateNoDeadKeysMask, &dead, 4, &len, buf);
    if (st != noErr || len != 1) return 0;
    return buf[0];
}

static const UCKeyboardLayout *layoutDataOf(TISInputSourceRef source) {
    if (!source) return NULL;
    CFDataRef data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
    return data ? (const UCKeyboardLayout *)CFDataGetBytePtr(data) : NULL;
}

static unichar ansiFallbackChar(uint16_t keyCode) {
    static const struct { uint16_t code; unichar ch; } table[] = {
        {0x00,'a'},{0x01,'s'},{0x02,'d'},{0x03,'f'},{0x04,'h'},{0x05,'g'},{0x06,'z'},
        {0x07,'x'},{0x08,'c'},{0x09,'v'},{0x0B,'b'},{0x0C,'q'},{0x0D,'w'},{0x0E,'e'},
        {0x0F,'r'},{0x10,'y'},{0x11,'t'},{0x1F,'o'},{0x20,'u'},{0x22,'i'},{0x23,'p'},
        {0x25,'l'},{0x26,'j'},{0x28,'k'},{0x2B,','},{0x2D,'n'},{0x2E,'m'},{0x30,'\t'},
        {0x32,'`'},
    };
    for (size_t i = 0; i < sizeof(table) / sizeof(table[0]); i++) {
        if (table[i].code == keyCode) return table[i].ch;
    }
    return 0;
}

static unichar shortcutChar(NSEvent *event, const UCKeyboardLayout *asciiLayoutOverride) {
    NSString *ign = event.charactersIgnoringModifiers.lowercaseString;
    if (ign.length == 1) {
        unichar c = [ign characterAtIndex:0];
        if ((c >= 'a' && c <= 'z') || c == ',' || c == '`' || c == '\t') return c;
    }
    const UCKeyboardLayout *layout = asciiLayoutOverride;
    TISInputSourceRef owned = NULL;
    if (!layout) {
        owned = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
        layout = layoutDataOf(owned);
    }
    unichar c = translateKeyCode(event.keyCode, 0, layout);
    if (owned) CFRelease(owned);
    if (c >= 'A' && c <= 'Z') c = (unichar)(c + ('a' - 'A'));
    if ((c >= 'a' && c <= 'z') || c == ',' || c == '`' || c == '\t') return c;
    return ansiFallbackChar(event.keyCode);
}

static uint16_t keyCodeForShortcutChar(unichar ch, const UCKeyboardLayout *asciiLayoutOverride) {
    if (ch >= 'A' && ch <= 'Z') ch = (unichar)(ch + ('a' - 'A'));
    const UCKeyboardLayout *layout = asciiLayoutOverride;
    TISInputSourceRef owned = NULL;
    if (!layout) {
        owned = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
        layout = layoutDataOf(owned);
    }
    uint16_t found = 0xFFFF;
    if (layout) {
        for (uint16_t code = 0; code < 0x36; code++) {
            unichar c = translateKeyCode(code, 0, layout);
            if (c >= 'A' && c <= 'Z') c = (unichar)(c + ('a' - 'A'));
            if (c == ch) { found = code; break; }
        }
    }
    if (owned) CFRelease(owned);
    if (found != 0xFFFF) return found;
    for (uint16_t code = 0; code < 0x36; code++) {
        if (ansiFallbackChar(code) == ch) return code;
    }
    return 0xFFFF;
}

static BOOL isInputMethodActive(void) {
    TISInputSourceRef src = TISCopyCurrentKeyboardInputSource();
    if (!src) return NO;
    CFStringRef type = TISGetInputSourceProperty(src, kTISPropertyInputSourceType);
    BOOL ime = type && CFEqual(type, kTISTypeKeyboardInputMode);
    CFRelease(src);
    return ime;
}

static BOOL isPrintableText(NSString *text) {
    if (!text.length || text.length > 4096) return NO;
    for (NSUInteger i = 0; i < text.length; i++) {
        unichar c = [text characterAtIndex:i];
        if (c < 0x20 || c == 0x7F || (c >= 0x80 && c <= 0x9F)) return NO;
        if (c >= 0xD800 && c <= 0xDBFF) {
            if (i + 1 >= text.length) return NO;
            unichar lo = [text characterAtIndex:i + 1];
            if (lo < 0xDC00 || lo > 0xDFFF) return NO;
            i++;
        } else if (c >= 0xDC00 && c <= 0xDFFF) {
            return NO;
        }
    }
    return YES;
}

static void sendTextChunks(NSString *cellId, NSString *text) {
    NSString *prefix = cellId.length ? [cellId stringByAppendingString:@"\n"] : @"\n";
    NSUInteger offset = 0, total = text.length;
    while (offset < total) {
        NSUInteger len = MIN((NSUInteger)128, total - offset);
        // Never split a UTF-16 surrogate pair across chunks.
        if (len < total - offset) {
            unichar last = [text characterAtIndex:offset + len - 1];
            if (last >= 0xD800 && last <= 0xDBFF) len--;
        }
        if (len == 0) break;
        NSString *chunk = [text substringWithRange:NSMakeRange(offset, len)];
        NSString *payload = [prefix stringByAppendingString:chunk];
        if (payload.UTF8String) gh_apps_action("text", payload.UTF8String, 0, 0);
        offset += len;
    }
}

@implementation GHCellView
- (instancetype)initWithFrame:(NSRect)frame {
    self = [super initWithFrame:frame];
    if (self) {
        [self updateTrackingAreas];
        [self registerForDraggedTypes:@[NSPasteboardTypeFileURL]];
    }
    return self;
}
- (void)setNote:(NSString *)note {
    if (!note.length) {
        _notePill.hidden = YES;
        if (noteCell == self) noteCell = nil;
        return;
    }
    if (!_notePill) {
        _notePill = [[GHNotePillView alloc] initWithFrame:NSZeroRect];
        _notePill.translatesAutoresizingMaskIntoConstraints = NO;
        _notePill.wantsLayer = YES;
        _notePill.layer.backgroundColor = [NSColor colorWithWhite:0 alpha:0.82].CGColor;
        _notePill.layer.cornerRadius = 15;
        _notePill.layer.zPosition = 2;
        _noteLabel = [NSTextField labelWithString:@""];
        _noteLabel.font = [NSFont systemFontOfSize:13 weight:NSFontWeightSemibold];
        _noteLabel.textColor = NSColor.whiteColor;
        _noteLabel.lineBreakMode = NSLineBreakByWordWrapping;
        _noteLabel.maximumNumberOfLines = 0;
        _noteLabel.translatesAutoresizingMaskIntoConstraints = NO;
        [_notePill addSubview:_noteLabel];
        [self addSubview:_notePill];
        [NSLayoutConstraint activateConstraints:@[
            [_noteLabel.topAnchor constraintEqualToAnchor:_notePill.topAnchor constant:6],
            [_noteLabel.bottomAnchor constraintEqualToAnchor:_notePill.bottomAnchor constant:-6],
            [_noteLabel.leadingAnchor constraintEqualToAnchor:_notePill.leadingAnchor constant:14],
            [_noteLabel.trailingAnchor constraintEqualToAnchor:_notePill.trailingAnchor constant:-14],
            [_notePill.topAnchor constraintEqualToAnchor:self.topAnchor constant:14],
            [_notePill.centerXAnchor constraintEqualToAnchor:self.centerXAnchor],
            [_notePill.widthAnchor constraintLessThanOrEqualToAnchor:self.widthAnchor constant:-24],
        ]];
    }
    _noteLabel.stringValue = note;
    _notePill.hidden = NO;
}
- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }

- (double)cursorScale {
    return (_ratio >= 1 && _ratio <= 5) ? (1.0 / _ratio) : 1.0;
}

- (BOOL)cursorInsideAtPoint:(NSPoint)p {
    if (!windows || !_cell || blocked || suspended || self.inLiveResize ||
        self.window.miniaturized || !self.window.visible || self.window.attachedSheet) return NO;
    NSRect b = self.bounds;
    if (!NSPointInRect(p, b)) return NO;
    if (![_cell[@"popup"] boolValue] && [_cell[@"resizable"] boolValue]) {
        const CGFloat margin = 4.0;
        if (p.x < margin || p.x > b.size.width - margin || p.y > b.size.height - margin) return NO;
    }
    return YES;
}

- (void)updateHoveredAtPoint:(NSPoint)p {
    BOOL inside = [self cursorInsideAtPoint:p];
    if (inside) {
        hoveredCell = self;
        if (_cb.on_pointer_inside) _cb.on_pointer_inside(_cb.ctx, true, [self cursorScale], 0);
    } else if (hoveredCell == self) {
        hoveredCell = nil;
        if (_cb.on_pointer_inside) _cb.on_pointer_inside(_cb.ctx, false, 1.0, 0);
    }
}

- (void)clearHovered {
    if (hoveredCell != self) return;
    hoveredCell = nil;
    if (_cb.on_pointer_inside) _cb.on_pointer_inside(_cb.ctx, false, 1.0, 0);
}

- (void)setRatio:(double)ratio {
    BOOL changed = fabs(_ratio - ratio) > 0.001;
    _ratio = ratio;
    if (changed && hoveredCell == self && _cb.on_pointer_inside) {
        _cb.on_pointer_inside(_cb.ctx, true, [self cursorScale], 0);
    }
}

- (void)setCell:(NSDictionary *)cell {
    _cell = [cell copy];
    if (!_cell || [_cell[@"popup"] boolValue] ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"]) {
        [self clearPendingDrop];
        [self discardMarked];
        [self clearHovered];
        [self setNote:nil];
    }
    if (!_cell) {
        _pinchRemainder = 0;
    }
}

- (void)discardMarked {
    if (_markedText.length) [self.inputContext discardMarkedText];
    [self unmarkText];
}

- (void)updateMarkedPill {
    if (!_markedText.length) {
        _markedPill.hidden = YES;
        return;
    }
    if (!_markedPill) {
        _markedPill = [NSTextField labelWithString:@""];
        _markedPill.font = [NSFont systemFontOfSize:13 weight:NSFontWeightMedium];
        _markedPill.textColor = NSColor.whiteColor;
        _markedPill.backgroundColor = [NSColor colorWithWhite:0 alpha:0.78];
        _markedPill.drawsBackground = YES;
        _markedPill.wantsLayer = YES;
        _markedPill.layer.cornerRadius = 6;
        _markedPill.layer.masksToBounds = YES;
        _markedPill.layer.zPosition = 2;
        [self addSubview:_markedPill];
    }
    _markedPill.stringValue = [NSString stringWithFormat:@" %@ ", _markedText];
    [_markedPill sizeToFit];
    NSSize sz = _markedPill.frame.size;
    _markedPill.frame = NSMakeRect(12, MAX(8, self.bounds.size.height - sz.height - 12), sz.width, sz.height);
    _markedPill.hidden = NO;
}

- (void)viewWillMoveToWindow:(NSWindow *)newWindow {
    if (!newWindow) [self clearHovered];
    [super viewWillMoveToWindow:newWindow];
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    for (NSTrackingArea *ta in self.trackingAreas) [self removeTrackingArea:ta];
    NSTrackingAreaOptions opts = NSTrackingMouseEnteredAndExited | NSTrackingCursorUpdate |
        NSTrackingActiveInActiveApp | NSTrackingInVisibleRect;
    [self addTrackingArea:[[NSTrackingArea alloc] initWithRect:NSZeroRect options:opts owner:self userInfo:nil]];
}

- (void)mouseEntered:(NSEvent *)event {
    [self updateHoveredAtPoint:[self convertPoint:event.locationInWindow fromView:nil]];
}

- (void)mouseExited:(NSEvent *)event {
    [self clearHovered];
}

- (void)cursorUpdate:(NSEvent *)event {
    (void)event;
    if (hoveredCell != self || !windows || !_cell || blocked || suspended || self.inLiveResize) {
        [[NSCursor arrowCursor] set];
        return;
    }
    GHScreenView *host = cursorHost;
    if (host.cursorAppearance == GH_CURSOR_HIDDEN && host.hiddenCursor) [host.hiddenCursor set];
    else if (host.cursorAppearance == GH_CURSOR_GUEST_HARDWARE && host.cachedGuestCursor) [host.cachedGuestCursor set];
    else [[NSCursor arrowCursor] set];
}

- (void)layout {
    [super layout];
    [self sizePicture];
    if (_markedPill && !_markedPill.hidden) [self updateMarkedPill];
}

// Keep the crop's proportions until Windows sends a picture of the new size.
- (void)sizePicture {
    NSDictionary *crop = _cell[@"cell"];
    CGSize size = self.bounds.size;
    CGFloat backing = self.window.backingScaleFactor ?: 1;
    CGFloat w = MAX(1, [crop[@"w"] doubleValue]), h = MAX(1, [crop[@"h"] doubleValue]);
    CGFloat scale = MIN(1, MIN(round(size.width * backing) / w, round(size.height * backing) / h));
    scale = MIN(scale, MIN(8192 / w, 8192 / h));
    scale = MIN(scale, sqrt((5120.0 * 2880) / (w * h)));
    CGSize draw = CGSizeMake(MAX(1, floor(w * scale)), MAX(1, floor(h * scale)));
    BOOL changed = !CGSizeEqualToSize(_picture.drawableSize, draw) || _picture.contentsScale != backing;
    _picture.contentsScale = backing;
    _picture.frame = self.bounds;
    _picture.drawableSize = draw;
    if (changed && !layingOut && _target && _cb.on_app_targets && [_presenter.appTargets containsObject:_target])
        _cb.on_app_targets(_cb.ctx, true);
}

- (void)viewDidChangeBackingProperties {
    [super viewDidChangeBackingProperties];
    self.needsLayout = YES;
}

static BOOL buttonUp(NSEventType type) {
    return type == NSEventTypeLeftMouseUp || type == NSEventTypeRightMouseUp || type == NSEventTypeOtherMouseUp;
}
- (void)releaseButton:(NSInteger)button {
    if (!downButtons[@(button)]) return;
    [downButtons removeObjectForKey:@(button)];
    if (_cb.on_mouse_button) _cb.on_mouse_button(_cb.ctx, (int)button, false);
    // A first click can finish before activation. No key window will see the modifier ups.
    if (!downButtons.count && (!NSApp.active || !keyOsmoseWindow())) [self syncModifiers:0];
}
- (void)releaseButtons {
    for (NSNumber *button in [downButtons allKeysForObject:self]) [self releaseButton:button.integerValue];
}
- (NSArray<GHQueuedInput *> *)takePendingInput {
    NSArray<GHQueuedInput *> *queue = _pendingKeys;
    _pendingKeys = nil;
    _pendingKeysOverflow = NO;
    return queue;
}
- (void)clearPendingKeys {
    // A focus click can already be down when typing starts to queue.
    for (GHQueuedInput *input in [self takePendingInput]) {
        if (buttonUp(input.event.type)) [self releaseButton:input.event.buttonNumber];
    }
}
- (void)queueInput:(NSEvent *)event {
    GHQueuedInput *input = [GHQueuedInput new];
    input.event = event;
    input.modifiers = physicalModifiers;
    [_pendingKeys addObject:input];
    if (_pendingKeys.count > 64) {
        [self clearPendingKeys];
        _pendingKeysOverflow = YES;
    }
}
- (void)clearPendingDrop {
    _pendingDrop = nil;
    _pendingDropGen++;
}
- (BOOL)canAcceptDropBoard:(NSPasteboard *)board source:(id)source mask:(NSDragOperation)mask {
    if (!windows || !_cell || blocked || suspended || [_cell[@"popup"] boolValue] ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"] ||
        self.inLiveResize || self.window.miniaturized || !self.window.visible || self.window.attachedSheet) return NO;
    if (source == self || !(mask & NSDragOperationCopy) || !_cb.on_drop_files ||
        ![board.types containsObject:NSPasteboardTypeFileURL]) return NO;
    return YES;
}
- (BOOL)hasConfirmedFocus {
    return windows && _cell && !blocked && !suspended &&
           ![_cell[@"popup"] boolValue] &&
           ![_cell[@"state"] isEqual:@"covered"] &&
           ![_cell[@"state"] isEqual:@"minimized"] &&
           confirmedFocusView == self;
}
- (BOOL)deliverPendingDropWhenReady:(BOOL)hostFocused {
    if (!_pendingDrop) return NO;
    if (!windows || !_cell || blocked || suspended || [_cell[@"popup"] boolValue] ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"] ||
        self.inLiveResize || self.window.miniaturized || !self.window.visible || self.window.attachedSheet) {
        [self clearPendingDrop];
        return NO;
    }
    if (!hostFocused || ![self hasConfirmedFocus]) return NO;
    NSString *json = _pendingDrop;
    [self clearPendingDrop];
    if (_cb.on_window_key_changed) _cb.on_window_key_changed(_cb.ctx, true);
    noteCell = self;
    if (_cb.on_drop_files) _cb.on_drop_files(_cb.ctx, json.UTF8String);
    return YES;
}
- (void)tryDeliverPendingDrop {
    [self deliverPendingDropWhenReady:(NSApp.active && self.window.keyWindow)];
}
- (BOOL)dropFromBoard:(NSPasteboard *)board source:(id)source mask:(NSDragOperation)mask {
    if (![self canAcceptDropBoard:board source:source mask:mask]) return NO;
    NSArray<NSURL *> *urls = GHDroppedFileURLsFromPasteboard(board);
    if (!urls.count) return NO;
    NSMutableArray<NSString *> *paths = [NSMutableArray arrayWithCapacity:urls.count];
    for (NSURL *u in urls) [paths addObject:u.path];
    NSData *json = [NSJSONSerialization dataWithJSONObject:paths options:0 error:nil];
    if (!json) return NO;
    NSString *s = [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
    if (!s) return NO;
    cancelBlur();
    _pendingDrop = s;
    NSUInteger gen = ++_pendingDropGen;
    __weak GHCellView *weakSelf = self;
    // Wait for macOS activation and Windows focus confirmation; never fire a stale drop later.
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 1500 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
        GHCellView *v = weakSelf;
        if (v && v.pendingDropGen == gen) [v clearPendingDrop];
    });
    [self activateForInput];
    dispatch_async(dispatch_get_main_queue(), ^{ [weakSelf tryDeliverPendingDrop]; });
    return YES;
}
- (NSDragOperation)draggingEntered:(id<NSDraggingInfo>)sender {
    return [self canAcceptDropBoard:sender.draggingPasteboard source:sender.draggingSource
                               mask:sender.draggingSourceOperationMask]
        ? NSDragOperationCopy : NSDragOperationNone;
}
- (BOOL)performDragOperation:(id<NSDraggingInfo>)sender {
    return [self dropFromBoard:sender.draggingPasteboard source:sender.draggingSource
                          mask:sender.draggingSourceOperationMask];
}

// AppKit can already have made this window key while another Windows app
// still owns the keyboard. A click or Dock selection must also cover that case.
- (void)requestFocus {
    if (!windows || !_cell || blocked || suspended || [_cell[@"popup"] boolValue] || _pendingKeys || _pendingKeysOverflow) return;
    clearConfirmedFocus();
    _pendingKeys = [NSMutableArray array];
    NSUInteger gen = ++_pendingKeysGen;
    __weak GHCellView *view = self;
    // The helper gives up after 800 ms. Never replay a failed handoff later.
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        if (view && view.pendingKeysGen == gen) [view clearPendingKeys];
    });
    ask(@"focus", _cell[@"id"]);
}
- (void)activateForInput {
    if (!windows || !_cell || blocked || suspended) return;
    NSWindow *win = self.window;
    BOOL popup = [_cell[@"popup"] boolValue];
    if (!popup) wantedFocus = win;
    if (!NSApp.active) [NSApp activate];
    if (popup) return;
    if (win.miniaturized) [win deminiaturize:nil];
    [win makeKeyAndOrderFront:nil];
    if (win.keyWindow) lastFocus = win;
    [win makeFirstResponder:self];
    if (![self hasConfirmedFocus] || [_cell[@"state"] isEqual:@"covered"]) [self requestFocus];
}
- (BOOL)resignFirstResponder {
    [self clearPendingKeys];
    [self discardMarked];
    releaseGuestKeyboard(_cb);
    return YES;
}
- (void)windowDidBecomeKey:(NSNotification *)note {
    (void)note;
    if (!windows || !_cell || blocked || suspended || layingOut) return;
    cancelBlur();
    if (!_syncing) {
        wantedFocus = self.window;
        lastFocus = self.window;
    }
    [self.window makeFirstResponder:self];
    if (!_syncing) [self requestFocus];
    NSApp.applicationIconImage = dockIcon(_icon);
    if (_cb.on_window_key_changed) _cb.on_window_key_changed(_cb.ctx, NSApp.active && self.window.keyWindow && !self.window.attachedSheet);
    captureGuestKeyboard(_cb);
    [self tryDeliverPendingDrop];
}
- (void)windowDidResignKey:(NSNotification *)note {
    (void)note;
    if (confirmedFocusView == self) clearConfirmedFocus();
    [self clearPendingKeys];
    BOOL hadDrop = _pendingDrop != nil;
    [self clearPendingDrop];
    if (hadDrop) showLocalNote(@"The drop target changed");
    [self discardMarked];
    if (lastFocus == self.window) lastFocus = nil;
    releaseGuestKeyboard(_cb);
    // This can come after the desktop window has become key.
    if (_cb.on_window_key_changed && !cursorHost.window.keyWindow) _cb.on_window_key_changed(_cb.ctx, false);
    if (windows && _cell && !layingOut) scheduleBlur();
}
- (void)windowWillBeginSheet:(NSNotification *)note {
    (void)note;
    if (confirmedFocusView == self) clearConfirmedFocus();
    [self clearPendingKeys];
    [self clearPendingDrop];
    [self discardMarked];
    [self clearHovered];
    releaseGuestKeyboard(_cb);
    if (_cb.on_window_key_changed) _cb.on_window_key_changed(_cb.ctx, false);
    if (windows && _cell) scheduleBlur();
}
- (void)windowDidEndSheet:(NSNotification *)note {
    (void)note;
    if (!windows || !_cell || blocked || suspended) return;
    if (NSApp.active && self.window.keyWindow && !self.window.attachedSheet) {
        cancelBlur();
        [self.window makeFirstResponder:self];
        if (_cb.on_window_key_changed) _cb.on_window_key_changed(_cb.ctx, true);
        captureGuestKeyboard(_cb);
        if (![self hasConfirmedFocus]) [self requestFocus];
    }
}
- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    [self discardMarked];
    ask(@"close", _cell[@"id"]);
    return NO; // An unsaved document can still ask a question.
}
- (void)windowWillMiniaturize:(NSNotification *)note {
    (void)note;
    [self releaseButtons];
    [self clearPendingDrop];
    [self discardMarked];
    [self clearHovered];
    [self setNote:nil];
    if (confirmedFocusView == self) clearConfirmedFocus();
    if (lastFocus == self.window) lastFocus = nil;
    if (!_syncing) ask(@"minimize", _cell[@"id"]);
}
- (void)windowWillStartLiveResize:(NSNotification *)note {
    (void)note;
    [self clearHovered];
    [self clearPendingDrop];
    [self discardMarked];
}
- (void)windowDidChangeOcclusionState:(NSNotification *)note {
    (void)note;
    if (_cell) publishTargets(_presenter, _cb);
}
- (void)windowDidMiniaturize:(NSNotification *)note {
    [self windowDidChangeOcclusionState:note];
}
- (void)windowDidDeminiaturize:(NSNotification *)note {
    [self windowDidChangeOcclusionState:note];
    // The Dock's animation ends long after `syncing`. Asked for again, Windows would move its focus here.
    if (!_syncing && !_windowsRestored) {
        clearConfirmedFocus();
        ask(@"restore", _cell[@"id"]);
    }
    _windowsRestored = NO;
}
- (void)windowDidResize:(NSNotification *)note {
    (void)note;
    if (!_syncing && !self.inLiveResize) [self sendSize];
}
- (void)viewDidEndLiveResize {
    [super viewDidEndLiveResize];
    [self sendSize];
}
- (void)fitGuestSize {
    if (self.inLiveResize || _ratio < 1 || !_cell || _resizeTimer.valid) return;
    NSDictionary *crop = _cell[@"cell"];
    NSSize size = NSMakeSize([crop[@"w"] doubleValue] / _ratio, [crop[@"h"] doubleValue] / _ratio);
    if (size.width < 1 || size.height < 1 || size.width > 8192 || size.height > 8192) return;
    NSWindow *win = self.window;
    NSRect area = win.screen.visibleFrame;
    if (_positioned && !NSIsEmptyRect(area)) {
        NSSize available = [win contentRectForFrameRect:area].size;
        CGFloat fit = MIN(1, MIN(available.width / size.width, available.height / size.height));
        size = NSMakeSize(size.width * fit, size.height * fit);
    }
    if (fabs(size.width - self.bounds.size.width) < 1 && fabs(size.height - self.bounds.size.height) < 1) return;
    NSRect frame = [win frameRectForContentRect:(NSRect){NSZeroPoint, size}];
    frame.origin = NSMakePoint(NSMinX(win.frame), NSMaxY(win.frame) - frame.size.height);
    if (_positioned && !NSIsEmptyRect(area)) frame = insideScreen(frame, area);
    BOOL syncing = _syncing;
    _syncing = YES;
    [win setFrame:frame display:NO];
    [self sizePicture];
    _syncing = syncing;
}
- (void)sendSize {
    if (_syncing || _ratio < 1 || ![_cell[@"resizable"] boolValue] || [_cell[@"popup"] boolValue]) return;
    CGSize size = self.bounds.size;
    [_resizeTimer invalidate];
    // The helper waits one second. Refusing the size need not produce another layout.
    __weak GHCellView *view = self;
    _resizeTimer = [NSTimer scheduledTimerWithTimeInterval:1.2 repeats:NO block:^(NSTimer *timer) {
        GHCellView *current = view;
        if (current.resizeTimer != timer) return;
        current.resizeTimer = nil;
        [current fitGuestSize];
    }];
    gh_apps_action("resize", [_cell[@"id"] UTF8String], round(size.width * _ratio), round(size.height * _ratio));
}

- (NSRect)shownPictureRect {
    NSRect b = self.bounds;
    NSDictionary *crop = _cell[@"cell"];
    CGFloat cw = [crop[@"w"] doubleValue], ch = [crop[@"h"] doubleValue];
    if (cw <= 0 || ch <= 0 || b.size.width <= 0 || b.size.height <= 0) return b;
    CGFloat scale = MIN(b.size.width / cw, b.size.height / ch);
    CGFloat w = cw * scale, h = ch * scale;
    return NSMakeRect(b.origin.x + (b.size.width - w) * 0.5,
                      b.origin.y + (b.size.height - h) * 0.5, w, h);
}
- (void)point:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended) return;
    NSRect shown = [self shownPictureRect];
    if (shown.size.width <= 0 || shown.size.height <= 0) return;
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    gh_apps_point(_cb.ctx, [_cell[@"id"] UTF8String],
                  p.x - shown.origin.x, p.y - shown.origin.y,
                  shown.size.width, shown.size.height);
}
- (void)mouseMoved:(NSEvent *)event {
    [self updateHoveredAtPoint:[self convertPoint:event.locationInWindow fromView:nil]];
    [self point:event];
}
- (void)mouseDragged:(NSEvent *)event {
    if (!_pendingKeys.count) { [self point:event]; return; }
    physicalModifiers = modifierSides(event.modifierFlags, 0);
    // A long drag must not fill the focus queue.
    if (_pendingKeys.lastObject.event.type == event.type) [_pendingKeys removeLastObject];
    [self queueInput:event];
}
- (void)rightMouseDragged:(NSEvent *)event { [self mouseDragged:event]; }
- (void)otherMouseDragged:(NSEvent *)event { [self mouseDragged:event]; }
- (void)syncModifiers:(uint16_t)sides {
    if (sides == sentModifiers || !_cb.on_flags_changed) return;
    NSEventModifierFlags flags = sides;
    if (sides & ShiftSides) flags |= NSEventModifierFlagShift;
    if (sides & ControlSides) flags |= NSEventModifierFlagControl;
    if (sides & OptionSides) flags |= NSEventModifierFlagOption;
    sentModifiers = sides;
    _cb.on_flags_changed(_cb.ctx, 0xFFFF, flags);
}
- (void)sendButton:(NSEvent *)event {
    NSInteger button = event.buttonNumber;
    BOOL up = buttonUp(event.type);
    if (up && !downButtons[@(button)]) return;
    [self syncModifiers:up ? typingModifiers(physicalModifiers) : physicalModifiers];
    [self point:event];
    if (up) [self releaseButton:button];
    else if (_cb.on_mouse_button) {
        downButtons[@(button)] = self;
        _cb.on_mouse_button(_cb.ctx, (int)button, true);
    }
}
- (void)button:(NSEvent *)event {
    BOOL down = !buttonUp(event.type);
    if (down && wakeIfPaused(self, event)) return;
    if (!down && _pendingKeys.count) {
        physicalModifiers = modifierSides(event.modifierFlags, 0);
        [self queueInput:event];
        return;
    }
    if (!windows || !_cell || blocked || suspended || self.inLiveResize ||
        self.window.miniaturized || self.window.attachedSheet) {
        if (!down && downButtons[@(event.buttonNumber)] == self) {
            [self syncModifiers:sentModifiers & modifierSides(event.modifierFlags, 0)];
            [self releaseButton:event.buttonNumber];
        }
        return;
    }
    if (down) {
        cancelPendingDropsWithReason(self, @"The drop target changed");
        [self activateForInput];
        if (!captureGuestKeyboard(_cb)) return;
    }
    physicalModifiers = modifierSides(event.modifierFlags, 0);
    // A first click still focuses immediately. A later one must not pass waiting keystrokes.
    if (_pendingKeys.count) [self queueInput:event];
    else [self sendButton:event];
}
- (void)mouseDown:(NSEvent *)event { [self button:event]; }
- (void)mouseUp:(NSEvent *)event { [self button:event]; }
- (void)rightMouseDown:(NSEvent *)event { [self button:event]; }
- (void)rightMouseUp:(NSEvent *)event { [self button:event]; }
- (void)otherMouseDown:(NSEvent *)event { [self button:event]; }
- (void)otherMouseUp:(NSEvent *)event { [self button:event]; }
- (void)scrollWheel:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended || self.inLiveResize ||
        self.window.miniaturized || self.window.attachedSheet ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"]) return;
    [self point:event];
    if (_cb.on_scroll) _cb.on_scroll(_cb.ctx, event.scrollingDeltaX, event.scrollingDeltaY, event.hasPreciseScrollingDeltas,
        scrollGesturePhases(event.phase, event.momentumPhase));
}
- (void)magnifyWithEvent:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended || self.inLiveResize ||
        self.window.miniaturized || self.window.attachedSheet ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"]) return;
    double rem = _pinchRemainder;
    int steps = pinchSteps(&rem, event.phase, event.magnification);
    _pinchRemainder = rem;
    if (steps != 0) {
        [self point:event];
        if (_cb.on_scroll) _cb.on_scroll(_cb.ctx, 0, steps, false, 3);
    }
}
- (BOOL)canType {
    return windows && _cell && !blocked && !suspended && ![_cell[@"popup"] boolValue] &&
        !self.inLiveResize && !self.window.miniaturized && !self.window.attachedSheet &&
        self.window.keyWindow && self.window.firstResponder == self &&
        ![_cell[@"state"] isEqual:@"covered"] && ![_cell[@"state"] isEqual:@"minimized"];
}
- (BOOL)hasQueuedKeyDown:(uint16_t)code {
    for (GHQueuedInput *input in _pendingKeys.reverseObjectEnumerator) {
        NSEvent *ev = input.event;
        if ((ev.type == NSEventTypeKeyDown || ev.type == NSEventTypeKeyUp) && ev.keyCode == code)
            return ev.type == NSEventTypeKeyDown;
    }
    return NO;
}
- (BOOL)ignoreRepeat:(NSEvent *)event {
    if (!event.isARepeat) return NO;
    if (!appsCaptured) return YES;
    // A discarded queue cannot authorize a new press, even if focus is later granted.
    return [self hasConfirmedFocus] ? ![pressedKeys containsObject:@(event.keyCode)]
                                    : ![self hasQueuedKeyDown:event.keyCode];
}
- (BOOL)deferKey:(NSEvent *)event {
    if (![self canType] || !captureGuestKeyboard(_cb)) return YES;
    physicalModifiers = modifierSides(event.modifierFlags, 0);
    if ([self hasConfirmedFocus]) {
        if (event.type == NSEventTypeKeyDown) [pressedKeys addObject:@(event.keyCode)];
        return NO;
    }
    if (_pendingKeysOverflow) return YES;
    [self requestFocus];
    [self queueInput:event];
    return YES;
}
- (void)acceptFocus {
    if (![self hasConfirmedFocus]) return;
    [self tryDeliverPendingDrop];
    if (![self canType]) { [self clearPendingKeys]; return; }
    if (_pendingKeys && !captureGuestKeyboard(_cb)) { [self clearPendingKeys]; return; }
    NSArray<GHQueuedInput *> *queue = [self takePendingInput];
    if (!queue) return;
    uint16_t current = physicalModifiers;
    for (GHQueuedInput *input in queue) {
        NSEvent *event = input.event;
        physicalModifiers = input.modifiers;
        switch (event.type) {
            case NSEventTypeFlagsChanged: [self flagsChanged:event]; break;
            case NSEventTypeKeyUp: [self keyUp:event]; break;
            case NSEventTypeKeyDown:
                if (![self performKeyEquivalent:event]) [self keyDown:event];
                break;
            case NSEventTypeLeftMouseDragged:
            case NSEventTypeRightMouseDragged:
            case NSEventTypeOtherMouseDragged:
                [self syncModifiers:typingModifiers(input.modifiers)];
                [self point:event];
                break;
            default: [self sendButton:event]; break;
        }
    }
    physicalModifiers = current;
    [self syncModifiers:typingModifiers(current)];
}
- (void)sendChordCtrl:(BOOL)ctrl shift:(BOOL)shift key:(uint16_t)code restoreFlags:(NSEventModifierFlags)flags {
    if (code == 0xFFFF || ![self canType] || ![self hasConfirmedFocus] || !captureGuestKeyboard(_cb)) return;
    [self discardMarked];
    uint16_t restore = typingModifiers(modifierSides(flags, 0));
    uint16_t want = 0;
    if (ctrl) want |= (restore & ControlSides) ?: NX_DEVICELCTLKEYMASK;
    if (shift) want |= (restore & ShiftSides) ?: NX_DEVICELSHIFTKEYMASK;
    [self syncModifiers:want];
    if (_cb.on_key) {
        _cb.on_key(_cb.ctx, code, true, false);
        _cb.on_key(_cb.ctx, code, false, false);
    }
    [downKeys removeObject:@(code)];
    [self syncModifiers:restore];
}

- (void)sendMenuShortcut:(unichar)ch {
    if (![self canType] || ![self hasConfirmedFocus]) return;
    uint16_t code = keyCodeForShortcutChar(ch, NULL);
    if (code == 0xFFFF) return;
    cancelPendingDropsWithReason(self, @"The drop target changed");
    [self sendChordCtrl:YES shift:NO key:code restoreFlags:NSEvent.modifierFlags];
}

// NSTextInputClient: handles Mac Option characters, dead keys and macOS input methods.
- (void)insertText:(id)string replacementRange:(NSRange)replacementRange {
    (void)replacementRange;
    NSString *text = [string isKindOfClass:NSAttributedString.class] ? [(NSAttributedString *)string string] : string;
    _markedText = nil;
    _markedSelectedRange = NSMakeRange(NSNotFound, 0);
    [self updateMarkedPill];
    if (![self canType] || ![self hasConfirmedFocus]) return;
    if ([text isKindOfClass:NSString.class] && isPrintableText(text)) {
        cancelPendingDropsWithReason(self, @"The drop target changed");
        _textInserted = YES;
        [self syncModifiers:physicalModifiers & ~OptionSides];
        sendTextChunks(_cell[@"id"], text);
    }
}
- (void)setMarkedText:(id)string selectedRange:(NSRange)selectedRange replacementRange:(NSRange)replacementRange {
    (void)replacementRange;
    if (![self canType]) { [self unmarkText]; return; }
    NSString *text = [string isKindOfClass:NSAttributedString.class] ? [(NSAttributedString *)string string] : string;
    _markedText = ([text isKindOfClass:NSString.class] && text.length) ? [text copy] : nil;
    _markedSelectedRange = _markedText ? selectedRange : NSMakeRange(NSNotFound, 0);
    [self updateMarkedPill];
}
- (void)unmarkText {
    _markedText = nil;
    _markedSelectedRange = NSMakeRange(NSNotFound, 0);
    [self updateMarkedPill];
}
- (NSRange)selectedRange { return NSMakeRange(0, 0); }
- (NSRange)markedRange {
    return _markedText.length ? NSMakeRange(0, _markedText.length) : NSMakeRange(NSNotFound, 0);
}
- (BOOL)hasMarkedText { return _markedText.length > 0; }
- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)range actualRange:(NSRangePointer)actualRange {
    (void)range; (void)actualRange; return nil;
}
- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText { return @[]; }
- (NSRect)firstRectForCharacterRange:(NSRange)range actualRange:(NSRangePointer)actualRange {
    (void)range;
    if (actualRange) *actualRange = NSMakeRange(0, 0);
    NSRect local = NSMakeRect(16, MAX(0, self.bounds.size.height - 32), 1, 20);
    return [self.window convertRectToScreen:[self convertRect:local toView:nil]];
}
- (NSUInteger)characterIndexForPoint:(NSPoint)point { (void)point; return NSNotFound; }
- (void)doCommandBySelector:(SEL)selector { (void)selector; }

- (void)keyDown:(NSEvent *)event {
    // Shortcuts kept for macOS (e.g. Command+,) must never leak to Windows as bare keys.
    if (event.modifierFlags & NSEventModifierFlagCommand) return;
    if (wakeIfPaused(self, event)) return;
    if ([self ignoreRepeat:event]) return;
    if (windows && _cell && !blocked && !suspended && !self.inLiveResize &&
        !self.window.miniaturized && !self.window.attachedSheet) {
        cancelPendingDropsWithReason(self,
            event.keyCode == 53 ? @"File transfer cancelled" : @"The drop target changed");
    }
    if ([self deferKey:event]) return;
    NSEventModifierFlags mods = event.modifierFlags &
        (NSEventModifierFlagCommand | NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagShift);
    BOOL optOnly = (mods & NSEventModifierFlagOption) &&
        !(mods & (NSEventModifierFlagCommand | NSEventModifierFlagControl));
    BOOL hadMarked = _markedText.length > 0;
    if (optOnly && !hadMarked) {
        BOOL hasShift = (mods & NSEventModifierFlagShift) != 0;
        uint16_t code = event.keyCode;
        // Option+arrows move/select by word or paragraph; Option+Backspace/Delete erase a word.
        if (code >= 0x7B && code <= 0x7E) {
            [self sendChordCtrl:YES shift:hasShift key:code restoreFlags:event.modifierFlags];
            return;
        }
        if (!hasShift && (code == 0x33 || code == 0x75)) {
            [self sendChordCtrl:YES shift:NO key:code restoreFlags:event.modifierFlags];
            return;
        }
    }
    BOOL deadKey = !(mods & (NSEventModifierFlagCommand | NSEventModifierFlagControl)) &&
        event.characters.length == 0;
    BOOL useText = optOnly || deadKey || hadMarked ||
        (!(mods & (NSEventModifierFlagCommand | NSEventModifierFlagControl)) && isInputMethodActive());
    if (useText) {
        _textInserted = NO;
        [self interpretKeyEvents:@[event]];
        if (_textInserted || _markedText.length > 0 || hadMarked) return;
    }
    [self syncModifiers:physicalModifiers];
    BOOL alreadyDown = [downKeys containsObject:@(event.keyCode)];
    [downKeys addObject:@(event.keyCode)];
    // If Windows does not hold the key yet (e.g. Option+Left held, then Option released while Left
    // stays down), send the first bare repeat as a press so input_bridge does not drop it.
    if (_cb.on_key) _cb.on_key(_cb.ctx, event.keyCode, true, event.isARepeat && alreadyDown);
}
- (void)handleKeyUp:(NSEvent *)event {
    NSNumber *code = @(event.keyCode);
    [pressedKeys removeObject:code];
    if (!windows || !_cell || blocked) return;
    physicalModifiers = modifierSides(event.modifierFlags, 0);
    // Any key whose down went to Windows must get its up regardless of current modifiers.
    if ([downKeys containsObject:code]) {
        [downKeys removeObject:code];
        if (!suspended && _cb.on_key) {
            [self syncModifiers:typingModifiers(physicalModifiers)];
            _cb.on_key(_cb.ctx, event.keyCode, false, false);
        }
    } else if ([self hasQueuedKeyDown:event.keyCode]) {
        [self queueInput:event];
    }
}
- (void)keyUp:(NSEvent *)event {
    [self handleKeyUp:event];
}
- (void)flagsChanged:(NSEvent *)event {
    if (!windows || !_cell || blocked) return;
    uint16_t code = event.keyCode;
    if (code == 54 || code == 55) return;
    uint16_t before = physicalModifiers;
    physicalModifiers = modifierSides(event.modifierFlags, code);
    if (suspended) return;
    if (code == 57) {
        // Caps Lock is a tap, so it has its own place in the queue.
        if (![self deferKey:event] && _cb.on_flags_changed) {
            [self syncModifiers:typingModifiers(physicalModifiers)];
            _cb.on_flags_changed(_cb.ctx, code, event.modifierFlags);
        }
        return;
    }
    uint16_t want = typingModifiers(physicalModifiers);
    if ([self canType] && [self hasConfirmedFocus] && captureGuestKeyboard(_cb)) {
        [self syncModifiers:want];
    } else {
        // Always release a forwarded modifier, even on a popup or after a refusal.
        [self syncModifiers:sentModifiers & want];
        if ((want & ~before) && [self canType]) [self requestFocus];
    }
}
- (BOOL)performKeyEquivalent:(NSEvent *)event {
    if (event.type != NSEventTypeKeyDown) return NO;
    unichar ch = shortcutChar(event, NULL);
    NSString *key = ch ? [NSString stringWithCharacters:&ch length:1] : @"";
    NSEventModifierFlags mods = event.modifierFlags &
        (NSEventModifierFlagCommand | NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagShift);
    BOOL isClip = GHClipboardShortcut(event.modifierFlags, key);
    if (vmPaused && ![_cell[@"popup"] boolValue]) {
        if (isClip) {
            wakeIfPaused(self, event);
            return YES;
        }
        if (!(mods & NSEventModifierFlagCommand)) return NO;
        if (ch == 'q' || ch == 'h' || ch == 'm' || ch == ',' || ch == '\t' || ch == '`') return NO;
        wakeIfPaused(self, event);
        return YES;
    }
    if (!isClip) {
        if (!(mods & NSEventModifierFlagCommand)) return NO;
        // macOS keeps its own application, hide, minimize, settings and window-switch shortcuts.
        if (ch == 'q' || ch == 'h' || ch == 'm' || ch == ',' || ch == '\t' || ch == '`') return NO;
    }
    if ([self ignoreRepeat:event]) return YES;
    if (isClip) {
        cancelPendingDropsWithReason(self, @"The drop target changed");
        // Never defer a clipboard command for replay after a focus handoff.
        if ([self canType] && [self hasConfirmedFocus] && !event.isARepeat) {
            [self discardMarked];
            GHSendClipboard(self.window, _cb);
        }
        return YES;
    }
    if (mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift) && ch == 'w') {
        cancelPendingDropsWithReason(self, @"The drop target changed");
        if (!event.isARepeat && windows && _cell && !blocked && !suspended && ![_cell[@"popup"] boolValue]) {
            [self discardMarked];
            [self.window performClose:nil];
        }
        return YES;
    }
    if (mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift) && ch == 'z') {
        cancelPendingDropsWithReason(self, @"The drop target changed");
        if ([self deferKey:event]) return YES;
        [self sendChordCtrl:YES shift:NO key:keyCodeForShortcutChar('y', NULL) restoreFlags:event.modifierFlags];
        return YES;
    }
    // Command+arrows jump to line or document boundaries (and extend selection with Shift).
    if (mods == NSEventModifierFlagCommand || mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift)) {
        BOOL hasShift = (mods & NSEventModifierFlagShift) != 0;
        uint16_t code = event.keyCode;
        if (code == 0x7B || code == 0x7C || code == 0x7D || code == 0x7E) {
            cancelPendingDropsWithReason(self, @"The drop target changed");
            if ([self deferKey:event]) return YES;
            BOOL doc = (code == 0x7E || code == 0x7D);
            uint16_t target = (code == 0x7B || code == 0x7E) ? 0x73 : 0x77; // Home / End
            [self sendChordCtrl:doc shift:hasShift key:target restoreFlags:event.modifierFlags];
            return YES;
        }
        if (!hasShift && code == 0x33) {
            // Command+Backspace deletes from the caret to the start of the line.
            cancelPendingDropsWithReason(self, @"The drop target changed");
            if ([self deferKey:event]) return YES;
            [self sendChordCtrl:NO shift:YES key:0x73 restoreFlags:0];
            [self sendChordCtrl:NO shift:NO key:0x33 restoreFlags:event.modifierFlags];
            return YES;
        }
    }
    // Common editing, tab and document shortcuts map Command to Control in Windows.
    if (mods == NSEventModifierFlagCommand && key.length == 1 && [@"acvxzsyfntwpro" containsString:key]) {
        cancelPendingDropsWithReason(self, @"The drop target changed");
        if ([self deferKey:event]) return YES;
        if (event.isARepeat && [@"wntops" containsString:key]) return YES;
        [self sendChordCtrl:YES shift:NO key:event.keyCode restoreFlags:event.modifierFlags];
        return YES;
    }
    if (mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift) &&
        key.length == 1 && [@"acvxsfntpro" containsString:key]) {
        cancelPendingDropsWithReason(self, @"The drop target changed");
        if ([self deferKey:event]) return YES;
        if (event.isARepeat && [@"ntops" containsString:key]) return YES;
        [self sendChordCtrl:YES shift:YES key:event.keyCode restoreFlags:event.modifierFlags];
        return YES;
    }
    return NO;
}
@end

static BOOL isMenuWindow(NSWindow *win) {
    if (!win || (!win.visible && !win.miniaturized)) return NO;
    GHCellView *v = viewOf(win);
    return v.cell != nil && ![v.cell[@"popup"] boolValue];
}

static GHCellView *frontOsmoseView(void) {
    if (!windows || blocked || suspended) return nil;
    NSWindow *w = NSApp.keyWindow ?: NSApp.mainWindow;
    if (!w || !w.visible || w.miniaturized || w.attachedSheet || ![windows.allValues containsObject:w]) return nil;
    GHCellView *v = viewOf(w);
    if (!v.cell || v.inLiveResize || [v.cell[@"popup"] boolValue] ||
        [v.cell[@"state"] isEqual:@"covered"] || [v.cell[@"state"] isEqual:@"minimized"]) {
        return nil;
    }
    return v;
}

static GHCellView *focusedOsmoseViewInWindow(NSWindow *w) {
    if (!windows || blocked || suspended || !w || !w.visible || w.miniaturized || w.attachedSheet ||
        ![windows.allValues containsObject:w]) return nil;
    GHCellView *v = viewOf(w);
    return (v && [v canType] && [v hasConfirmedFocus]) ? v : nil;
}

static GHCellView *focusedOsmoseView(void) {
    return focusedOsmoseViewInWindow(NSApp.keyWindow ?: NSApp.mainWindow);
}

void GHAppsSetNote(NSString *note) {
    appsNoteGen++;
    if (!note.length || !windows) {
        [noteCell setNote:nil];
        noteCell = nil;
        return;
    }
    GHCellView *target = frontOsmoseView();
    if (!target && noteCell && noteCell.cell && noteCell.window &&
        [windows.allValues containsObject:noteCell.window] &&
        noteCell.window.visible && !noteCell.window.miniaturized &&
        ![noteCell.cell[@"popup"] boolValue]) target = noteCell;
    if (!target) {
        for (NSWindow *win in windows.allValues) {
            GHCellView *v = viewOf(win);
            if (v.cell && win.visible && !win.miniaturized && ![v.cell[@"popup"] boolValue] &&
                ![v.cell[@"state"] isEqual:@"covered"] && ![v.cell[@"state"] isEqual:@"minimized"]) {
                target = v;
                break;
            }
        }
    }
    if (noteCell && noteCell != target) [noteCell setNote:nil];
    noteCell = target;
    [target setNote:note];
}

static void showLocalNote(NSString *note) {
    GHAppsSetNote(note);
    NSUInteger gen = appsNoteGen;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        if (appsNoteGen == gen) GHAppsSetNote(nil);
    });
}

static BOOL cancelPendingDropsWithReason(GHCellView *origin, NSString *reason) {
    BOOL cancelled = NO;
    if (origin.pendingDrop) {
        [origin clearPendingDrop];
        if (!noteCell) noteCell = origin;
        cancelled = YES;
    }
    for (NSWindow *win in windows.allValues) {
        GHCellView *v = viewOf(win);
        if (v.pendingDrop) {
            [v clearPendingDrop];
            if (!noteCell) noteCell = v;
            cancelled = YES;
        }
    }
    if (cancelled && reason.length) showLocalNote(reason);
    return cancelled;
}

static NSImage *menuIcon(NSImage *icon) {
    if (!icon) return nil;
    NSImage *small = [icon copy];
    small.size = NSMakeSize(16, 16);
    return small;
}

static NSString *menuTitle(NSString *title);

@interface GHWindowMenuItem : NSMenuItem
@property (nonatomic, copy) NSNumber *pid;
@property (nonatomic) uint64_t windowSerial;
@end
@implementation GHWindowMenuItem
@end

static NSNumber *currentPidForKey(NSString *key) {
    if (covered[key]) return coveredPids[key];
    NSWindow *win = windows[key];
    return isMenuWindow(win) ? viewOf(win).cell[@"pid"] : nil;
}

static uint64_t currentSerialForKey(NSString *key) {
    if (covered[key]) return [coveredSerials[key] unsignedLongLongValue];
    NSWindow *win = windows[key];
    return isMenuWindow(win) ? viewOf(win).windowSerial : 0;
}

static BOOL matchesLiveWindowItem(NSMenuItem *item, NSString **outKey, BOOL *outCovered) {
    if (!windows || blocked || suspended) return NO;
    if (![item isKindOfClass:GHWindowMenuItem.class]) return NO;
    NSString *key = item.representedObject;
    if (![key isKindOfClass:NSString.class] || !key.length) return NO;
    BOOL isCovered = covered[key] != nil;
    if (!isCovered && !isMenuWindow(windows[key])) return NO;
    GHWindowMenuItem *wi = (GHWindowMenuItem *)item;
    NSNumber *wantPid = wi.pid;
    NSNumber *livePid = currentPidForKey(key);
    if (!wantPid || !livePid || ![wantPid isEqual:livePid]) return NO;
    uint64_t liveSerial = currentSerialForKey(key);
    if (wi.windowSerial == 0 || wi.windowSerial != liveSerial) return NO;
    if (outKey) *outKey = key;
    if (outCovered) *outCovered = isCovered;
    return YES;
}

@interface GHAppMenu : NSObject <NSMenuDelegate, NSMenuItemValidation>
@end
@implementation GHAppMenu
- (void)desktop:(id)sender {
    (void)sender;
    cancelPendingDropsWithReason(nil, @"The drop target changed");
    ask(@"command", @"desktop");
}
- (void)open:(NSMenuItem *)item {
    cancelPendingDropsWithReason(nil, @"The drop target changed");
    ask(@"command", item.representedObject);
}
- (void)raise:(NSMenuItem *)item {
    NSString *key = nil;
    BOOL isCovered = NO;
    if (!matchesLiveWindowItem(item, &key, &isCovered)) return;
    cancelPendingDropsWithReason(nil, @"The drop target changed");
    if (isCovered) {
        clearConfirmedFocus();
        if (!NSApp.active) [NSApp activate];
        ask(@"focus", key);
    } else {
        [viewOf(windows[key]) activateForInput];
    }
}
- (void)raiseWindow:(NSMenuItem *)item {
    if (GHAppsActive()) return;
    NSNumber *num = item.representedObject;
    if (![num isKindOfClass:NSNumber.class]) return;
    NSWindow *win = [NSApp windowWithWindowNumber:num.integerValue];
    if (win && (win.visible || win.miniaturized) && (win.styleMask & NSWindowStyleMaskTitled)) {
        if (win.miniaturized) [win deminiaturize:nil];
        [win makeKeyAndOrderFront:nil];
    }
}
- (void)sendShortcut:(NSMenuItem *)item {
    GHCellView *v = focusedOsmoseView();
    NSString *spec = item.representedObject;
    if (v && [spec isKindOfClass:NSString.class] && spec.length) {
        [v sendMenuShortcut:[spec characterAtIndex:0]];
    }
}
- (void)sendMacClipboard:(id)sender {
    (void)sender;
    GHCellView *v = focusedOsmoseView();
    if (v) {
        [v discardMarked];
        GHSendClipboard(v.window, v.cb);
        return;
    }
    if (!GHAppsActive() && cursorHost && cursorHost.window.keyWindow && !cursorHost.window.attachedSheet) {
        GHSendClipboard(cursorHost.window, cursorHost.cb);
    }
}
- (BOOL)validateMenuItem:(NSMenuItem *)item {
    if (item.action == @selector(sendShortcut:)) return focusedOsmoseView() != nil;
    if (item.action == @selector(sendMacClipboard:)) {
        return focusedOsmoseView() != nil ||
               (!GHAppsActive() && cursorHost && cursorHost.window.keyWindow && !cursorHost.window.attachedSheet);
    }
    if (item.action == @selector(desktop:)) return GHAppsActive();
    if (item.action == @selector(raise:)) {
        return matchesLiveWindowItem(item, NULL, NULL);
    }
    if (item.action == @selector(raiseWindow:)) {
        if (GHAppsActive()) return NO;
        NSNumber *num = item.representedObject;
        if (![num isKindOfClass:NSNumber.class]) return NO;
        NSWindow *win = [NSApp windowWithWindowNumber:num.integerValue];
        return win && (win.visible || win.miniaturized);
    }
    return YES;
}
- (void)menuNeedsUpdate:(NSMenu *)menu {
    BOOL osmose = GHAppsActive();
    if ([menu.title isEqualToString:@"File"]) {
        for (NSMenuItem *it in menu.itemArray) {
            if (it.tag == 101 || it.tag == 103) it.hidden = !osmose;
        }
        [menu itemWithTag:102].keyEquivalentModifierMask = osmose
            ? (NSEventModifierFlagCommand | NSEventModifierFlagShift)
            : NSEventModifierFlagCommand;
        return;
    }
    if (![menu.title isEqualToString:@"Window"]) return;
    [menu itemWithTag:201].hidden = !osmose;
    for (NSInteger i = menu.numberOfItems - 1; i >= 0; i--) {
        if ([menu itemAtIndex:i].tag == 202) [menu removeItemAtIndex:i];
    }
    if (osmose) {
        NSMutableArray<NSString *> *shown = [NSMutableArray array];
        for (NSString *key in windows) {
            if (!covered[key] && isMenuWindow(windows[key])) [shown addObject:key];
        }
        [shown sortUsingComparator:^NSComparisonResult(NSString *a, NSString *b) {
            NSComparisonResult r = [menuTitle(windows[a].title) localizedCaseInsensitiveCompare:menuTitle(windows[b].title)];
            return r != NSOrderedSame ? r : [a compare:b];
        }];
        NSArray<NSString *> *hidden = [covered.allKeys sortedArrayUsingComparator:^NSComparisonResult(NSString *a, NSString *b) {
            NSComparisonResult r = [menuTitle(covered[a]) localizedCaseInsensitiveCompare:menuTitle(covered[b])];
            return r != NSOrderedSame ? r : [a compare:b];
        }];
        if (shown.count || hidden.count) {
            NSMenuItem *sep = [NSMenuItem separatorItem];
            sep.tag = 202;
            [menu addItem:sep];
        }
        for (NSString *key in shown) {
            NSWindow *win = windows[key];
            GHWindowMenuItem *it = [[GHWindowMenuItem alloc] initWithTitle:menuTitle(win.title)
                                                                    action:@selector(raise:)
                                                             keyEquivalent:@""];
            it.target = self;
            it.representedObject = key;
            it.pid = viewOf(win).cell[@"pid"];
            it.windowSerial = viewOf(win).windowSerial;
            it.image = menuIcon(viewOf(win).icon);
            it.state = (win == NSApp.keyWindow) ? NSControlStateValueOn : NSControlStateValueOff;
            it.tag = 202;
            [menu addItem:it];
        }
        for (NSString *key in hidden) {
            GHWindowMenuItem *it = [[GHWindowMenuItem alloc] initWithTitle:menuTitle(covered[key])
                                                                    action:@selector(raise:)
                                                             keyEquivalent:@""];
            it.target = self;
            it.representedObject = key;
            it.pid = coveredPids[key];
            it.windowSerial = [coveredSerials[key] unsignedLongLongValue];
            it.image = menuIcon(viewOf(windows[key]).icon);
            it.tag = 202;
            [menu addItem:it];
        }
    } else {
        NSMutableArray<NSWindow *> *open = [NSMutableArray array];
        for (NSWindow *w in NSApp.windows) {
            if (w != waiting && (w.visible || w.miniaturized) && w.windowNumber > 0 &&
                (w.styleMask & NSWindowStyleMaskTitled)) [open addObject:w];
        }
        if (open.count) {
            NSMenuItem *sep = [NSMenuItem separatorItem];
            sep.tag = 202;
            [menu addItem:sep];
            for (NSWindow *w in open) {
                NSString *t = w.title.length ? w.title : @"Guesthouse Screen";
                NSMenuItem *it = [menu addItemWithTitle:menuTitle(t) action:@selector(raiseWindow:) keyEquivalent:@""];
                it.target = self;
                it.representedObject = @(w.windowNumber);
                it.state = (w == NSApp.keyWindow) ? NSControlStateValueOn : NSControlStateValueOff;
                it.tag = 202;
            }
        }
    }
}
@end
static GHAppMenu *menuTarget;

static NSMenuItem *addShortcutItem(NSMenu *menu, NSString *title, NSString *keyEq,
                                   NSEventModifierFlags mask, NSString *spec) {
    NSMenuItem *item = [menu addItemWithTitle:title action:@selector(sendShortcut:) keyEquivalent:keyEq];
    item.target = menuTarget;
    item.keyEquivalentModifierMask = mask;
    item.representedObject = spec;
    return item;
}

NSMenu *GHAppsBuildMainMenu(void) {
    if (!menuTarget) menuTarget = [[GHAppMenu alloc] init];
    NSMenu *mainMenu = [[NSMenu alloc] init];

    NSMenuItem *appItem = [[NSMenuItem alloc] init];
    NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@"Guesthouse Screen"];
    NSMenuItem *hide = [appMenu addItemWithTitle:@"Hide Guesthouse Screen" action:@selector(hide:) keyEquivalent:@"h"];
    hide.target = NSApp;
    NSMenuItem *hideOthers = [appMenu addItemWithTitle:@"Hide Others" action:@selector(hideOtherApplications:) keyEquivalent:@"h"];
    hideOthers.target = NSApp;
    hideOthers.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagOption;
    NSMenuItem *showAll = [appMenu addItemWithTitle:@"Show All" action:@selector(unhideAllApplications:) keyEquivalent:@""];
    showAll.target = NSApp;
    [appMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *quit = [appMenu addItemWithTitle:@"Quit Guesthouse Screen" action:@selector(terminate:) keyEquivalent:@"q"];
    quit.target = NSApp;
    appItem.submenu = appMenu;
    [mainMenu addItem:appItem];

    NSMenuItem *fileItem = [[NSMenuItem alloc] init];
    NSMenu *fileMenu = [[NSMenu alloc] initWithTitle:@"File"];
    fileMenu.delegate = menuTarget;
    BOOL osmose = GHAppsActive();
    NSMenuItem *osmoseFile = addShortcutItem(fileMenu, @"New", @"n", NSEventModifierFlagCommand, @"n");
    osmoseFile.tag = 103; osmoseFile.hidden = !osmose;
    osmoseFile = addShortcutItem(fileMenu, @"New Tab", @"t", NSEventModifierFlagCommand, @"t");
    osmoseFile.tag = 103; osmoseFile.hidden = !osmose;
    osmoseFile = addShortcutItem(fileMenu, @"Open…", @"o", NSEventModifierFlagCommand, @"o");
    osmoseFile.tag = 103; osmoseFile.hidden = !osmose;
    NSMenuItem *sep = [NSMenuItem separatorItem];
    sep.tag = 103; sep.hidden = !osmose;
    [fileMenu addItem:sep];
    NSMenuItem *closeTab = addShortcutItem(fileMenu, @"Close Tab", @"w", NSEventModifierFlagCommand, @"w");
    closeTab.tag = 101;
    closeTab.hidden = !osmose;
    NSMenuItem *closeWin = [fileMenu addItemWithTitle:@"Close Window" action:@selector(performClose:) keyEquivalent:@"w"];
    closeWin.keyEquivalentModifierMask = osmose
        ? (NSEventModifierFlagCommand | NSEventModifierFlagShift)
        : NSEventModifierFlagCommand;
    closeWin.tag = 102;
    sep = [NSMenuItem separatorItem];
    sep.tag = 103; sep.hidden = !osmose;
    [fileMenu addItem:sep];
    osmoseFile = addShortcutItem(fileMenu, @"Save", @"s", NSEventModifierFlagCommand, @"s");
    osmoseFile.tag = 103; osmoseFile.hidden = !osmose;
    osmoseFile = addShortcutItem(fileMenu, @"Reload", @"r", NSEventModifierFlagCommand, @"r");
    osmoseFile.tag = 103; osmoseFile.hidden = !osmose;
    sep = [NSMenuItem separatorItem];
    sep.tag = 103; sep.hidden = !osmose;
    [fileMenu addItem:sep];
    osmoseFile = addShortcutItem(fileMenu, @"Print…", @"p", NSEventModifierFlagCommand, @"p");
    osmoseFile.tag = 103; osmoseFile.hidden = !osmose;
    fileItem.submenu = fileMenu;
    [mainMenu addItem:fileItem];

    NSMenuItem *editItem = [[NSMenuItem alloc] init];
    NSMenu *editMenu = [[NSMenu alloc] initWithTitle:@"Edit"];
    addShortcutItem(editMenu, @"Undo", @"z", NSEventModifierFlagCommand, @"z");
    addShortcutItem(editMenu, @"Redo", @"z", NSEventModifierFlagCommand | NSEventModifierFlagShift, @"y");
    [editMenu addItem:[NSMenuItem separatorItem]];
    addShortcutItem(editMenu, @"Cut", @"x", NSEventModifierFlagCommand, @"x");
    addShortcutItem(editMenu, @"Copy", @"c", NSEventModifierFlagCommand, @"c");
    addShortcutItem(editMenu, @"Paste", @"v", NSEventModifierFlagCommand, @"v");
    addShortcutItem(editMenu, @"Select All", @"a", NSEventModifierFlagCommand, @"a");
    [editMenu addItem:[NSMenuItem separatorItem]];
    addShortcutItem(editMenu, @"Find…", @"f", NSEventModifierFlagCommand, @"f");
    [editMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *sendClip = [editMenu addItemWithTitle:@"Send Mac Clipboard" action:@selector(sendMacClipboard:) keyEquivalent:@"v"];
    sendClip.target = menuTarget;
    sendClip.keyEquivalentModifierMask = NSEventModifierFlagControl | NSEventModifierFlagCommand;
    editItem.submenu = editMenu;
    [mainMenu addItem:editItem];

    NSMenuItem *winItem = [[NSMenuItem alloc] init];
    NSMenu *winMenu = [[NSMenu alloc] initWithTitle:@"Window"];
    winMenu.delegate = menuTarget;
    [winMenu addItemWithTitle:@"Minimize" action:@selector(performMiniaturize:) keyEquivalent:@"m"];
    [winMenu addItemWithTitle:@"Zoom" action:@selector(performZoom:) keyEquivalent:@""];
    [winMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *bringAll = [winMenu addItemWithTitle:@"Bring All to Front" action:@selector(arrangeInFront:) keyEquivalent:@""];
    bringAll.target = NSApp;
    NSMenuItem *showScreen = [winMenu addItemWithTitle:@"Show Screen" action:@selector(desktop:) keyEquivalent:@""];
    showScreen.target = menuTarget;
    showScreen.tag = 201;
    showScreen.hidden = !GHAppsActive();
    winItem.submenu = winMenu;
    [mainMenu addItem:winItem];

    return mainMenu;
}

// Do not leave a hidden viewer with no way to sign in or recover if the
// session helper is missing. No guest pixels are shown while connecting.
static void showStatus(NSString *text) {
    if (!text) {
        if (waiting && waiting.attachedSheet) {
            [waiting endSheet:waiting.attachedSheet];
            if (waiting == errorSheetOwner) {
                errorSheetOwner = nil;
                errorSheetOpen = NO;
            }
        }
        [waiting close];
        waiting = nil;
        statusLabel = nil;
        return;
    }
    if (!waiting) {
        if (!menuTarget) menuTarget = [[GHAppMenu alloc] init];
        waiting = [[NSWindow alloc] initWithContentRect:NSMakeRect(0,0,420,135)
            styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
        waiting.title = @"Osmose";
        waiting.releasedWhenClosed = NO;
        statusLabel = [NSTextField wrappingLabelWithString:@""];
        statusLabel.frame = NSMakeRect(20,50,380,70);
        NSButton *button = [NSButton buttonWithTitle:@"Show Screen" target:menuTarget action:@selector(desktop:)];
        button.frame = NSMakeRect(265,12,140,32);
        [waiting.contentView addSubview:statusLabel];
        [waiting.contentView addSubview:button];
        [waiting center];
        [waiting orderFront:nil];
    }
    statusLabel.stringValue = text;
}

static void refreshStatus(void) {
    if (vmPaused && windows.count > 0) { showStatus(nil); return; }
    if (connectionNotice) showStatus(connectionNotice);
    else if (blocked || windows.count > 0) showStatus(nil);
    else if (covered.count) showStatus(@"Choose a window in the Dock menu. For more room, close or minimize another one.");
    else showStatus(@"No windows yet. Open a program in Guesthouse or use the Dock menu.");
}

// A title bar shortens its text itself. A menu grows to the width of the screen.
static NSString *menuTitle(NSString *title) {
    if (![title isKindOfClass:NSString.class] || !title.length) return @"Windows";
    if (title.length <= 80) return title;
    NSRange whole = [title rangeOfComposedCharacterSequencesForRange:NSMakeRange(0, 79)];
    return [[title substringWithRange:whole] stringByAppendingString:@"…"];
}

static void append(NSMenu *menu, NSString *title, NSString *key, NSWindow *win) {
    NSMenuItem *item;
    if (win) {
        GHWindowMenuItem *wi = [[GHWindowMenuItem alloc] initWithTitle:menuTitle(title)
                                                                action:@selector(raise:)
                                                         keyEquivalent:@""];
        wi.pid = viewOf(win).cell[@"pid"];
        wi.windowSerial = viewOf(win).windowSerial;
        wi.image = viewOf(win).icon;
        item = wi;
    } else {
        item = [[NSMenuItem alloc] initWithTitle:menuTitle(title)
                                          action:@selector(open:)
                                   keyEquivalent:@""];
    }
    item.target = menuTarget;
    item.representedObject = key;
    [menu addItem:item];
}

NSMenu *GHAppsDockMenu(void) {
    if (!machineFolder) return nil;
    NSString *flag = [machineFolder stringByAppendingPathComponent:@"app-windows"];
    if (!windows && ![NSFileManager.defaultManager fileExistsAtPath:flag]) return nil;
    if (!menuTarget) menuTarget = [[GHAppMenu alloc] init];
    NSMenu *menu = [[NSMenu alloc] init];
    for (NSString *key in windows) {
        NSWindow *win = windows[key];
        if (!covered[key] && isMenuWindow(win)) append(menu, win.title, key, win);
    }
    for (NSString *key in covered) {
        GHWindowMenuItem *item = [[GHWindowMenuItem alloc] initWithTitle:menuTitle(covered[key])
                                                                  action:@selector(raise:)
                                                           keyEquivalent:@""];
        item.target = menuTarget;
        item.representedObject = key;
        item.pid = coveredPids[key];
        item.windowSerial = [coveredSerials[key] unsignedLongLongValue];
        item.image = viewOf(windows[key]).icon;
        [menu addItem:item];
    }
    if (menu.numberOfItems) [menu addItem:NSMenuItem.separatorItem];
    char *json = appPins ? appPins(machineFolder.UTF8String) : NULL;
    NSData *data = json ? [NSData dataWithBytes:json length:strlen(json)] : nil;
    free(json);
    NSDictionary *pins = data ? [NSJSONSerialization JSONObjectWithData:data options:0 error:nil] : nil;
    if ([pins isKindOfClass:NSDictionary.class]) {
        for (NSString *key in pins) if ([pins[key] isKindOfClass:NSString.class]) append(menu, pins[key], key, nil);
    }
    if (windows) append(menu, @"Show Screen", @"desktop", nil);
    return menu.numberOfItems ? menu : nil;
}

static NSWindow *createWindow(GHScreenUI *ui, NSDictionary *cell, NSSize size) {
    BOOL popup = [cell[@"popup"] boolValue];
    NSWindowStyleMask style = popup ? NSWindowStyleMaskBorderless :
        NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable;
    if (!popup && [cell[@"resizable"] boolValue]) style |= NSWindowStyleMaskResizable;
    NSWindow *win = [[NSWindow alloc] initWithContentRect:(NSRect){NSZeroPoint,size}
        styleMask:style backing:NSBackingStoreBuffered defer:NO];
    win.releasedWhenClosed = NO;
    win.tabbingMode = NSWindowTabbingModeDisallowed;
    win.acceptsMouseMovedEvents = YES;
    win.collectionBehavior = NSWindowCollectionBehaviorFullScreenNone;
    GHCellView *view = [[GHCellView alloc] initWithFrame:(NSRect){NSZeroPoint,size}];
    view.windowSerial = ++nextWindowSerial;
    view.cb = ui->view.cb;
    view.presenter = ui->presenter;
    view.wantsLayer = YES;
    view.picture = [CAMetalLayer layer];
    [GHMetalPresenter configureMetalLayer:view.picture device:ui->presenter.metalLayer.device format:GH_FMT_BGRA8];
    view.picture.contentsGravity = kCAGravityResizeAspect;
    [view.layer addSublayer:view.picture];
    // A menu, tooltip or other borderless piece has no title bar to say where it is from.
    // The Mac draws this line over the guest's picture, so the guest cannot paint it away.
    if (popup) {
        win.collectionBehavior |= NSWindowCollectionBehaviorTransient | NSWindowCollectionBehaviorIgnoresCycle;
        win.excludedFromWindowsMenu = YES;
        view.layer.borderWidth = 1;
        view.layer.borderColor = NSColor.systemBlueColor.CGColor;
    }
    win.contentView = view;
    win.initialFirstResponder = view;
    win.delegate = view;
    return win;
}

// Guest program names are values only. Keep the last 32 ordinary windows for this machine.
static NSString *programOf(NSDictionary *cell) {
    if (!machineFolder.length || [cell[@"popup"] boolValue] || [cell[@"owner"] length]) return nil;
    NSString *name = [cell[@"app"] length] ? cell[@"app"] : cell[@"exe"];
    return name.length && name.length <= 512 ? name.lowercaseString : nil;
}

static NSString *positionsKey(void) {
    return [@"osmoseWindows." stringByAppendingString:machineFolder];
}

static NSArray *positions(void) {
    NSArray *rows = [NSUserDefaults.standardUserDefaults arrayForKey:positionsKey()];
    return rows.count <= 32 ? rows : nil;
}

static void rememberWindow(NSWindow *win) {
    GHCellView *view = viewOf(win);
    NSString *program = programOf(view.cell);
    if (!program || !view.positioned) return;
    NSMutableArray *rows = [NSMutableArray arrayWithObject:@{@"app":program, @"frame":NSStringFromRect(win.frame)}];
    for (NSDictionary *row in positions()) {
        if ([row isKindOfClass:NSDictionary.class] && ![row[@"app"] isEqual:program]) [rows addObject:row];
        if (rows.count >= 32) break;
    }
    [NSUserDefaults.standardUserDefaults setObject:rows forKey:positionsKey()];
}

static NSRect savedFrame(NSString *program) {
    if (!program) return NSZeroRect;
    for (NSDictionary *row in positions()) {
        if (![row isKindOfClass:NSDictionary.class] || ![row[@"app"] isEqual:program]) continue;
        NSString *text = row[@"frame"];
        if (![text isKindOfClass:NSString.class] || text.length > 128) break;
        NSRect frame = NSRectFromString(text);
        if (isfinite(frame.origin.x) && isfinite(frame.origin.y) &&
            frame.size.width >= 1 && frame.size.width <= 8192 && frame.size.height >= 1 && frame.size.height <= 8192)
            return frame;
    }
    return NSZeroRect;
}

static void removeWindow(NSString *key) {
    NSWindow *win = windows[key];
    if (win && win.attachedSheet) {
        [win endSheet:win.attachedSheet];
        if (win == errorSheetOwner) {
            errorSheetOwner = nil;
            errorSheetOpen = NO;
        }
    }
    rememberWindow(win);
    if (lastFocus == win) lastFocus = nil;
    if (wantedFocus == win) wantedFocus = nil;
    if (confirmedFocusView == viewOf(win)) confirmedFocusView = nil;
    [viewOf(win) clearPendingKeys];
    [viewOf(win) releaseButtons];
    [viewOf(win).resizeTimer invalidate];
    viewOf(win).target = nil;
    viewOf(win).cell = nil;
    [win.parentWindow removeChildWindow:win];
    // AppKit hides a child with its parent and shows the parent again with the
    // child. A dialog or menu that stays must not bring a closed window back.
    for (NSWindow *child in win.childWindows.copy) [win removeChildWindow:child];
    [win close];
    [windows removeObjectForKey:key];
}

static NSRect insideScreen(NSRect frame, NSRect area) {
    frame.origin.x = MAX(NSMinX(area), MIN(frame.origin.x, NSMaxX(area) - frame.size.width));
    frame.origin.y = MIN(NSMaxY(area) - frame.size.height, MAX(frame.origin.y, NSMinY(area)));
    return frame;
}

static NSScreen *screenForFrame(NSRect frame) {
    CGFloat best = 0;
    NSScreen *found = nil;
    for (NSScreen *screen in NSScreen.screens) {
        NSRect overlap = NSIntersectionRect(frame, screen.visibleFrame);
        CGFloat pixels = overlap.size.width * overlap.size.height;
        if (pixels > best) {
            found = screen;
            best = pixels;
        }
    }
    return found;
}

static BOOL positionWindow(NSWindow *win, NSWindow *parent) {
    GHCellView *view = viewOf(win);
    NSRect saved = savedFrame(programOf(view.cell));
    NSScreen *previous = screenForFrame(saved);
    NSScreen *screen = previous ?: parent.screen ?: NSScreen.mainScreen;
    NSRect area = screen.visibleFrame;
    if (NSIsEmptyRect(area)) return NO;
    NSRect frame = win.frame;
    BOOL resize = NO;
    if (previous) {
        NSSize content = [win contentRectForFrameRect:saved].size;
        if ([view.cell[@"resizable"] boolValue] && content.width >= 8 && content.height >= 8) {
            content.width = MIN(content.width, MIN(5120, view.target.screen.width) / view.ratio);
            content.height = MIN(content.height, MIN(2880, view.target.screen.height) / view.ratio);
            frame.size = [win frameRectForContentRect:(NSRect){NSZeroPoint, content}].size;
            resize = YES;
        }
        frame.origin = NSMakePoint(NSMinX(saved), NSMaxY(saved) - frame.size.height);
    } else {
        NSRect around = parent ? parent.frame : area;
        frame.origin = NSMakePoint(round(NSMidX(around) - frame.size.width / 2),
                                   round(NSMidY(around) - frame.size.height / 2));
    }
    frame.size.width = MIN(frame.size.width, area.size.width);
    frame.size.height = MIN(frame.size.height, area.size.height);
    frame = insideScreen(frame, area);
    if (!parent) {
        for (int step = 0; step < 6; step++) {
            BOOL taken = NO;
            for (NSWindow *other in windows.allValues) {
                if (other != win && viewOf(other).positioned && other.visible &&
                    fabs(NSMinX(other.frame) - NSMinX(frame)) < 8 && fabs(NSMaxY(other.frame) - NSMaxY(frame)) < 8)
                    taken = YES;
            }
            if (!taken) break;
            frame = insideScreen(NSOffsetRect(frame, 24, -24), area);
        }
    }
    [win setFrame:frame display:NO];
    view.positioned = YES;
    if (!resize) [view fitGuestSize];
    [view sizePicture];
    return resize && (fabs(view.bounds.size.width - view.target.crop.size.width / view.ratio) >= 1 ||
                      fabs(view.bounds.size.height - view.target.crop.size.height / view.ratio) >= 1);
}

static void placePopup(NSWindow *win, NSWindow *parent) {
    GHCellView *view = viewOf(win);
    NSRect content = [parent convertRectToScreen:parent.contentView.bounds];
    NSRect area = (parent.screen ?: NSScreen.mainScreen).visibleFrame;
    NSSize size = view.target.crop.size;
    CGFloat ratio = MAX(view.ratio, MAX(size.width / area.size.width, size.height / area.size.height));
    NSRect frame = NSMakeRect(0, 0, ceil(size.width / ratio), ceil(size.height / ratio));
    NSDictionary *rel = view.cell[@"rel"];
    NSSize source = viewOf(parent).target.crop.size;
    frame.origin.x = NSMinX(content) + round([rel[@"x"] doubleValue] * content.size.width / source.width);
    frame.origin.y = NSMaxY(content) - round([rel[@"y"] doubleValue] * content.size.height / source.height) - frame.size.height;
    [win setFrame:insideScreen(frame, area) display:NO];
    [view sizePicture];
}

// A child can precede its owner in a layout. Break cycles before calling AppKit.
static BOOL placeWindow(NSWindow *win, NSMutableSet *placing, NSMutableSet *placed) {
    GHCellView *view = viewOf(win);
    if (!view.target || win.miniaturized || [placing containsObject:win]) return NO;
    if ([placed containsObject:win]) return win.visible;
    [placing addObject:win];
    NSDictionary *cell = view.cell;
    BOOL popup = [cell[@"popup"] boolValue];
    NSWindow *parent = windows[popup ? cell[@"parent"] : cell[@"owner"]];
    if ((!popup && [viewOf(parent).cell[@"popup"] boolValue]) || !placeWindow(parent, placing, placed) ||
        (popup && (!parent.onActiveSpace || NSIsEmptyRect(parent.screen.visibleFrame))))
        parent = nil;
    [placing removeObject:win];
    [placed addObject:win];
    if (parent != win.parentWindow) [win.parentWindow removeChildWindow:win];
    if (popup && !parent) {
        [view releaseButtons];
        [win orderOut:nil];
        return NO;
    }
    view.syncing = YES;
    BOOL resize = !popup && (!view.positioned || (parent && !win.parentWindow)) && positionWindow(win, parent);
    if (popup) placePopup(win, parent);
    if (parent && !win.parentWindow) [parent addChildWindow:win ordered:NSWindowAbove];
    if (!win.visible && (view.needsOrder || popup || [cell[@"owner"] length])) [win orderFront:nil];
    if (win.visible) view.needsOrder = NO;
    view.syncing = NO;
    if (resize) [view sendSize];
    return win.visible;
}

static void placeWindows(NSArray<NSWindow *> *ordered) {
    if (NSApp.hidden) return;
    NSMutableSet *placing = [NSMutableSet set], *placed = [NSMutableSet set];
    for (NSWindow *win in ordered) placeWindow(win, placing, placed);
}

static void layoutCells(GHScreenUI *ui, NSDictionary *layout) {
    layingOut = YES;
    GHCellView *prevConfirmed = confirmedFocusView;
    blocked = [layout[@"blocked"] boolValue];
    NSDictionary *oldCoveredPids = [coveredPids copy];
    NSDictionary *oldCoveredSerials = [coveredSerials copy];
    [covered removeAllObjects];
    [coveredPids removeAllObjects];
    [coveredSerials removeAllObjects];
    NSArray *cells = layout[@"cells"];
    CGFloat ratio = [layout[@"scale"] doubleValue] / 100;
    // The controller sends 100 to 500 percent. Never divide a size by anything else.
    if (!(ratio >= 1 && ratio <= 5)) ratio = 1;
    NSSet *present = [NSSet setWithArray:[cells valueForKey:@"id"]];
    for (NSString *key in windows.allKeys) if (![present containsObject:key]) removeWindow(key);
    NSMutableArray *ordered = [NSMutableArray array];
    NSString *focus = nil;
    GHCellView *nextConfirmed = nil;
    for (NSDictionary *cell in cells) {
        NSString *key = cell[@"id"];
        if (![key isKindOfClass:NSString.class] || !key.length) continue;
        NSDictionary *r = cell[@"cell"];
        BOOL popup = [cell[@"popup"] boolValue];
        BOOL hidden = [cell[@"state"] isEqual:@"covered"] || blocked;
        NSString *title = windowTitle(cell, vmPaused);
        if (hidden && !blocked && !popup) {
            covered[key] = title;
            if (cell[@"pid"]) coveredPids[key] = cell[@"pid"];
            uint64_t serial = 0;
            if (windows[key] && [viewOf(windows[key]).cell[@"pid"] isEqual:cell[@"pid"]]) {
                serial = viewOf(windows[key]).windowSerial;
            } else if (oldCoveredSerials[key] && [oldCoveredPids[key] isEqual:cell[@"pid"]]) {
                serial = [oldCoveredSerials[key] unsignedLongLongValue];
            } else {
                serial = ++nextWindowSerial;
            }
            coveredSerials[key] = @(serial);
        }
        BOOL minimized = [cell[@"state"] isEqual:@"minimized"];
        NSSize size = NSMakeSize([r[@"w"] doubleValue]/ratio, [r[@"h"] doubleValue]/ratio);
        NSWindow *win = windows[key];
        if (win && (![viewOf(win).cell[@"pid"] isEqual:cell[@"pid"]] ||
                    [viewOf(win).cell[@"popup"] boolValue] != popup)) {
            removeWindow(key);
            win = nil;
        }
        if (size.width < 1 || size.height < 1 || size.width > 8192 || size.height > 8192) {
            if (!minimized) hidden = YES;
            size = NSMakeSize(400, 300);
        }
        if (!win && hidden) continue;
        BOOL fresh = !win;
        if (!win) windows[key] = win = createWindow(ui, cell, size);
        GHCellView *view = viewOf(win);
        view.syncing = YES;
        if (!view.target) view.needsOrder = YES;
        view.target = nil;
        NSDictionary *old = view.cell;
        view.cell = cell;
        if (hidden || minimized) {
            [view clearPendingKeys];
            [view releaseButtons];
            [view clearPendingDrop];
            [view discardMarked];
            [view clearHovered];
            [view setNote:nil];
        }
        // A WinUI modal prompt can take away WS_THICKFRAME temporarily.
        if (!popup && [cell[@"resizable"] boolValue] != !!(win.styleMask & NSWindowStyleMaskResizable)) {
            win.styleMask ^= NSWindowStyleMaskResizable;
            [win makeFirstResponder:view];
        }
        win.title = title;
        // A layout can still carry the old state while Windows acts on a Dock click.
        if (minimized != [old[@"state"] isEqual:@"minimized"]) {
            if (minimized && !win.miniaturized) [win miniaturize:nil];
            if (!minimized && win.miniaturized) {
                view.windowsRestored = YES;
                [win deminiaturize:nil];
            }
        }
        if (hidden || minimized) [win.parentWindow removeChildWindow:win];
        if (hidden) [win orderOut:nil];
        BOOL changed = view.ratio != ratio || ![old[@"cell"][@"w"] isEqual:r[@"w"]] ||
            ![old[@"cell"][@"h"] isEqual:r[@"h"]];
        if (hidden || minimized || changed) [view.resizeTimer invalidate];
        if (!hidden && !minimized) {
            view.ratio = ratio;
            if (!popup && view.positioned) [view fitGuestSize];
            if (!popup && !win.miniaturized && !blocked && !suspended && [cell[@"focus"] boolValue])
                nextConfirmed = view;
            if (!popup && !win.miniaturized && ((fresh && !focus) || [cell[@"focus"] boolValue])) focus = key;
            if (!popup && !fresh && !win.miniaturized &&
                [cell[@"maximized"] unsignedIntValue] > [old[@"maximized"] unsignedIntValue]) {
                view.syncing = NO;
                [win performZoom:nil];
            }
            // The crop can shrink while AppKit keeps the same point size.
            if (!popup && changed) [view sizePicture];
            GHAppTarget *target = [[GHAppTarget alloc] init];
            target.layer = view.picture;
            target.screen = CGSizeMake([layout[@"screen"][@"w"] doubleValue], [layout[@"screen"][@"h"] doubleValue]);
            target.crop = CGRectMake([r[@"x"] doubleValue], [r[@"y"] doubleValue], [r[@"w"] doubleValue], [r[@"h"] doubleValue]);
            view.target = target;
            [ordered addObject:win];
        }
        view.syncing = NO;
    }
    placeWindows(ordered);
    refreshStatus();
    if (blocked && !ui->presenter.pictureLayer.contents) [ui->presenter showMetalLayer];
    setConfirmedFocus(nextConfirmed);
    if (prevConfirmed && prevConfirmed != nextConfirmed && prevConfirmed.window.keyWindow) {
        releaseGuestKeyboard(prevConfirmed.cb);
        if (!blocked && !suspended && prevConfirmed.cell &&
            ![prevConfirmed.cell[@"state"] isEqual:@"covered"] &&
            ![prevConfirmed.cell[@"state"] isEqual:@"minimized"]) {
            captureGuestKeyboard(prevConfirmed.cb);
        }
    }
    layingOut = NO;
    publishTargets(ui->presenter, ui->view.cb);
    if (blocked) {
        // A click on a popup can have it without any window being key.
        releaseGuestKeyboard(ui->view.cb);
        [ui->window makeKeyAndOrderFront:nil];
    } else if (ui->window.visible) [ui->window orderOut:nil];
    wantedFocus = windows[focus];
    if (!wantedFocus) lastFocus = nil;
    applyFocus();
    if (!wantedFocus && !blocked && !suspended && GHAppWindowFocused()) {
        NSWindow *keyWin = NSApp.keyWindow;
        GHCellView *keyView = viewOf(keyWin);
        [keyWin makeFirstResponder:keyView];
        NSApp.applicationIconImage = dockIcon(keyView.icon);
        if (keyView.cb.on_window_key_changed) keyView.cb.on_window_key_changed(keyView.cb.ctx, true);
        captureGuestKeyboard(keyView.cb);
    }
    if (nextConfirmed && !blocked) [nextConfirmed acceptFocus];
}

static BOOL sessionHasSheet(void) {
    if (errorSheetOpen) return YES;
    if (waiting.attachedSheet) return YES;
    for (NSWindow *w in windows.allValues) {
        if (w.attachedSheet) return YES;
    }
    return NO;
}

void gh_apps_update(GHScreenUI *ui, const char *json) {
    NSData *data = [NSData dataWithBytes:json length:strlen(json)];
    NSDictionary *msg = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    if (msg[@"folder"]) {
        machineFolder = msg[@"folder"];
        appPins = ui->view.cb.app_pins;
    }
    // Only what a person chose on the Mac, Open or Show Screen, may activate a background viewer.
    if ([msg[@"activate"] boolValue]) {
        lastFocus = nil;
        if (NSApp.hidden) [NSApp unhide:nil];
        if (!NSApp.active) [NSApp activate];
    }
    if (msg[@"begin"]) {
        readBackingPercent();
        watchVisibility();
        originalIcon = NSApp.applicationIconImage;
        windows = [NSMutableDictionary dictionary];
        covered = [NSMutableDictionary dictionary];
        coveredPids = [NSMutableDictionary dictionary];
        coveredSerials = [NSMutableDictionary dictionary];
        confirmedFocusView = nil;
        physicalModifiers = sentModifiers = 0;
        downKeys = [NSMutableSet set];
        pressedKeys = [NSMutableSet set];
        downButtons = [NSMutableDictionary dictionary];
        installKeyUpMonitor();
        errorSheetOpen = NO;
        errorSheetOwner = nil;
        vmPaused = NO;
        ui->presenter.appTargets = @[];
        connectionNotice = msg[@"notice"];
        refreshStatus();
        [ui->window orderOut:nil];
        if (ui->view.cb.on_visible) ui->view.cb.on_visible(ui->view.cb.ctx, false);
    } else if (msg[@"desktop"]) {
        layingOut = YES;
        if (windows) releaseGuestKeyboard(ui->view.cb);
        // Make the desktop drawable before the presenter can take the last frame again.
        // A cancelled launch can still have the ordinary layer's original picture.
        if (windows && !ui->presenter.pictureLayer.contents) [ui->presenter showMetalLayer];
        for (NSString *key in windows.allKeys) removeWindow(key);
        [hoveredCell clearHovered];
        GHAppsSetNote(nil);
        showStatus(nil);
        if (windows) NSApp.applicationIconImage = originalIcon;
        removeKeyUpMonitor();
        windows = nil;
        layingOut = NO;
        covered = nil;
        coveredPids = nil;
        coveredSerials = nil;
        confirmedFocusView = nil;
        downKeys = nil;
        pressedKeys = nil;
        downButtons = nil;
        blocked = NO;
        suspended = NO;
        vmPaused = NO;
        connectionNotice = nil;
        lastFocus = nil;
        wantedFocus = nil;
        errorSheetOpen = NO;
        errorSheetOwner = nil;
        ui->presenter.appTargets = nil;
        GHScreenCallbacks cb = ui->view.cb;
        if (cb.on_app_targets) cb.on_app_targets(cb.ctx, false);
        [ui->window makeKeyAndOrderFront:nil];
        if (ui->view.cb.on_visible) ui->view.cb.on_visible(ui->view.cb.ctx, true);
    } else if (msg[@"notice"] && windows) {
        connectionNotice = [msg[@"notice"] isKindOfClass:NSString.class] ? msg[@"notice"] : nil;
        BOOL wasSuspended = suspended;
        BOOL wasPaused = vmPaused;
        suspended = [msg[@"suspended"] boolValue];
        if (msg[@"paused"]) updatePausedState([msg[@"paused"] boolValue]);
        if (suspended && !blocked) {
            clearConfirmedFocus();
            for (NSWindow *win in windows.allValues) {
                GHCellView *v = viewOf(win);
                [v clearPendingKeys];
                [v clearPendingDrop];
                [v discardMarked];
            }
            [hoveredCell clearHovered];
            releaseGuestKeyboard(ui->view.cb);
        } else if (!suspended && !blocked) {
            NSWindow *keyWin = keyOsmoseWindow();
            if (keyWin && !keyWin.attachedSheet && !keyWin.miniaturized) {
                GHCellView *keyView = viewOf(keyWin);
                [keyWin makeFirstResponder:keyView];
                if ([keyView canType]) {
                    captureGuestKeyboard(ui->view.cb);
                    if ((wasSuspended || wasPaused) && ![keyView hasConfirmedFocus]) [keyView requestFocus];
                }
            }
        }
        refreshStatus();
    } else if (msg[@"cells"]) {
        // Without a session there is no table to own a window. A late layout
        // would otherwise leave one on the Mac that nothing can close.
        if (windows) layoutCells(ui,msg);
    }
    else if (msg[@"icon"]) {
        NSWindow *win = windows[msg[@"id"]];
        GHCellView *view = viewOf(win);
        if ([view.cell[@"pid"] isEqual:msg[@"pid"]]) {
            NSString *text = [msg[@"icon"] isKindOfClass:NSString.class] ? msg[@"icon"] : @"";
            NSData *png = [[NSData alloc] initWithBase64EncodedString:text options:0];
            NSImage *icon = windowIcon(png);
            if (icon) {
                view.icon = icon;
                win.miniwindowImage = dockIcon(icon);
                if (win.keyWindow) NSApp.applicationIconImage = dockIcon(icon);
            }
        }
    } else if ([msg[@"refused"] isKindOfClass:NSString.class] && windows) {
        NSString *kind = msg[@"refused"];
        NSString *key = [msg[@"id"] isKindOfClass:NSString.class] ? msg[@"id"] : nil;
        NSWindow *win = key ? windows[key] : nil;
        GHCellView *view = viewOf(win);
        if ([kind isEqual:@"focus"]) clearConfirmedFocus();
        if (view && [view.cell[@"pid"] isEqual:msg[@"pid"]]) {
            if ([kind isEqual:@"focus"]) {
                [view clearPendingKeys];
                [view clearPendingDrop];
            } else if ([kind isEqual:@"resize"]) {
                [view.resizeTimer invalidate];
                [view fitGuestSize];
            } else if ([kind isEqual:@"minimize"] || [kind isEqual:@"restore"]) {
                BOOL minimized = [view.cell[@"state"] isEqual:@"minimized"];
                view.syncing = YES;
                if (minimized && !win.miniaturized) [win miniaturize:nil];
                else if (!minimized && win.miniaturized) {
                    view.windowsRestored = YES;
                    [win deminiaturize:nil];
                }
                view.syncing = NO;
            }
        }
    } else if ([msg[@"redirected"] isKindOfClass:NSDictionary.class] && windows) {
        clearConfirmedFocus();
        NSDictionary *redir = msg[@"redirected"];
        NSString *from = [redir[@"from"] isKindOfClass:NSString.class] ? redir[@"from"] : nil;
        NSWindow *fromWin = from ? windows[from] : nil;
        GHCellView *fromView = viewOf(fromWin);
        if (fromView && [fromView.cell[@"pid"] isEqual:redir[@"pid"]]) {
            [fromView clearPendingKeys];
            [fromView clearPendingDrop];
        }
        NSString *to = [redir[@"to"] isKindOfClass:NSString.class] ? redir[@"to"] : nil;
        NSWindow *toWin = to ? windows[to] : nil;
        if (toWin && toWin.visible) {
            wantedFocus = toWin;
            if (lastFocus == toWin && !toWin.keyWindow) lastFocus = nil;
            applyFocus();
        }
    }
    if ([msg[@"error"] isKindOfClass:NSString.class]) {
        BOOL inSession = windows != nil;
        if (inSession && sessionHasSheet()) return;
        NSString *key = [msg[@"id"] isKindOfClass:NSString.class] ? msg[@"id"] : nil;
        NSWindow *target = key && inSession ? windows[key] : nil;
        if (target && !target.visible) target = nil;
        NSWindow *fallback = waiting ?: (GHAppWindowFocused() ? NSApp.keyWindow : nil);
        if (!fallback && inSession) {
            for (NSWindow *w in windows.allValues) {
                if (w.visible) { fallback = w; break; }
            }
        }
        NSWindow *owner = inSession ? (target ?: fallback) : ui->window;
        if (!owner || owner.attachedSheet) return;
        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = @"Osmose";
        alert.informativeText = msg[@"error"];
        BOOL offerScreen = inSession && [msg[@"show_screen"] boolValue];
        if (offerScreen) {
            [alert addButtonWithTitle:@"OK"];
            [alert addButtonWithTitle:@"Show Screen"];
        }
        if (inSession) {
            errorSheetOpen = YES;
            errorSheetOwner = owner;
        }
        [alert beginSheetModalForWindow:owner completionHandler:^(NSModalResponse response) {
            if (inSession && errorSheetOwner == owner) {
                errorSheetOwner = nil;
                errorSheetOpen = NO;
            }
            if (offerScreen && response == NSAlertSecondButtonReturn) ask(@"command", @"desktop");
        }];
    }
}
