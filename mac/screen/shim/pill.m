/* SPDX-License-Identifier: GPL-2.0-or-later */
#import "screen_objc.h"

@interface GHPillIconButton : NSButton
@property (nonatomic, strong) NSColor *normalBg;
@property (nonatomic, strong) NSColor *hoverBg;
@property (nonatomic, assign) BOOL hovered;
@property (nonatomic, strong, nullable) NSTrackingArea *hoverArea;
@end

@implementation GHPillIconButton
+ (instancetype)buttonWithSymbol:(NSString *)symbol
                            size:(CGFloat)size
                          radius:(CGFloat)radius
                        normalBg:(NSColor *)normalBg
                         hoverBg:(NSColor *)hoverBg
                          target:(id)target
                          action:(SEL)action {
    GHPillIconButton *b = [[GHPillIconButton alloc] initWithFrame:NSMakeRect(0, 0, size, size)];
    b.translatesAutoresizingMaskIntoConstraints = NO;
    b.bordered = NO;
    b.title = @"";
    b.target = target;
    b.action = action;
    b.focusRingType = NSFocusRingTypeNone;
    b.wantsLayer = YES;
    b.layer.cornerRadius = radius;
    b.normalBg = normalBg;
    b.hoverBg = hoverBg;
    b.layer.backgroundColor = normalBg.CGColor;
    [b setSymbol:symbol pointSize:(size >= 28.0 ? 12.5 : 11.0)];
    [NSLayoutConstraint activateConstraints:@[
        [b.widthAnchor constraintEqualToConstant:size],
        [b.heightAnchor constraintEqualToConstant:size],
    ]];
    return b;
}

- (void)setSymbol:(NSString *)symbol pointSize:(CGFloat)pt {
    NSImageSymbolConfiguration *cfg = [NSImageSymbolConfiguration configurationWithPointSize:pt weight:NSFontWeightMedium];
    NSImage *img = [NSImage imageWithSystemSymbolName:symbol accessibilityDescription:symbol];
    if (cfg && img) img = [img imageWithSymbolConfiguration:cfg];
    self.image = img;
    self.imagePosition = NSImageOnly;
    self.contentTintColor = [NSColor colorWithWhite:0.96 alpha:1.0];
}

- (void)applyBg {
    self.layer.backgroundColor = (self.enabled && self.hovered) ? self.hoverBg.CGColor : self.normalBg.CGColor;
}

- (void)setEnabled:(BOOL)enabled {
    [super setEnabled:enabled];
    self.alphaValue = enabled ? 1.0 : 0.4;
    [self applyBg];
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (self.hoverArea) [self removeTrackingArea:self.hoverArea];
    NSTrackingAreaOptions opts = NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways | NSTrackingInVisibleRect;
    self.hoverArea = [[NSTrackingArea alloc] initWithRect:NSZeroRect options:opts owner:self userInfo:nil];
    [self addTrackingArea:self.hoverArea];
}

- (void)mouseEntered:(NSEvent *)event {
    (void)event;
    self.hovered = YES;
    [self applyBg];
}

- (void)mouseExited:(NSEvent *)event {
    (void)event;
    self.hovered = NO;
    [self applyBg];
}
@end

@interface GHPillView () <NSMenuDelegate>
@property (nonatomic, strong) NSTextField *nameLabel;
@property (nonatomic, strong) NSView *hintBox;
@property (nonatomic, strong) NSTextField *hintLabel;
@property (nonatomic, strong) GHPillIconButton *pointerBtn;
@property (nonatomic, strong) GHPillIconButton *fullscreenBtn;
@property (nonatomic, strong) GHPillIconButton *moreBtn;
@property (nonatomic, strong) GHPillIconButton *minBtn;
@property (nonatomic, strong) GHPillIconButton *maxBtn;
@property (nonatomic, strong) GHPillIconButton *closeBtn;
@property (nonatomic, strong) NSMutableArray<NSString *> *sendKeyTitles;
@property (nonatomic, strong) NSString *systemName;
@property (nonatomic, assign) BOOL hasInput, pointerTaken, captured, running, hideBar, hasPicture, statsOn, isFullscreen;
@property (nonatomic, assign) BOOL menuOpen, summoned, shownState;
@property (nonatomic, strong, nullable) NSTimer *restTimer;
@property (nonatomic, strong, nullable) NSTimer *leaveTimer;
@end

