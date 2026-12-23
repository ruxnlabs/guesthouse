/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import "screen_objc.h"
#import "osmose_icon.h"
#import <Carbon/Carbon.h>

// One viewer per machine. This state and all AppKit objects belong to the main thread.
extern void gh_apps_action(const char *, const char *, int32_t, int32_t);
extern void gh_apps_point(void *, const char *, double, double, double, double);

@interface GHNotePillView : NSView
@end
@implementation GHNotePillView
- (NSView *)hitTest:(NSPoint)point { (void)point; return nil; }
@end

@interface GHCellView : NSView <NSWindowDelegate, NSTextInputClient>
@property(nonatomic) GHScreenCallbacks cb;
@property(nonatomic,copy) NSDictionary *cell;
@property(nonatomic,strong) CAMetalLayer *picture;
@property(nonatomic,strong) NSImage *icon;
@property(nonatomic) double ratio;
@property(nonatomic) BOOL syncing;
@property(nonatomic) double pinchRemainder;
@property(nonatomic,copy) NSString *markedText;
@property(nonatomic) NSRange markedSelectedRange;
@property(nonatomic) BOOL textInserted;
@property(nonatomic) BOOL altForwarded;
@property(nonatomic,strong) NSTextField *markedPill;
@property(nonatomic,strong) GHNotePillView *notePill;
@property(nonatomic,strong) NSTextField *noteLabel;
@property(nonatomic,copy) NSString *pendingDrop;
@property(nonatomic) NSUInteger pendingDropGen;
@property(nonatomic,strong) NSMutableArray<NSEvent *> *pendingKeys;
@property(nonatomic) BOOL pendingKeysOverflow;
@property(nonatomic) NSUInteger pendingKeysGen;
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
static NSString *machineFolder;
static char *(*appPins)(const char *);
static NSImage *originalIcon;
static NSString *lastFocus;
static BOOL blocked;
static BOOL suspended;
static NSString *connectionNotice;
static NSWindow *waiting;
static NSTextField *statusLabel;
static __weak GHScreenView *cursorHost;
static __weak GHCellView *hoveredCell;
static __weak GHCellView *noteCell;
static NSUInteger blurGen;

void GHAppsSetCursorHost(GHScreenView *view) { cursorHost = view; }

// The Mac's sharpest screen, as a percentage Windows knows. Called off the main thread.
int32_t gh_apps_backing_percent(void) {
    __block CGFloat most = 1;
    dispatch_sync(dispatch_get_main_queue(), ^{
        for (NSScreen *screen in NSScreen.screens) most = MAX(most, screen.backingScaleFactor);
    });
    return (int32_t)MIN(most, 3) * 100;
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

static void cancelBlur(void) { blurGen++; }

static void scheduleBlur(void) {
    if (!windows || blocked || suspended) return;
    NSUInteger gen = ++blurGen;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 80 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
        if (blurGen != gen || !windows || blocked || suspended) return;
        if (!GHAppWindowFocused()) gh_apps_action("blur", "", 0, 0);
    });
}

