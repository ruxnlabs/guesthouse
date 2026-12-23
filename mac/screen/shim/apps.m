/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import "screen_objc.h"
#import "osmose_icon.h"

// One viewer per machine. This state and all AppKit objects belong to the main thread.
extern void gh_apps_action(const char *, const char *, int32_t, int32_t);
extern void gh_apps_point(void *, const char *, double, double, double, double);

@interface GHCellView : NSView <NSWindowDelegate>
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
@property(nonatomic,strong) NSEvent *captionDown;
@property(nonatomic) BOOL draggingCaption;
@property(nonatomic,strong) NSMutableArray<NSEvent *> *pendingKeys;
@property(nonatomic) BOOL pendingKeysOverflow;
@property(nonatomic) NSUInteger pendingKeysGen;
- (void)clearPendingKeys;
- (void)activateForInput;
- (void)acceptFocus;
@end

static NSMutableDictionary<NSString *, NSWindow *> *windows;
// Windows may report a covered program before it ever has a picture.
static NSMutableDictionary<NSString *, NSString *> *covered;
static NSString *machineFolder;
static char *(*appPins)(const char *);
static NSImage *originalIcon;
static __weak NSWindow *lastFocus;
static __weak NSWindow *wantedFocus;
static BOOL blocked;
static BOOL layingOut;
static BOOL suspended;
static NSString *connectionNotice;
static NSWindow *waiting;
static NSTextField *statusLabel;
static id resignObserver;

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

static void applyFocus(void) {
    NSWindow *win = wantedFocus;
    if (!win || win == lastFocus || !NSApp.active || suspended || blocked || layingOut ||
        !win.visible || win.miniaturized || !viewOf(win).target) return;
    viewOf(win).syncing = YES;
    [win makeKeyAndOrderFront:nil];
    viewOf(win).syncing = NO;
    if (win.keyWindow) lastFocus = win;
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

@implementation GHCellView
- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }

- (void)layout {
    [super layout];
    [self sizePicture];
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

- (void)clearPendingKeys {
    _pendingKeys = nil;
    _pendingKeysOverflow = NO;
    _pendingKeysGen++;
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
- (void)windowDidBecomeKey:(NSNotification *)note {
    (void)note;
    if (!windows || !_cell || blocked || suspended) return;
    [self.window makeFirstResponder:self];
    if (!_syncing) [self requestFocus];
    NSApp.applicationIconImage = dockIcon(_icon);
    _cb.on_window_key_changed(_cb.ctx, NSApp.active && self.window.keyWindow && !self.window.attachedSheet);
    _cb.on_capture_keyboard(_cb.ctx);
}
- (void)windowDidResignKey:(NSNotification *)note {
    (void)note;
    [self clearPendingKeys];
    _cb.on_release_keyboard(_cb.ctx, true);
    _cb.on_window_key_changed(_cb.ctx, false);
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
- (void)windowDidChangeOcclusionState:(NSNotification *)note {
    (void)note;
    if (_cell) publishTargets(_presenter, _cb);
}
- (void)windowDidMiniaturize:(NSNotification *)note {
    [self windowDidChangeOcclusionState:note];
}
- (void)windowDidDeminiaturize:(NSNotification *)note {
    [self windowDidChangeOcclusionState:note];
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

- (void)point:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended) return;
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    gh_apps_point(_cb.ctx, [_cell[@"id"] UTF8String], p.x, p.y, self.bounds.size.width, self.bounds.size.height);
}
- (void)mouseMoved:(NSEvent *)event { [self point:event]; }
- (void)mouseDragged:(NSEvent *)event {
    if (_captionDown) {
        NSEvent *down = _captionDown;
        _captionDown = nil;
        _draggingCaption = YES;
        [self.window performWindowDragWithEvent:down];
    } else if (!_draggingCaption) [self point:event];
}
- (void)rightMouseDragged:(NSEvent *)event { [self point:event]; }
- (void)otherMouseDragged:(NSEvent *)event { [self point:event]; }
- (void)button:(NSEvent *)event down:(BOOL)down {
    if (!windows || !_cell || blocked || suspended) return;
    if (down) [self activateForInput];
    if (down) _cb.on_capture_keyboard(_cb.ctx);
    [self point:event];
    _cb.on_mouse_button(_cb.ctx, (int)event.buttonNumber, down);
}
- (void)mouseDown:(NSEvent *)event {
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    id rawCaption = _cell[@"caption"];
    NSDictionary *caption = [rawCaption isKindOfClass:NSDictionary.class] ? rawCaption : nil;
    // WinUI places live tabs and buttons in the caption. Delay the click
    // until we know whether the pointer is moving the Mac window.
    _draggingCaption = NO;
    BOOL captionHit = caption && ![_cell[@"popup"] boolValue] && p.y * _ratio < [caption[@"h"] doubleValue] &&
        (self.bounds.size.width - p.x) * _ratio > [caption[@"buttons_w"] doubleValue];
    _captionDown = captionHit ? event : nil;
    if (!captionHit) [self button:event down:YES];
}
- (void)mouseUp:(NSEvent *)event {
    if (_captionDown) [self button:_captionDown down:YES];
    _captionDown = nil;
    if (!_draggingCaption) [self button:event down:NO];
}
- (void)rightMouseDown:(NSEvent *)event { [self button:event down:YES]; }
- (void)rightMouseUp:(NSEvent *)event { [self button:event down:NO]; }
- (void)otherMouseDown:(NSEvent *)event { [self button:event down:YES]; }
- (void)otherMouseUp:(NSEvent *)event { [self button:event down:NO]; }
- (void)scrollWheel:(NSEvent *)event {
    if (!windows || !_cell || blocked || suspended) return;
    [self point:event];
    uint32_t gesture = event.phase & (NSEventPhaseBegan | NSEventPhaseMayBegin) ? 1 :
        ((event.phase | event.momentumPhase) & (NSEventPhaseEnded | NSEventPhaseCancelled) ? 2 : 0);
    _cb.on_scroll(_cb.ctx, event.scrollingDeltaX, event.scrollingDeltaY, event.hasPreciseScrollingDeltas, gesture);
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
    NSArray<NSEvent *> *keys = _pendingKeys;
    [self clearPendingKeys];
    if (!keys || !self.window.keyWindow || self.window.firstResponder != self) return;
    for (NSEvent *event in keys) {
        if (event.type == NSEventTypeFlagsChanged) [self flagsChanged:event];
        else if (event.type == NSEventTypeKeyUp) [self keyUp:event];
        else if (![self performKeyEquivalent:event]) [self keyDown:event];
    }
}
- (void)keyDown:(NSEvent *)event {
    if (![self deferKey:event]) _cb.on_key(_cb.ctx, event.keyCode, true, event.isARepeat);
}
- (void)keyUp:(NSEvent *)event {
    if (![self canType]) return;
    if (![_cell[@"focus"] boolValue]) {
        if (_pendingKeys) [self deferKey:event];
        return;
    }
    _cb.on_key(_cb.ctx, event.keyCode, false, false);
}
- (void)flagsChanged:(NSEvent *)event {
    if (event.keyCode != 54 && event.keyCode != 55 && ![self deferKey:event])
        _cb.on_flags_changed(_cb.ctx, event.keyCode, event.modifierFlags);
}
- (BOOL)performKeyEquivalent:(NSEvent *)event {
    if (event.type == NSEventTypeKeyDown &&
        GHClipboardShortcut(event.modifierFlags, event.charactersIgnoringModifiers)) {
        // Never defer a clipboard command for replay after a focus handoff.
        if (!blocked && !event.isARepeat && [_cell[@"focus"] boolValue] && self.window.firstResponder == self)
            GHSendClipboard(self.window, _cb);
        return YES;
    }
    // Let macOS keep its window and application shortcuts. The common editing
    // shortcuts use Control in a Windows application.
    if ((event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl |
                                NSEventModifierFlagOption)) == NSEventModifierFlagCommand) {
        NSString *key = event.charactersIgnoringModifiers.lowercaseString;
        if (key.length == 1 && [@"acvxzsyf" containsString:key]) {
            if ([self deferKey:event]) return YES;
            _cb.on_flags_changed(_cb.ctx, 59, event.modifierFlags | NSEventModifierFlagControl);
            _cb.on_key(_cb.ctx, event.keyCode, true, false);
            _cb.on_key(_cb.ctx, event.keyCode, false, false);
            _cb.on_flags_changed(_cb.ctx, 59, event.modifierFlags);
            return YES;
        }
    }
    return NO;
}
@end

@interface GHAppMenu : NSObject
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
@end
static GHAppMenu *menuTarget;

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
    rememberWindow(win);
    [viewOf(win) clearPendingKeys];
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
    blocked = [layout[@"blocked"] boolValue];
    [covered removeAllObjects];
    NSArray *cells = layout[@"cells"];
    CGFloat ratio = [layout[@"scale"] doubleValue] / 100;
    // The controller sends 100 to 500 percent. Never divide a size by anything else.
    if (!(ratio >= 1 && ratio <= 5)) ratio = 1;
    NSSet *present = [NSSet setWithArray:[cells valueForKey:@"id"]];
    for (NSString *key in windows.allKeys) if (![present containsObject:key]) removeWindow(key);
    NSMutableArray *ordered = [NSMutableArray array];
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
        if (!view.target) view.needsOrder = YES;
        view.target = nil;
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
        // A layout can still carry the old state while Windows acts on a Dock click.
        if (minimized != [old[@"state"] isEqual:@"minimized"]) {
            if (minimized && !win.miniaturized) [win miniaturize:nil];
            if (!minimized && win.miniaturized) [win deminiaturize:nil];
        }
        if (hidden || minimized) [win.parentWindow removeChildWindow:win];
        if (hidden) [win orderOut:nil];
        BOOL changed = view.ratio != ratio || ![old[@"cell"][@"w"] isEqual:r[@"w"]] ||
            ![old[@"cell"][@"h"] isEqual:r[@"h"]];
        if (hidden || minimized || changed) [view.resizeTimer invalidate];
        if (!hidden && !minimized) {
            view.ratio = ratio;
            if (!popup && view.positioned) [view fitGuestSize];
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
    layingOut = NO;
    publishTargets(ui->presenter, ui->view.cb);
    if (blocked) [ui->window makeKeyAndOrderFront:nil];
    else if (ui->window.visible) [ui->window orderOut:nil];
    wantedFocus = windows[focus];
    if (!wantedFocus) lastFocus = nil;
    applyFocus();
    if (focus && !blocked) [viewOf(windows[focus]) acceptFocus];
}

void gh_apps_update(GHScreenUI *ui, const char *json) {
    NSData *data = [NSData dataWithBytes:json length:strlen(json)];
    NSDictionary *msg = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    if (msg[@"folder"]) {
        machineFolder = msg[@"folder"];
        appPins = ui->view.cb.app_pins;
    }
    // Only the Mac's Open command may activate a background viewer.
    if ([msg[@"activate"] boolValue]) {
        lastFocus = nil;
        if (NSApp.hidden) [NSApp unhide:nil];
        if (!NSApp.active) [NSApp activate];
    }
    if (msg[@"begin"]) {
        watchVisibility();
        originalIcon = NSApp.applicationIconImage;
        windows = [NSMutableDictionary dictionary];
        covered = [NSMutableDictionary dictionary];
        ui->presenter.appTargets = @[];
        connectionNotice = msg[@"notice"];
        if (!resignObserver) {
            resignObserver = [NSNotificationCenter.defaultCenter
                addObserverForName:NSApplicationDidResignActiveNotification
                            object:NSApp
                             queue:NSOperationQueue.mainQueue
                        usingBlock:^(NSNotification *note) {
                            (void)note;
                            if (!windows || blocked || suspended) return;
                            for (NSWindow *win in windows.allValues) [viewOf(win) clearPendingKeys];
                            gh_apps_action("blur", "", 0, 0);
                        }];
        }
        refreshStatus();
        [ui->window orderOut:nil];
        if (ui->view.cb.on_visible) ui->view.cb.on_visible(ui->view.cb.ctx, false);
    } else if (msg[@"desktop"]) {
        layingOut = YES;
        if (resignObserver) {
            [NSNotificationCenter.defaultCenter removeObserver:resignObserver];
            resignObserver = nil;
        }
        if (windows) ui->view.cb.on_release_keyboard(ui->view.cb.ctx, true);
        // Make the desktop drawable before the presenter can take the last frame again.
        // A cancelled launch can still have the ordinary layer's original picture.
        if (windows && !ui->presenter.pictureLayer.contents) [ui->presenter showMetalLayer];
        for (NSString *key in windows.allKeys) removeWindow(key);
        showStatus(nil);
        if (windows) NSApp.applicationIconImage = originalIcon;
        windows = nil;
        layingOut = NO;
        covered = nil;
        blocked = NO;
        suspended = NO;
        connectionNotice = nil;
        lastFocus = nil;
        wantedFocus = nil;
        ui->presenter.appTargets = nil;
        GHScreenCallbacks cb = ui->view.cb;
        if (cb.on_app_targets) cb.on_app_targets(cb.ctx, false);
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
    } else if ([msg[@"refused"] isKindOfClass:NSString.class] && windows) {
        NSString *kind = msg[@"refused"];
        NSString *key = [msg[@"id"] isKindOfClass:NSString.class] ? msg[@"id"] : nil;
        NSWindow *win = key ? windows[key] : nil;
        GHCellView *view = viewOf(win);
        if (view && [view.cell[@"pid"] isEqual:msg[@"pid"]]) {
            if ([kind isEqual:@"focus"]) {
                [view clearPendingKeys];
            } else if ([kind isEqual:@"resize"]) {
                [view.resizeTimer invalidate];
                [view fitGuestSize];
            } else if ([kind isEqual:@"minimize"] || [kind isEqual:@"restore"]) {
                BOOL minimized = [view.cell[@"state"] isEqual:@"minimized"];
                view.syncing = YES;
                if (minimized && !win.miniaturized) [win miniaturize:nil];
                else if (!minimized && win.miniaturized) [win deminiaturize:nil];
                view.syncing = NO;
            }
        }
    } else if ([msg[@"redirected"] isKindOfClass:NSDictionary.class] && windows) {
        NSDictionary *redir = msg[@"redirected"];
        NSString *from = [redir[@"from"] isKindOfClass:NSString.class] ? redir[@"from"] : nil;
        NSWindow *fromWin = from ? windows[from] : nil;
        GHCellView *fromView = viewOf(fromWin);
        if (fromView && [fromView.cell[@"pid"] isEqual:redir[@"pid"]]) {
            [fromView clearPendingKeys];
        }
        NSString *to = [redir[@"to"] isKindOfClass:NSString.class] ? redir[@"to"] : nil;
        NSWindow *toWin = to ? windows[to] : nil;
        if (toWin && toWin.visible && !blocked && !suspended && NSApp.active) {
            viewOf(toWin).syncing = YES;
            [toWin makeKeyAndOrderFront:nil];
            viewOf(toWin).syncing = NO;
            lastFocus = toWin;
        }
    }
    if ([msg[@"error"] isKindOfClass:NSString.class]) {
        NSString *key = [msg[@"id"] isKindOfClass:NSString.class] ? msg[@"id"] : nil;
        NSWindow *target = key && windows ? windows[key] : nil;
        if (target && !target.visible) target = nil;
        NSWindow *fallback = waiting ?: NSApp.keyWindow;
        if (!fallback && windows) {
            for (NSWindow *w in windows.allValues) {
                if (w.visible) { fallback = w; break; }
            }
        }
        NSWindow *owner = windows ? (target ?: fallback) : ui->window;
        if (!owner || owner.attachedSheet) return;
        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = @"Osmose";
        alert.informativeText = msg[@"error"];
        BOOL offerScreen = windows && [msg[@"show_screen"] boolValue];
        if (offerScreen) {
            [alert addButtonWithTitle:@"OK"];
            [alert addButtonWithTitle:@"Show Screen"];
        }
        [alert beginSheetModalForWindow:owner completionHandler:offerScreen ? ^(NSModalResponse response) {
            if (response == NSAlertSecondButtonReturn) ask(@"command", @"desktop");
        } : nil];
    }
}