@implementation GHPillView

static NSView *make_separator(void) {
    NSView *sep = [[NSView alloc] initWithFrame:NSZeroRect];
    sep.translatesAutoresizingMaskIntoConstraints = NO;
    sep.wantsLayer = YES;
    sep.layer.backgroundColor = [NSColor colorWithWhite:1.0 alpha:0.14].CGColor;
    [NSLayoutConstraint activateConstraints:@[
        [sep.widthAnchor constraintEqualToConstant:1.0],
        [sep.heightAnchor constraintEqualToConstant:18.0],
    ]];
    return sep;
}

- (instancetype)initWithTitle:(NSString *)title callbacks:(GHScreenCallbacks)cb {
    self = [super initWithFrame:NSZeroRect];
    if (!self) return nil;
    _cb = cb;
    _sendKeyTitles = [[NSMutableArray alloc] init];
    _systemName = @"machine";
    _shownState = YES;
    self.translatesAutoresizingMaskIntoConstraints = NO;
    self.wantsLayer = YES;
    self.layer.backgroundColor = [NSColor colorWithRed:10.0 / 255.0 green:11.0 / 255.0 blue:14.0 / 255.0 alpha:0.94].CGColor;
    self.layer.cornerRadius = 20.0;
    self.layer.borderWidth = 1.0;
    self.layer.borderColor = [NSColor colorWithWhite:1.0 alpha:0.12].CGColor;

    _nameLabel = [NSTextField labelWithString:(title ?: @"Screen")];
    _nameLabel.font = [NSFont systemFontOfSize:13.0 weight:NSFontWeightSemibold];
    _nameLabel.textColor = [NSColor colorWithWhite:0.96 alpha:1.0];
    _nameLabel.lineBreakMode = NSLineBreakByTruncatingTail;
    _nameLabel.maximumNumberOfLines = 1;
    [_nameLabel setContentCompressionResistancePriority:NSLayoutPriorityDefaultLow forOrientation:NSLayoutConstraintOrientationHorizontal];

    _hintBox = [[NSView alloc] initWithFrame:NSZeroRect];
    _hintBox.translatesAutoresizingMaskIntoConstraints = NO;
    _hintBox.wantsLayer = YES;
    _hintBox.layer.backgroundColor = [NSColor colorWithWhite:1.0 alpha:0.08].CGColor;
    _hintBox.layer.cornerRadius = 12.0;
    _hintLabel = [NSTextField labelWithString:@"Click to focus · ⌃⌥ releases"];
    _hintLabel.font = [NSFont systemFontOfSize:11.5 weight:NSFontWeightRegular];
    _hintLabel.textColor = [NSColor colorWithWhite:0.92 alpha:1.0];
    _hintLabel.lineBreakMode = NSLineBreakByTruncatingTail;
    _hintLabel.maximumNumberOfLines = 1;
    _hintLabel.translatesAutoresizingMaskIntoConstraints = NO;
    [_hintBox addSubview:_hintLabel];
    [NSLayoutConstraint activateConstraints:@[
        [_hintLabel.topAnchor constraintEqualToAnchor:_hintBox.topAnchor constant:4.0],
        [_hintLabel.bottomAnchor constraintEqualToAnchor:_hintBox.bottomAnchor constant:-4.0],
        [_hintLabel.leadingAnchor constraintEqualToAnchor:_hintBox.leadingAnchor constant:10.0],
        [_hintLabel.trailingAnchor constraintEqualToAnchor:_hintBox.trailingAnchor constant:-10.0],
    ]];

    NSColor *clear = NSColor.clearColor;
    NSColor *hover = [NSColor colorWithWhite:1.0 alpha:0.16];
    NSColor *winBg = [NSColor colorWithWhite:1.0 alpha:0.10];
    NSColor *winHover = [NSColor colorWithWhite:1.0 alpha:0.22];
    NSColor *closeHover = [NSColor colorWithRed:196.0 / 255.0 green:43.0 / 255.0 blue:28.0 / 255.0 alpha:1.0];

    _pointerBtn = [GHPillIconButton buttonWithSymbol:@"cursorarrow" size:28.0 radius:14.0 normalBg:clear hoverBg:hover target:self action:@selector(onPointer:)];
    _pointerBtn.toolTip = @"Take the Pointer";
    _pointerBtn.enabled = NO;

    _fullscreenBtn = [GHPillIconButton buttonWithSymbol:@"arrow.up.left.and.arrow.down.right" size:28.0 radius:14.0 normalBg:clear hoverBg:hover target:self action:@selector(onFullscreen:)];
    _fullscreenBtn.toolTip = @"Full Screen";

    _moreBtn = [GHPillIconButton buttonWithSymbol:@"ellipsis" size:28.0 radius:14.0 normalBg:clear hoverBg:hover target:self action:@selector(onMore:)];
    _moreBtn.toolTip = @"More";

    _minBtn = [GHPillIconButton buttonWithSymbol:@"minus" size:24.0 radius:12.0 normalBg:winBg hoverBg:winHover target:self action:@selector(onMinimize:)];
    _minBtn.toolTip = @"Minimize";
    _maxBtn = [GHPillIconButton buttonWithSymbol:@"plus" size:24.0 radius:12.0 normalBg:winBg hoverBg:winHover target:self action:@selector(onMaximize:)];
    _maxBtn.toolTip = @"Zoom";
    _closeBtn = [GHPillIconButton buttonWithSymbol:@"xmark" size:24.0 radius:12.0 normalBg:winBg hoverBg:closeHover target:self action:@selector(onClose:)];
    _closeBtn.toolTip = @"Close";

    NSStackView *stack = [NSStackView stackViewWithViews:@[
        _nameLabel,
        _hintBox,
        make_separator(),
        _pointerBtn,
        _fullscreenBtn,
        _moreBtn,
        make_separator(),
        _minBtn,
        _maxBtn,
        _closeBtn,
    ]];
    stack.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    stack.alignment = NSLayoutAttributeCenterY;
    stack.spacing = 5.0;
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    [self addSubview:stack];

    [NSLayoutConstraint activateConstraints:@[
        [self.heightAnchor constraintEqualToConstant:40.0],
        [_nameLabel.widthAnchor constraintLessThanOrEqualToConstant:180.0],
        [stack.leadingAnchor constraintEqualToAnchor:self.leadingAnchor constant:12.0],
        [stack.trailingAnchor constraintEqualToAnchor:self.trailingAnchor constant:-8.0],
        [stack.centerYAnchor constraintEqualToAnchor:self.centerYAnchor],
    ]];
    return self;
}