void GHAppsApplicationActiveChanged(BOOL active, GHScreenCallbacks cb) {
    if (!windows) return;
    if (!active) {
        for (NSWindow *win in windows.allValues) {
            GHCellView *v = viewOf(win);
            [v clearPendingKeys];
            [v clearPendingDrop];
            [v discardMarked];
            v.altForwarded = NO;
        }
        [hoveredCell clearHovered];
        if (cb.on_release_keyboard) cb.on_release_keyboard(cb.ctx, true);
        scheduleBlur();
        return;
    }
    cancelBlur();
    if (!blocked && !suspended && GHAppWindowFocused()) {
        GHCellView *v = viewOf(NSApp.keyWindow);
        [NSApp.keyWindow makeFirstResponder:v];
        if (cb.on_capture_keyboard) cb.on_capture_keyboard(cb.ctx);
        if (![v.cell[@"focus"] boolValue]) [v requestFocus];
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
    if (!text.length || text.length > 128) return NO;
    for (NSUInteger i = 0; i < text.length; i++) {
        unichar c = [text characterAtIndex:i];
        if (c < 0x20 || c == 0x7F || (c >= 0x80 && c <= 0x9F)) return NO;
    }
    return YES;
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
    if (!windows || !_cell || blocked || suspended || self.inLiveResize || self.window.attachedSheet) return NO;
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
    }
    if (!_cell) {
        _pinchRemainder = 0;
        _altForwarded = NO;
        [self discardMarked];
        [self clearHovered];
        [self setNote:nil];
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
}

// The layer fills the view, including during live resize. Metal never has
// to draw a larger picture than the crop Windows supplied for this view.
- (void)sizePicture {
    NSDictionary *crop = _cell[@"cell"];
    CGSize size = self.bounds.size;
    CGFloat backing = self.window.backingScaleFactor ?: 1;
    CGFloat w = MAX(1, MIN([crop[@"w"] doubleValue], round(size.width * backing)));
    CGFloat h = MAX(1, MIN([crop[@"h"] doubleValue], round(size.height * backing)));
    CGFloat scale = MIN(1, MIN(4096 / w, 4096 / h));
    scale = MIN(scale, sqrt((4096.0 * 2160) / (w * h)));
    _picture.frame = self.bounds;
    _picture.drawableSize = CGSizeMake(MAX(1, floor(w * scale)), MAX(1, floor(h * scale)));
}

- (void)viewDidChangeBackingProperties {
    [super viewDidChangeBackingProperties];
    self.needsLayout = YES;
}

- (void)clearPendingKeys {
    _pendingKeys = nil;
    _pendingKeysOverflow = NO;
    _pendingKeysGen++;
}
- (void)clearPendingDrop {
    _pendingDrop = nil;
    _pendingDropGen++;
}
- (BOOL)canAcceptDropBoard:(NSPasteboard *)board source:(id)source mask:(NSDragOperation)mask {
    if (!windows || !_cell || blocked || suspended || [_cell[@"popup"] boolValue] ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"] ||
        self.window.attachedSheet) return NO;
    if (source == self || !(mask & NSDragOperationCopy) || !_cb.on_drop_files ||
        ![board.types containsObject:NSPasteboardTypeFileURL]) return NO;
    return YES;
}
- (BOOL)deliverPendingDropWhenReady:(BOOL)hostFocused {
    if (!_pendingDrop) return NO;
    if (!windows || !_cell || blocked || suspended || [_cell[@"popup"] boolValue] ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"] ||
        self.window.attachedSheet) {
        [self clearPendingDrop];
        return NO;
    }
    if (!hostFocused || ![_cell[@"focus"] boolValue]) return NO;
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
    if (![_cell[@"focus"] boolValue]) {
        _pendingKeys = [NSMutableArray array];
        _pendingKeysOverflow = NO;
        NSUInteger gen = ++_pendingKeysGen;
        __weak GHCellView *view = self;
        // The helper gives up after 800 ms. Never replay a failed handoff later.
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            if (view && view.pendingKeysGen == gen) [view clearPendingKeys];
        });
    }
    ask(@"focus", _cell[@"id"]);
}
- (void)activateForInput {
    if (!windows || !_cell || blocked || suspended || [_cell[@"popup"] boolValue]) return;
    NSWindow *win = self.window;
    if (!NSApp.active) [NSApp activate];
    if (win.miniaturized) [win deminiaturize:nil];
    [win makeKeyAndOrderFront:nil];
    [win makeFirstResponder:self];
    if (![_cell[@"focus"] boolValue] || [_cell[@"state"] isEqual:@"covered"]) [self requestFocus];
}
- (BOOL)resignFirstResponder {
    [self clearPendingKeys];
    [self discardMarked];
    _altForwarded = NO;
    if (_cb.on_release_keyboard) _cb.on_release_keyboard(_cb.ctx, true);
    return YES;
}
- (void)windowDidBecomeKey:(NSNotification *)note {
    (void)note;
    if (!windows || !_cell || blocked || suspended) return;
    cancelBlur();
    [self.window makeFirstResponder:self];
    if (!_syncing) [self requestFocus];
    NSApp.applicationIconImage = dockIcon(_icon);
    if (_cb.on_window_key_changed) _cb.on_window_key_changed(_cb.ctx, NSApp.active && self.window.keyWindow && !self.window.attachedSheet);
    if (_cb.on_capture_keyboard) _cb.on_capture_keyboard(_cb.ctx);
    [self tryDeliverPendingDrop];
}
- (void)windowDidResignKey:(NSNotification *)note {
    (void)note;
    [self clearPendingKeys];
    [self clearPendingDrop];
    [self discardMarked];
    _altForwarded = NO;
    if (_cb.on_release_keyboard) _cb.on_release_keyboard(_cb.ctx, true);
    if (_cb.on_window_key_changed) _cb.on_window_key_changed(_cb.ctx, false);
    if (windows && _cell) scheduleBlur();
}
- (void)windowWillBeginSheet:(NSNotification *)note {
    (void)note;
    [self clearPendingKeys];
    [self clearPendingDrop];
    [self discardMarked];
    _altForwarded = NO;
    [self clearHovered];
    if (_cb.on_release_keyboard) _cb.on_release_keyboard(_cb.ctx, true);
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
        if (_cb.on_capture_keyboard) _cb.on_capture_keyboard(_cb.ctx);
        if (![_cell[@"focus"] boolValue]) [self requestFocus];
    }
}
- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    ask(@"close", _cell[@"id"]);
    return NO; // An unsaved document can still ask a question.
}
- (void)windowWillMiniaturize:(NSNotification *)note {
    (void)note;
    if (!_syncing) ask(@"minimize", _cell[@"id"]);
}
- (void)windowDidDeminiaturize:(NSNotification *)note {
    (void)note;
    if (!_syncing) ask(@"restore", _cell[@"id"]);
}
- (void)windowDidResize:(NSNotification *)note {
    (void)note;
    if (!_syncing && !self.inLiveResize) [self sendSize];
}
- (void)viewDidEndLiveResize {
    [super viewDidEndLiveResize];
    [self sendSize];
}
- (void)sendSize {
    if (![_cell[@"resizable"] boolValue] || !_cell || _syncing) return;
    CGSize size = self.bounds.size;
    gh_apps_action("resize", [_cell[@"id"] UTF8String], round(size.width * _ratio), round(size.height * _ratio));
}