- (void)setMachineTitle:(NSString *)title {
    _nameLabel.stringValue = (title && title.length > 0) ? title : @"Screen";
}

- (void)refreshHint {
    if (_pointerTaken) {
        _hintLabel.stringValue = [NSString stringWithFormat:@"Pointer locked · tap ⌃⌥"];
        _hintBox.layer.backgroundColor = [NSColor.controlAccentColor colorWithAlphaComponent:0.85].CGColor;
        [_pointerBtn setSymbol:@"cursorarrow.click.2" pointSize:12.5];
        _pointerBtn.toolTip = @"Give the Pointer Back";
    } else if (_captured) {
        _hintLabel.stringValue = [NSString stringWithFormat:@"Captured in %@ · tap ⌃⌥", _systemName ?: @"machine"];
        _hintBox.layer.backgroundColor = [NSColor.controlAccentColor colorWithAlphaComponent:0.85].CGColor;
        [_pointerBtn setSymbol:@"cursorarrow" pointSize:12.5];
        _pointerBtn.toolTip = @"Take the Pointer";
    } else {
        _hintLabel.stringValue = @"Click to focus · ⌃⌥ releases";
        _hintBox.layer.backgroundColor = [NSColor colorWithWhite:1.0 alpha:0.08].CGColor;
        [_pointerBtn setSymbol:@"cursorarrow" pointSize:12.5];
        _pointerBtn.toolTip = @"Take the Pointer";
    }
}