- (void)point:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended) return;
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    gh_apps_point(_cb.ctx, [_cell[@"id"] UTF8String], p.x, p.y, self.bounds.size.width, self.bounds.size.height);
}
- (void)mouseMoved:(NSEvent *)event {
    [self updateHoveredAtPoint:[self convertPoint:event.locationInWindow fromView:nil]];
    [self point:event];
}
- (void)mouseDragged:(NSEvent *)event { [self point:event]; }
- (void)rightMouseDragged:(NSEvent *)event { [self point:event]; }
- (void)otherMouseDragged:(NSEvent *)event { [self point:event]; }
- (void)syncModifiers:(NSEventModifierFlags)flags includeOption:(BOOL)includeOption {
    NSEventModifierFlags mask = NSEventModifierFlagShift | NSEventModifierFlagControl | 0x0007 | 0x2000;
    if (includeOption) mask |= NSEventModifierFlagOption | 0x0060;
    if (_cb.on_flags_changed) _cb.on_flags_changed(_cb.ctx, 0xFFFF, (uint64_t)(flags & mask));
}
- (void)button:(NSEvent *)event down:(BOOL)down {
    if (!windows || !_cell || blocked || suspended || self.window.attachedSheet) return;
    if (down) {
        [self activateForInput];
        if (_cb.on_capture_keyboard) _cb.on_capture_keyboard(_cb.ctx);
        if (event.modifierFlags & NSEventModifierFlagOption) _altForwarded = YES;
        [self syncModifiers:event.modifierFlags includeOption:YES];
    }
    [self point:event];
    if (_cb.on_mouse_button) _cb.on_mouse_button(_cb.ctx, (int)event.buttonNumber, down);
}
- (void)mouseDown:(NSEvent *)event { [self button:event down:YES]; }
- (void)mouseUp:(NSEvent *)event { [self button:event down:NO]; }
- (void)rightMouseDown:(NSEvent *)event { [self button:event down:YES]; }
- (void)rightMouseUp:(NSEvent *)event { [self button:event down:NO]; }
- (void)otherMouseDown:(NSEvent *)event { [self button:event down:YES]; }
- (void)otherMouseUp:(NSEvent *)event { [self button:event down:NO]; }
- (void)scrollWheel:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended || self.window.attachedSheet ||
        [_cell[@"state"] isEqual:@"covered"] || [_cell[@"state"] isEqual:@"minimized"]) return;
    [self point:event];
    if (_cb.on_scroll) _cb.on_scroll(_cb.ctx, event.scrollingDeltaX, event.scrollingDeltaY, event.hasPreciseScrollingDeltas,
        scrollGesturePhases(event.phase, event.momentumPhase));
}
- (void)magnifyWithEvent:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended || self.window.attachedSheet ||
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
        self.window.keyWindow && self.window.firstResponder == self &&
        ![_cell[@"state"] isEqual:@"covered"] && ![_cell[@"state"] isEqual:@"minimized"];
}
- (BOOL)deferKey:(NSEvent *)event {
    if (![self canType]) return YES;
    if ([_cell[@"focus"] boolValue]) return NO;
    if (_pendingKeysOverflow) return YES;
    [self requestFocus];
    if (_pendingKeys.count < 64) [_pendingKeys addObject:event];
    else {
        _pendingKeys = nil;
        _pendingKeysOverflow = YES;
    }
    return YES;
}
- (void)acceptFocus {
    if (![_cell[@"focus"] boolValue]) return;
    [self tryDeliverPendingDrop];
    NSArray<NSEvent *> *keys = _pendingKeys;
    [self clearPendingKeys];
    if (!keys || !self.window.keyWindow || self.window.firstResponder != self) return;
    for (NSEvent *event in keys) {
        if (event.type == NSEventTypeFlagsChanged) [self flagsChanged:event];
        else if (event.type == NSEventTypeKeyUp) [self keyUp:event];
        else if (![self performKeyEquivalent:event]) [self keyDown:event];
    }
}
- (void)sendChordCtrl:(BOOL)ctrl shift:(BOOL)shift key:(uint16_t)code restoreFlags:(NSEventModifierFlags)flags {
    if (code == 0xFFFF) return;
    NSEventModifierFlags want = (ctrl ? NSEventModifierFlagControl : 0) | (shift ? NSEventModifierFlagShift : 0);
    [self syncModifiers:want includeOption:NO];
    if (_cb.on_key) {
        _cb.on_key(_cb.ctx, code, true, false);
        _cb.on_key(_cb.ctx, code, false, false);
    }
    [self syncModifiers:flags includeOption:_altForwarded];
}

- (void)sendMenuShortcut:(unichar)ch {
    if (!windows || !_cell || blocked || suspended || [_cell[@"popup"] boolValue]) return;
    uint16_t code = keyCodeForShortcutChar(ch, NULL);
    if (code == 0xFFFF) return;
    if (![_cell[@"focus"] boolValue]) [self requestFocus];
    [self sendChordCtrl:YES shift:NO key:code restoreFlags:NSEvent.modifierFlags];
}

// NSTextInputClient: handles Mac Option characters, dead keys and macOS input methods.
- (void)insertText:(id)string replacementRange:(NSRange)replacementRange {
    (void)replacementRange;
    NSString *text = [string isKindOfClass:NSAttributedString.class] ? [(NSAttributedString *)string string] : string;
    _markedText = nil;
    _markedSelectedRange = NSMakeRange(NSNotFound, 0);
    [self updateMarkedPill];
    if (![self canType] || ![_cell[@"focus"] boolValue]) return;
    if ([text isKindOfClass:NSString.class] && isPrintableText(text)) {
        _textInserted = YES;
        if (_altForwarded) {
            _altForwarded = NO;
            [self syncModifiers:NSEvent.modifierFlags includeOption:NO];
        }
        gh_apps_action("text", text.UTF8String, 0, 0);
    }
}
- (void)setMarkedText:(id)string selectedRange:(NSRange)selectedRange replacementRange:(NSRange)replacementRange {
    (void)replacementRange;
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
        if (optOnly) {
            _altForwarded = YES;
            [self syncModifiers:event.modifierFlags includeOption:YES];
        }
    } else if ((mods & NSEventModifierFlagOption) && (mods & NSEventModifierFlagControl) && !_altForwarded) {
        _altForwarded = YES;
        [self syncModifiers:event.modifierFlags includeOption:YES];
    }
    if (_cb.on_key) _cb.on_key(_cb.ctx, event.keyCode, true, event.isARepeat);
}
- (void)keyUp:(NSEvent *)event {
    if (![self canType]) return;
    if (![_cell[@"focus"] boolValue]) {
        if (_pendingKeys) [self deferKey:event];
        return;
    }
    if (_cb.on_key) _cb.on_key(_cb.ctx, event.keyCode, false, false);
}
- (void)flagsChanged:(NSEvent *)event {
    if (event.keyCode == 54 || event.keyCode == 55) return;
    if (event.keyCode == 58 || event.keyCode == 61) {
        if (event.modifierFlags & NSEventModifierFlagOption) {
            if (!(event.modifierFlags & NSEventModifierFlagControl)) return;
            _altForwarded = YES;
            if (![self deferKey:event] && _cb.on_flags_changed) _cb.on_flags_changed(_cb.ctx, event.keyCode, event.modifierFlags);
            return;
        }
        if (!_altForwarded) return;
        _altForwarded = NO;
        if (![self deferKey:event] && _cb.on_flags_changed) _cb.on_flags_changed(_cb.ctx, event.keyCode, event.modifierFlags);
        return;
    }
    if (![self deferKey:event] && _cb.on_flags_changed) _cb.on_flags_changed(_cb.ctx, event.keyCode, event.modifierFlags);
}
- (BOOL)performKeyEquivalent:(NSEvent *)event {
    if (event.type != NSEventTypeKeyDown) return NO;
    unichar ch = shortcutChar(event, NULL);
    NSString *key = ch ? [NSString stringWithCharacters:&ch length:1] : @"";
    if (GHClipboardShortcut(event.modifierFlags, key)) {
        // Never defer a clipboard command for replay after a focus handoff.
        if (!blocked && !event.isARepeat && [_cell[@"focus"] boolValue] && self.window.firstResponder == self)
            GHSendClipboard(self.window, _cb);
        return YES;
    }
    NSEventModifierFlags mods = event.modifierFlags &
        (NSEventModifierFlagCommand | NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagShift);
    if (!(mods & NSEventModifierFlagCommand)) return NO;
    // macOS keeps its own application, hide, minimize, settings and window-switch shortcuts.
    if (ch == 'q' || ch == 'h' || ch == 'm' || ch == ',' || ch == '\t' || ch == '`') return NO;
    if (mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift) && ch == 'w') {
        if (!event.isARepeat && windows && _cell && !blocked && !suspended && ![_cell[@"popup"] boolValue])
            [self.window performClose:nil];
        return YES;
    }
    if (mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift) && ch == 'z') {
        if ([self deferKey:event]) return YES;
        [self sendChordCtrl:YES shift:NO key:keyCodeForShortcutChar('y', NULL) restoreFlags:event.modifierFlags];
        return YES;
    }
    // Command+arrows jump to line or document boundaries (and extend selection with Shift).
    if (mods == NSEventModifierFlagCommand || mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift)) {
        BOOL hasShift = (mods & NSEventModifierFlagShift) != 0;
        uint16_t code = event.keyCode;
        if (code == 0x7B || code == 0x7C || code == 0x7D || code == 0x7E) {
            if ([self deferKey:event]) return YES;
            BOOL doc = (code == 0x7E || code == 0x7D);
            uint16_t target = (code == 0x7B || code == 0x7E) ? 0x73 : 0x77; // Home / End
            [self sendChordCtrl:doc shift:hasShift key:target restoreFlags:event.modifierFlags];
            return YES;
        }
        if (!hasShift && code == 0x33) {
            // Command+Backspace deletes from the caret to the start of the line.
            if ([self deferKey:event]) return YES;
            [self sendChordCtrl:NO shift:YES key:0x73 restoreFlags:0];
            [self sendChordCtrl:NO shift:NO key:0x33 restoreFlags:event.modifierFlags];
            return YES;
        }
    }
    // Common editing, tab and document shortcuts map Command to Control in Windows.
    if (mods == NSEventModifierFlagCommand && key.length == 1 && [@"acvxzsyfntwpro" containsString:key]) {
        if ([self deferKey:event]) return YES;
        if (event.isARepeat && [@"wntops" containsString:key]) return YES;
        [self sendChordCtrl:YES shift:NO key:event.keyCode restoreFlags:event.modifierFlags];
        return YES;
    }
    if (mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift) &&
        key.length == 1 && [@"acvxsfntpro" containsString:key]) {
        if ([self deferKey:event]) return YES;
        if (event.isARepeat && [@"ntops" containsString:key]) return YES;
        [self sendChordCtrl:YES shift:YES key:event.keyCode restoreFlags:event.modifierFlags];
        return YES;
    }
    return NO;
}
@end