- (void)setCaptureCaptured:(BOOL)captured pointerTaken:(BOOL)pointerTaken systemName:(NSString *)sys {
    _captured = captured;
    _pointerTaken = pointerTaken;
    if (sys && sys.length > 0) _systemName = sys;
    [self refreshHint];
}

- (void)setHasInput:(BOOL)hasInput pointerTaken:(BOOL)pointerTaken running:(BOOL)running hideBar:(BOOL)hideBar statsOn:(BOOL)statsOn hasPicture:(BOOL)hasPicture {
    _hasInput = hasInput;
    _pointerTaken = pointerTaken;
    _running = running;
    _hideBar = hideBar;
    _statsOn = statsOn;
    _hasPicture = hasPicture;
    _pointerBtn.enabled = hasInput;
    [self refreshHint];
    [self applyVisibility];
}

- (void)updateSendKeyTitles:(NSArray<NSString *> *)titles {
    [_sendKeyTitles setArray:titles ?: @[]];
}

- (void)setFullscreen:(BOOL)fullscreen {
    _isFullscreen = fullscreen;
    [_fullscreenBtn setSymbol:(fullscreen ? @"arrow.down.right.and.arrow.up.left" : @"arrow.up.left.and.arrow.down.right") pointSize:12.5];
    _fullscreenBtn.toolTip = fullscreen ? @"Exit Full Screen" : @"Full Screen";
    _minBtn.hidden = fullscreen;
    _maxBtn.hidden = fullscreen;
    [self applyVisibility];
}

- (BOOL)autoHideActive {
    return (_hideBar || _isFullscreen) && _hasPicture;
}

- (void)applyVisibility {
    BOOL shouldShow = ![self autoHideActive] || _menuOpen || _summoned;
    if (shouldShow == _shownState && ((shouldShow && !self.hidden) || (!shouldShow && self.hidden))) {
        return;
    }
    _shownState = shouldShow;
    if (shouldShow) self.hidden = NO;
    [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
        ctx.duration = 0.15;
        self.animator.alphaValue = shouldShow ? 1.0 : 0.0;
    } completionHandler:^{
        if (!self.shownState) self.hidden = YES;
    }];
}

- (void)invalidateTimers {
    [_restTimer invalidate];
    _restTimer = nil;
    [_leaveTimer invalidate];
    _leaveTimer = nil;
}

- (void)updatePointerY:(CGFloat)viewY inside:(BOOL)inside pointerLocked:(BOOL)locked {
    if (![self autoHideActive] || locked) {
        [self invalidateTimers];
        if (_summoned) {
            _summoned = NO;
            [self applyVisibility];
        }
        return;
    }
    if (!inside) {
        [_restTimer invalidate];
        _restTimer = nil;
        if (_summoned && !_menuOpen && !_leaveTimer) {
            __weak GHPillView *weak = self;
            _leaveTimer = [NSTimer scheduledTimerWithTimeInterval:0.6 repeats:NO block:^(NSTimer *t) {
                (void)t;
                GHPillView *s = weak;
                if (!s) return;
                s.leaveTimer = nil;
                s.summoned = NO;
                [s applyVisibility];
            }];
        }
        return;
    }

    [_leaveTimer invalidate];
    _leaveTimer = nil;
    CGFloat triggerEdge = _isFullscreen ? 2.0 : 16.0;
    CGFloat pillBottom = NSMaxY(self.frame) + 16.0;
    if (viewY <= triggerEdge) {
        if (!_summoned) {
            if (_isFullscreen) {
                _summoned = YES;
                [self applyVisibility];
            } else if (!_restTimer) {
                __weak GHPillView *weak = self;
                _restTimer = [NSTimer scheduledTimerWithTimeInterval:0.3 repeats:NO block:^(NSTimer *t) {
                    (void)t;
                    GHPillView *s = weak;
                    if (!s) return;
                    s.restTimer = nil;
                    s.summoned = YES;
                    [s applyVisibility];
                }];
            }
        }
    } else if (_summoned && viewY > pillBottom && !_menuOpen) {
        [_restTimer invalidate];
        _restTimer = nil;
        _summoned = NO;
        [self applyVisibility];
    } else if (viewY > pillBottom) {
        [_restTimer invalidate];
        _restTimer = nil;
    }
}