static GHCellView *frontOsmoseView(void) {
    if (!windows || blocked || suspended) return nil;
    NSWindow *w = NSApp.keyWindow ?: NSApp.mainWindow;
    if (!w || w.attachedSheet || ![windows.allValues containsObject:w]) return nil;
    GHCellView *v = viewOf(w);
    if (!v.cell || [v.cell[@"popup"] boolValue] ||
        [v.cell[@"state"] isEqual:@"covered"] || [v.cell[@"state"] isEqual:@"minimized"]) {
        return nil;
    }
    return v;
}

void GHAppsSetNote(NSString *note) {
    if (!note.length || !windows) {
        [noteCell setNote:nil];
        noteCell = nil;
        return;
    }
    GHCellView *target = frontOsmoseView();
    if (!target && noteCell && noteCell.cell && ![noteCell.cell[@"popup"] boolValue]) target = noteCell;
    if (!target) {
        for (NSWindow *win in windows.allValues) {
            GHCellView *v = viewOf(win);
            if (v.cell && ![v.cell[@"popup"] boolValue] &&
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

static NSImage *menuIcon(NSImage *icon) {
    if (!icon) return nil;
    NSImage *small = [icon copy];
    small.size = NSMakeSize(16, 16);
    return small;
}

static NSString *menuTitle(NSString *title);

@interface GHAppMenu : NSObject <NSMenuDelegate, NSMenuItemValidation>
@end
@implementation GHAppMenu
- (void)desktop:(id)sender { (void)sender; ask(@"command", @"desktop"); }
- (void)open:(NSMenuItem *)item { ask(@"command", item.representedObject); }
- (void)raise:(NSMenuItem *)item {
    if (blocked || suspended) return;
    NSString *key = item.representedObject;
    if (covered[key]) {
        if (!NSApp.active) [NSApp activate];
        ask(@"focus", key);
    } else {
        [viewOf(windows[key]) activateForInput];
    }
}
- (void)raiseWindow:(NSMenuItem *)item {
    NSWindow *win = item.representedObject;
    if ([win isKindOfClass:NSWindow.class]) {
        if (win.miniaturized) [win deminiaturize:nil];
        [win makeKeyAndOrderFront:nil];
    }
}
- (void)sendShortcut:(NSMenuItem *)item {
    GHCellView *v = frontOsmoseView();
    NSString *spec = item.representedObject;
    if (v && [spec isKindOfClass:NSString.class] && spec.length) {
        [v sendMenuShortcut:[spec characterAtIndex:0]];
    }
}
- (void)sendMacClipboard:(id)sender {
    (void)sender;
    GHCellView *v = frontOsmoseView();
    if (v) {
        if ([v.cell[@"focus"] boolValue]) GHSendClipboard(v.window, v.cb);
        return;
    }
    if (!GHAppsActive() && cursorHost && cursorHost.window.keyWindow && !cursorHost.window.attachedSheet) {
        GHSendClipboard(cursorHost.window, cursorHost.cb);
    }
}
- (BOOL)validateMenuItem:(NSMenuItem *)item {
    if (item.action == @selector(sendShortcut:)) return frontOsmoseView() != nil;
    if (item.action == @selector(sendMacClipboard:)) {
        return frontOsmoseView() != nil ||
               (!GHAppsActive() && cursorHost && cursorHost.window.keyWindow && !cursorHost.window.attachedSheet);
    }
    if (item.action == @selector(desktop:)) return GHAppsActive();
    if (item.action == @selector(raise:)) return !blocked && !suspended;
    return YES;
}
- (void)menuNeedsUpdate:(NSMenu *)menu {
    BOOL osmose = GHAppsActive();
    if ([menu.title isEqualToString:@"File"]) {
        [menu itemWithTag:101].hidden = !osmose;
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
            if (!covered[key] && ![viewOf(windows[key]).cell[@"popup"] boolValue]) [shown addObject:key];
        }
        [shown sortUsingComparator:^NSComparisonResult(NSString *a, NSString *b) {
            NSComparisonResult r = [windows[a].title localizedCaseInsensitiveCompare:windows[b].title];
            return r != NSOrderedSame ? r : [a compare:b];
        }];
        NSArray<NSString *> *hidden = [covered.allKeys sortedArrayUsingComparator:^NSComparisonResult(NSString *a, NSString *b) {
            NSComparisonResult r = [covered[a] localizedCaseInsensitiveCompare:covered[b]];
            return r != NSOrderedSame ? r : [a compare:b];
        }];
        if (shown.count || hidden.count) {
            NSMenuItem *sep = [NSMenuItem separatorItem];
            sep.tag = 202;
            [menu addItem:sep];
        }
        for (NSString *key in shown) {
            NSWindow *win = windows[key];
            NSMenuItem *it = [menu addItemWithTitle:menuTitle(win.title) action:@selector(raise:) keyEquivalent:@""];
            it.target = self;
            it.representedObject = key;
            it.image = menuIcon(viewOf(win).icon);
            it.state = (win == NSApp.keyWindow) ? NSControlStateValueOn : NSControlStateValueOff;
            it.tag = 202;
        }
        for (NSString *key in hidden) {
            NSMenuItem *it = [menu addItemWithTitle:menuTitle(covered[key]) action:@selector(raise:) keyEquivalent:@""];
            it.target = self;
            it.representedObject = key;
            it.image = menuIcon(viewOf(windows[key]).icon);
            it.tag = 202;
        }
    } else {
        NSMutableArray<NSWindow *> *open = [NSMutableArray array];
        for (NSWindow *w in NSApp.windows) {
            if (w.visible && (w.styleMask & NSWindowStyleMaskTitled)) [open addObject:w];
        }
        if (open.count) {
            NSMenuItem *sep = [NSMenuItem separatorItem];
            sep.tag = 202;
            [menu addItem:sep];
            for (NSWindow *w in open) {
                NSString *t = w.title.length ? w.title : @"Guesthouse Screen";
                NSMenuItem *it = [menu addItemWithTitle:menuTitle(t) action:@selector(raiseWindow:) keyEquivalent:@""];
                it.target = self;
                it.representedObject = w;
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
    addShortcutItem(fileMenu, @"New", @"n", NSEventModifierFlagCommand, @"n");
    addShortcutItem(fileMenu, @"New Tab", @"t", NSEventModifierFlagCommand, @"t");
    addShortcutItem(fileMenu, @"Open…", @"o", NSEventModifierFlagCommand, @"o");
    [fileMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *closeTab = addShortcutItem(fileMenu, @"Close Tab", @"w", NSEventModifierFlagCommand, @"w");
    closeTab.tag = 101;
    closeTab.hidden = !GHAppsActive();
    NSMenuItem *closeWin = [fileMenu addItemWithTitle:@"Close Window" action:@selector(performClose:) keyEquivalent:@"w"];
    closeWin.keyEquivalentModifierMask = GHAppsActive()
        ? (NSEventModifierFlagCommand | NSEventModifierFlagShift)
        : NSEventModifierFlagCommand;
    closeWin.tag = 102;
    [fileMenu addItem:[NSMenuItem separatorItem]];
    addShortcutItem(fileMenu, @"Save", @"s", NSEventModifierFlagCommand, @"s");
    addShortcutItem(fileMenu, @"Reload", @"r", NSEventModifierFlagCommand, @"r");
    [fileMenu addItem:[NSMenuItem separatorItem]];
    addShortcutItem(fileMenu, @"Print…", @"p", NSEventModifierFlagCommand, @"p");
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
    if (connectionNotice) showStatus(connectionNotice);
    else if (blocked || windows.count > 0) showStatus(nil);
    else if (covered.count) showStatus(@"Choose a window in the Dock menu. For more room, close or minimize another one.");
    else showStatus(@"No windows yet. Open a program in Guesthouse or use the Dock menu.");
}

// A title bar shortens its text itself. A menu grows to the width of the screen.
static NSString *menuTitle(NSString *title) {
    if (title.length <= 80) return title;
    NSRange whole = [title rangeOfComposedCharacterSequencesForRange:NSMakeRange(0, 79)];
    return [[title substringWithRange:whole] stringByAppendingString:@"…"];
}

static void append(NSMenu *menu, NSString *title, NSString *key, NSWindow *win) {
    NSMenuItem *item = [menu addItemWithTitle:menuTitle(title) action:win ? @selector(raise:) : @selector(open:) keyEquivalent:@""];
    item.target = menuTarget;
    item.representedObject = key;
    if (win) item.image = viewOf(win).icon;
}

NSMenu *GHAppsDockMenu(void) {
    if (!machineFolder) return nil;
    NSString *flag = [machineFolder stringByAppendingPathComponent:@"app-windows"];
    if (!windows && ![NSFileManager.defaultManager fileExistsAtPath:flag]) return nil;
    if (!menuTarget) menuTarget = [[GHAppMenu alloc] init];
    NSMenu *menu = [[NSMenu alloc] init];
    for (NSString *key in windows) {
        NSWindow *win = windows[key];
        if (!covered[key] && ![viewOf(win).cell[@"popup"] boolValue]) append(menu, win.title, key, win);
    }
    for (NSString *key in covered) {
        NSMenuItem *item = [menu addItemWithTitle:menuTitle(covered[key]) action:@selector(raise:) keyEquivalent:@""];
        item.target = menuTarget;
        item.representedObject = key;
        item.image = viewOf(windows[key]).icon;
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
    view.cb = ui->view.cb;
    view.wantsLayer = YES;
    view.picture = [CAMetalLayer layer];
    [GHMetalPresenter configureMetalLayer:view.picture device:ui->presenter.metalLayer.device format:GH_FMT_BGRA8];
    view.picture.contentsGravity = kCAGravityResize;
    [view.layer addSublayer:view.picture];
    // A menu, tooltip or other borderless piece has no title bar to say where it is from.
    // The Mac draws this line over the guest's picture, so the guest cannot paint it away.
    if (popup) {
        view.layer.borderWidth = 1;
        view.layer.borderColor = NSColor.systemBlueColor.CGColor;
    }
    win.contentView = view;
    win.initialFirstResponder = view;
    win.delegate = view;
    [win center];
    if (!popup) {
        CGFloat offset = (windows.count % 7) * 24;
        [win setFrameOrigin:NSMakePoint(win.frame.origin.x + offset, win.frame.origin.y - offset)];
    }
    return win;
}

static void removeWindow(NSString *key) {
    NSWindow *win = windows[key];
    [viewOf(win) clearPendingKeys];
    viewOf(win).cell = nil;
    [win.parentWindow removeChildWindow:win];
    // AppKit hides a child with its parent and shows the parent again with the
    // child. A dialog or menu that stays must not bring a closed window back.
    for (NSWindow *child in win.childWindows.copy) [win removeChildWindow:child];
    [win close];
    [windows removeObjectForKey:key];
}

static void layoutCells(GHScreenUI *ui, NSDictionary *layout) {
    blocked = [layout[@"blocked"] boolValue];
    [covered removeAllObjects];
    NSArray *cells = layout[@"cells"];
    CGFloat ratio = [layout[@"scale"] doubleValue] / 100;
    // The controller sends 100 to 500 percent. Never divide a size by anything else.
    if (!(ratio >= 1 && ratio <= 5)) ratio = 1;
    NSSet *present = [NSSet setWithArray:[cells valueForKey:@"id"]];
    for (NSString *key in windows.allKeys) if (![present containsObject:key]) removeWindow(key);
    NSMutableArray *targets = [NSMutableArray array];
    NSString *focus = nil;
    for (NSDictionary *cell in cells) {
        NSString *key = cell[@"id"];
        if (![key isKindOfClass:NSString.class] || !key.length) continue;
        NSDictionary *r = cell[@"cell"];
        BOOL popup = [cell[@"popup"] boolValue];
        BOOL hidden = [cell[@"state"] isEqual:@"covered"] || blocked;
        NSString *name = [cell[@"title"] length] ? cell[@"title"] : cell[@"exe"];
        NSString *title = name.length ? [@"Windows — " stringByAppendingString:name] : @"Windows";
        if (hidden && !blocked && !popup) covered[key] = title;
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
        NSDictionary *old = view.cell;
        view.cell = cell;
        if (win.keyWindow && [old[@"focus"] boolValue] && ![cell[@"focus"] boolValue]) {
            view.cb.on_release_keyboard(view.cb.ctx, true);
            if (!blocked && !suspended && !hidden && !minimized) view.cb.on_capture_keyboard(view.cb.ctx);
        }
        if (hidden || minimized) [view clearPendingKeys];
        // A WinUI modal prompt can take away WS_THICKFRAME temporarily.
        if (!popup && [cell[@"resizable"] boolValue] != !!(win.styleMask & NSWindowStyleMaskResizable)) {
            win.styleMask ^= NSWindowStyleMaskResizable;
            [win makeFirstResponder:view];
        }
        win.title = title;
        if (minimized && !win.miniaturized) [win miniaturize:nil];
        if (!minimized && win.miniaturized && [old[@"state"] isEqual:@"minimized"]) [win deminiaturize:nil];
        if (hidden) [win orderOut:nil];
        if (!hidden && !minimized) {
            if (!view.inLiveResize && (view.ratio != ratio || ![old[@"cell"][@"w"] isEqual:r[@"w"]] ||
                ![old[@"cell"][@"h"] isEqual:r[@"h"]])) {
                NSPoint top = NSMakePoint(NSMinX(win.frame), NSMaxY(win.frame));
                [win setContentSize:size];
                [win setFrameTopLeftPoint:top];
            }
            view.ratio = ratio;
            if (!win.visible && !win.miniaturized) [win orderFront:nil];
            if (fresh && !popup && !focus) focus = key;
            if (!popup && [cell[@"focus"] boolValue]) focus = key;
            if (!fresh && [cell[@"maximized"] unsignedIntValue] > [old[@"maximized"] unsignedIntValue]) {
                view.syncing = NO;
                [win performZoom:nil];
            }
            // The crop can shrink while AppKit keeps the same point size.
            if (fresh || ![old[@"cell"][@"w"] isEqual:r[@"w"]] || ![old[@"cell"][@"h"] isEqual:r[@"h"]])
                [view sizePicture];
            GHAppTarget *target = [[GHAppTarget alloc] init];
            target.layer = view.picture;
            target.screen = CGSizeMake([layout[@"screen"][@"w"] doubleValue], [layout[@"screen"][@"h"] doubleValue]);
            target.crop = CGRectMake([r[@"x"] doubleValue], [r[@"y"] doubleValue], [r[@"w"] doubleValue], [r[@"h"] doubleValue]);
            [targets addObject:target];
        }
        view.syncing = NO;
    }
    // Resolve ownership after every parent has been created, including nested menus.
    for (NSDictionary *cell in cells) {
        NSWindow *win = windows[cell[@"id"]];
        BOOL popup = [cell[@"popup"] boolValue];
        NSWindow *parent = windows[popup ? cell[@"parent"] : cell[@"owner"]];
        if (!win || !win.visible) continue;
        if (parent != win.parentWindow) {
            [win.parentWindow removeChildWindow:win];
            NSWindow *ancestor = parent;
            while (ancestor && ancestor != win) ancestor = ancestor.parentWindow;
            if (!ancestor && parent) [parent addChildWindow:win ordered:NSWindowAbove];
        }
        if (popup && parent) {
            NSRect frame = [parent convertRectToScreen:parent.contentView.bounds];
            [win setFrameTopLeftPoint:NSMakePoint(NSMinX(frame)+[cell[@"rel"][@"x"] doubleValue]/ratio,
                NSMaxY(frame)-[cell[@"rel"][@"y"] doubleValue]/ratio)];
        }
    }
    refreshStatus();
    ui->presenter.appTargets = blocked ? nil : targets;
    if (blocked) [ui->window makeKeyAndOrderFront:nil];
    else if (ui->window.visible) [ui->window orderOut:nil];
    if (focus && !suspended && ![focus isEqual:lastFocus] && NSApp.active) {
        NSWindow *win = windows[focus];
        viewOf(win).syncing = YES;
        [win makeKeyAndOrderFront:nil];
        viewOf(win).syncing = NO;
    }
    lastFocus = focus;
    if (focus && !blocked) [viewOf(windows[focus]) acceptFocus];
}

void gh_apps_update(GHScreenUI *ui, const char *json) {
    NSData *data = [NSData dataWithBytes:json length:strlen(json)];
    NSDictionary *msg = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    if (msg[@"folder"]) {
        machineFolder = msg[@"folder"];
        appPins = ui->view.cb.app_pins;
    }
    if (msg[@"begin"]) {
        originalIcon = NSApp.applicationIconImage;
        windows = [NSMutableDictionary dictionary];
        covered = [NSMutableDictionary dictionary];
        ui->presenter.appTargets = @[];
        connectionNotice = msg[@"notice"];
        refreshStatus();
        [ui->window orderOut:nil];
    } else if (msg[@"desktop"]) {
        if (windows) ui->view.cb.on_release_keyboard(ui->view.cb.ctx, true);
        for (NSString *key in windows.allKeys) removeWindow(key);
        showStatus(nil);
        if (windows) NSApp.applicationIconImage = originalIcon;
        windows = nil;
        covered = nil;
        blocked = NO;
        suspended = NO;
        connectionNotice = nil;
        lastFocus = nil;
        ui->presenter.appTargets = nil;
        [ui->window makeKeyAndOrderFront:nil];
        ui->view.cb.on_visible(ui->view.cb.ctx, true);
    } else if (msg[@"notice"] && windows) {
        connectionNotice = [msg[@"notice"] isKindOfClass:NSString.class] ? msg[@"notice"] : nil;
        suspended = [msg[@"suspended"] boolValue];
        if (suspended && !blocked) {
            for (NSWindow *win in windows.allValues) [viewOf(win) clearPendingKeys];
            ui->view.cb.on_release_keyboard(ui->view.cb.ctx, true);
        } else if (!suspended && !blocked && NSApp.keyWindow && [windows.allValues containsObject:NSApp.keyWindow]) {
            ui->view.cb.on_capture_keyboard(ui->view.cb.ctx);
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
    }
    if ([msg[@"error"] isKindOfClass:NSString.class]) {
        NSWindow *owner = windows ? (waiting ?: NSApp.keyWindow) : ui->window;
        if (!owner || owner.attachedSheet) return;
        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = @"Osmose";
        alert.informativeText = msg[@"error"];
        [alert beginSheetModalForWindow:owner completionHandler:nil];
    }
}