- (BOOL)containsWindowPoint:(NSPoint)viewPt {
    return !self.hidden && self.alphaValue > 0.05 && NSPointInRect(viewPt, self.frame);
}

- (void)onPointer:(id)sender { (void)sender; if (_cb.on_toggle_pointer) _cb.on_toggle_pointer(_cb.ctx); }
- (void)onFullscreen:(id)sender { (void)sender; [self.window toggleFullScreen:nil]; }
- (void)onMinimize:(id)sender { (void)sender; [self.window miniaturize:nil]; }
- (void)onMaximize:(id)sender { (void)sender; [self.window zoom:nil]; }
- (void)onClose:(id)sender { (void)sender; [self.window performClose:nil]; }
- (void)onToggleStats:(id)sender { (void)sender; if (_cb.on_toggle_stats) _cb.on_toggle_stats(_cb.ctx); }
- (void)onToggleHideBar:(id)sender { (void)sender; if (_cb.on_toggle_hide_bar) _cb.on_toggle_hide_bar(_cb.ctx); }
- (void)onShutDown:(id)sender { (void)sender; if (_cb.on_shut_down) _cb.on_shut_down(_cb.ctx); }

- (void)onSendKeyItem:(NSMenuItem *)item {
    if (_cb.on_send_keys_index) _cb.on_send_keys_index(_cb.ctx, (int)item.tag);
}

- (void)onMore:(id)sender {
    (void)sender;
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@""];
    menu.autoenablesItems = NO;
    menu.delegate = self;

    NSMenuItem *sendRoot = [[NSMenuItem alloc] initWithTitle:@"Send Keys" action:nil keyEquivalent:@""];
    sendRoot.enabled = _hasInput && _sendKeyTitles.count > 0;
    if (_sendKeyTitles.count > 0) {
        NSMenu *sub = [[NSMenu alloc] initWithTitle:@"Send Keys"];
        sub.autoenablesItems = NO;
        for (NSUInteger i = 0; i < _sendKeyTitles.count; i++) {
            NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:_sendKeyTitles[i] action:@selector(onSendKeyItem:) keyEquivalent:@""];
            it.target = self;
            it.tag = (NSInteger)i;
            it.enabled = _hasInput;
            [sub addItem:it];
        }
        sendRoot.submenu = sub;
    }
    [menu addItem:sendRoot];

    NSMenuItem *statsItem = [[NSMenuItem alloc] initWithTitle:@"Performance Overlay" action:@selector(onToggleStats:) keyEquivalent:@""];
    statsItem.target = self;
    statsItem.state = _statsOn ? NSControlStateValueOn : NSControlStateValueOff;
    [menu addItem:statsItem];

    NSMenuItem *hideItem = [[NSMenuItem alloc] initWithTitle:@"Hide the Bar" action:@selector(onToggleHideBar:) keyEquivalent:@""];
    hideItem.target = self;
    hideItem.state = _hideBar ? NSControlStateValueOn : NSControlStateValueOff;
    [menu addItem:hideItem];

    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *shutItem = [[NSMenuItem alloc] initWithTitle:@"Shut Down" action:@selector(onShutDown:) keyEquivalent:@""];
    shutItem.target = self;
    shutItem.enabled = _running;
    [menu addItem:shutItem];

    _menuOpen = YES;
    [self applyVisibility];
    [menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(0, NSHeight(_moreBtn.bounds) + 6.0) inView:_moreBtn];
}

- (void)menuDidClose:(NSMenu *)menu {
    (void)menu;
    _menuOpen = NO;
    [self applyVisibility];
}

- (void)mouseDown:(NSEvent *)event {
    if (event.clickCount == 2) {
        [self.window zoom:nil];
    } else {
        [self.window performWindowDragWithEvent:event];
    }
}
- (void)mouseUp:(NSEvent *)event { (void)event; }
- (void)rightMouseDown:(NSEvent *)event { (void)event; }
- (void)rightMouseUp:(NSEvent *)event { (void)event; }
@end
