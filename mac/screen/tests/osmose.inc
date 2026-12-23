/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
// Include inside the local AppKit replay immediately before its final PASS.
assert([b.title isEqual:@"Windows — Notepad"]);
for (int side = 32; side <= 64; side *= 2) {
    NSBitmapImageRep *bitmap = [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL
        pixelsWide:side pixelsHigh:side bitsPerSample:8 samplesPerPixel:4 hasAlpha:YES
        isPlanar:NO colorSpaceName:NSDeviceRGBColorSpace bytesPerRow:0 bitsPerPixel:0];
    NSData *png = [bitmap representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
    assert(png.length && (windowIcon(png) != nil) == (side == 64));
}
assert(!windowIcon([@"Not an icon" dataUsingEncoding:NSUTF8StringEncoding]));
puts("Windows title and 64x64 Dock PNG OK");
// The fixture still claims key-window status and confirmed Windows focus.
// Events queued before Show Screen must no longer reach the input callbacks.
NSEvent *late = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
    modifierFlags:0 timestamp:0 windowNumber:fixture.windowNumber context:nil
    characters:@"h" charactersIgnoringModifiers:@"h" isARepeat:NO keyCode:4];
[input keyDown:late];
[input keyUp:late];
assert(keys == 5 && ups == 5 && !input.pendingKeys);
update(&ui,@{@"begin":@YES});
input.cell = @{@"id":@"2", @"focus":@YES, @"state":@"covered"};
[input keyDown:late];
[input keyUp:late];
assert(keys == 5 && ups == 5 && !input.pendingKeys);
update(&ui,@{@"desktop":@YES});
puts("Late keyboard events after Show Screen and on a covered window ignored");
update(&ui,@{@"begin":@YES,@"notice":@"Waiting for Windows"});
assert(waiting.visible && [statusLabel.stringValue isEqual:@"Waiting for Windows"]);
NSWindow *panel = waiting;
update(&ui,@{@"notice":@"Sign in to Windows and open GuesthouseOsmose.exe."});
assert(panel == waiting && [statusLabel.stringValue containsString:@"GuesthouseOsmose.exe"]);
update(&ui,@{@"notice":NSNull.null});
layout(@[editor]);
assert(!waiting && windows.count == 1);
update(&ui,@{@"notice":@"Paused",@"suspended":@YES});
assert(waiting.visible && suspended);
input.cell = editor;
[input keyDown:late];
[input keyUp:late];
assert(keys == 5 && ups == 5);
update(&ui,@{@"notice":NSNull.null,@"suspended":@NO});
assert(!waiting && !suspended && windows.count == 1);
[ui.presenter presentLayerSurface:NULL format:GH_FMT_BGRA8];
assert(ui.presenter.metalLayer.hidden);
update(&ui,@{@"desktop":@YES});
assert(ui.window.visible && !waiting && !GHAppsActive());
assert(!ui.presenter.appTargets && !ui.presenter.metalLayer.hidden && ui.presenter.pictureLayer.hidden);
puts("Waiting, sign-in hint, pause, recovery and second desktop return OK");
update(&ui,@{@"begin":@YES});
NSMutableDictionary *third = [editor mutableCopy];
third[@"id"] = @"8";
third[@"title"] = @"Third window";
third[@"state"] = @"covered";
third[@"focus"] = @NO;
layout(@[editor, explorer, third]);
NSMenu *dock = GHAppsDockMenu();
NSInteger pos = [dock indexOfItemWithRepresentedObject:@"8"];
// The replay can run behind another app. Even then every shown cell has a crop.
GHMetalPresenter *cellPresenter = ui.presenter;
void (^checkTargets)(NSUInteger) = ^(NSUInteger expected) {
    NSUInteger crops = 0, visible = 0;
    for (NSWindow *win in windows.allValues) {
        GHAppTarget *crop = viewOf(win).target;
        if (!crop) continue;
        crops++;
        BOOL seen = win.visible && !win.miniaturized && win.onActiveSpace && !NSApp.hidden &&
            (win.occlusionState & NSWindowOcclusionStateVisible);
        assert([cellPresenter.appTargets containsObject:crop] == seen);
        visible += seen;
    }
    assert(crops == expected && cellPresenter.appTargets.count == visible);
};
assert(pos >= 0 && !windows[@"8"]);
checkTargets(2);
int previous = focused;
[dock performActionForItemAtIndex:pos];
assert(focused == previous + 1 && !windows[@"8"]);
third[@"state"] = @"shown";
third[@"cell"] = @{@"x":@0,@"y":@800,@"w":@360,@"h":@250};
layout(@[editor, explorer, third]);
assert(windows[@"8"].visible && !covered.count);
checkTargets(3);
NSWindow *hiddenCell = windows[@"8"];
[hiddenCell orderOut:nil];
[viewOf(hiddenCell) windowDidChangeOcclusionState:
    [NSNotification notificationWithName:NSWindowDidChangeOcclusionStateNotification object:hiddenCell]];
checkTargets(3);
assert(![cellPresenter.appTargets containsObject:viewOf(hiddenCell).target]);
[hiddenCell orderFront:nil];
[viewOf(hiddenCell) windowDidChangeOcclusionState:
    [NSNotification notificationWithName:NSWindowDidChangeOcclusionStateNotification object:hiddenCell]];
checkTargets(3);
assert(GHAppsDockMenu().numberOfItems == 5);
layout(@[editor, explorer]);
assert([GHAppsDockMenu() indexOfItemWithRepresentedObject:@"8"] == -1);
update(&ui,@{@"desktop":@YES});
puts("Third program selectable in Dock before its first picture, then visible and removed OK");
{
    update(&ui, @{@"begin":@YES});
    layout(@[editor]);
    NSWindow *win = windows[@"2"];
    NSMutableDictionary *iconic = [editor mutableCopy];
    iconic[@"state"] = @"minimized";
    iconic[@"focus"] = @NO;
    iconic[@"cell"] = @{@"x":@0,@"y":@0,@"w":@0,@"h":@0};
    void (^waitForDock)(BOOL) = ^(BOOL minimized) {
        NSDate *limit = [NSDate dateWithTimeIntervalSinceNow:2];
        while (win.miniaturized != minimized && limit.timeIntervalSinceNow > 0)
            [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
        assert(win.miniaturized == minimized);
    };
    [win miniaturize:nil];
    waitForDock(YES);
    layout(@[editor]);
    assert(win.miniaturized && !ui.presenter.appTargets.count);
    layout(@[iconic]);
    [win deminiaturize:nil];
    waitForDock(NO);
    int before = minimized;
    layout(@[iconic]);
    [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.5]];
    assert(!win.miniaturized && minimized == before);
    layout(@[editor]);
    assert(!win.miniaturized && win.visible);
    layout(@[iconic]);
    waitForDock(YES);
    update(&ui, @{@"desktop":@YES});
    puts("A stale layout during minimize or restore leaves the Dock alone");
}
{
    update(&ui, @{@"begin":@YES});
    layout(@[editor]);
    NSWindow *win = windows[@"2"];
    GHCellView *view = viewOf(win);
    NSSize original = view.bounds.size;
    [win setContentSize:NSMakeSize(original.width + 80, original.height - 30)];
    [view viewDidEndLiveResize];
    assert(view.resizeTimer.valid);
    layout(@[editor]);
    assert(view.bounds.size.width > original.width);
    int sent = resized;
    [view.resizeTimer fire];
    assert(NSEqualSizes(view.bounds.size, original) && resized == sent);
    [win setContentSize:NSMakeSize(original.width + 60, original.height)];
    [view viewDidEndLiveResize];
    NSMutableDictionary *accepted = [editor mutableCopy];
    accepted[@"cell"] = @{@"x":@0,@"y":@0,@"w":@600,@"h":@390};
    update(&ui, @{@"scale":@150, @"screen":@{@"w":@1920, @"h":@1080}, @"cells":@[accepted]});
    assert(!view.resizeTimer.valid && NSEqualSizes(view.bounds.size, NSMakeSize(400, 260)));
    update(&ui, @{@"desktop":@YES});
    puts("A refused size snaps back without a layout, a changed crop settles immediately");
}
{
    NSString *oldFolder = machineFolder;
    machineFolder = NSUUID.UUID.UUIDString;
    NSString *firstMachine = machineFolder;
    NSMutableDictionary *doc = [editor mutableCopy];
    doc[@"app"] = @"C:\\Tools\\Editor.exe";
    doc[@"resizable"] = @YES;
    doc[@"cell"] = @{@"x":@0,@"y":@0,@"w":@700,@"h":@480};
    NSMutableDictionary *dialog = [doc mutableCopy];
    dialog[@"id"] = @"10";
    dialog[@"owner"] = @"2";
    dialog[@"focus"] = @YES;
    dialog[@"cell"] = @{@"x":@800,@"y":@0,@"w":@300,@"h":@240};
    doc[@"focus"] = @NO;
    update(&ui, @{@"begin":@YES});
    layout(@[doc]);
    NSWindow *win = windows[@"2"];
    NSRect area = win.screen.visibleFrame;
    [win setFrame:NSMakeRect(NSMinX(area) + 32, NSMinY(area) + 32, 500, 350) display:NO];
    NSRect saved = win.frame;
    layout(@[dialog, doc]);
    NSWindow *prompt = windows[@"10"];
    assert(prompt.parentWindow == win && NSContainsRect(area, prompt.frame));
    assert(fabs(NSMidX(prompt.frame) - NSMidX(win.frame)) <= 1);
    assert(fabs(NSMidY(prompt.frame) - NSMidY(win.frame)) <= 1);
    assert(wantedFocus == prompt && (!lastFocus || lastFocus.keyWindow || !NSApp.active));
    layout(@[doc]);
    assert(!positions().count);
    update(&ui, @{@"desktop":@YES});
    assert(NSEqualRects(savedFrame(programOf(doc)), saved));
    machineFolder = NSUUID.UUID.UUIDString;
    assert(NSIsEmptyRect(savedFrame(programOf(doc))));
    machineFolder = firstMachine;
    update(&ui, @{@"begin":@YES});
    int calls = resized;
    layout(@[doc]);
    assert(NSEqualRects(windows[@"2"].frame, saved) && resized == calls + 1);
    layout(@[doc]);
    assert(resized == calls + 1);
    update(&ui, @{@"desktop":@YES});
    [NSUserDefaults.standardUserDefaults removeObjectForKey:positionsKey()];
    machineFolder = oldFolder;
    puts("A dialog follows its owner, only the program's Mac frame returns on this machine");
}

// Cursor tracking inside Osmose cells, at 1/ratio scale, leaving nothing behind on exit or removal.
{
    update(&ui, @{@"begin":@YES});
    update(&ui, @{@"scale":@200, @"screen":@{@"w":@1920,@"h":@1080}, @"cells":@[editor]});
    GHCellView *cv = viewOf(windows[@"2"]);
    assert(cv.trackingAreas.count >= 1);
    assert(fabs([cv cursorScale] - 0.5) < 0.001);
    assert([cv cursorInsideAtPoint:NSMakePoint(40, 40)]);
    assert(![cv cursorInsideAtPoint:NSMakePoint(1, 40)]);
    assert(![cv cursorInsideAtPoint:NSMakePoint(cv.bounds.size.width - 1, 40)]);
    assert(![cv cursorInsideAtPoint:NSMakePoint(40, cv.bounds.size.height - 1)]);
    assert([cv cursorInsideAtPoint:NSMakePoint(40, 1)]);
    [cv updateHoveredAtPoint:NSMakePoint(40, 40)];
    assert(hoveredCell == cv);
    [cv updateHoveredAtPoint:NSMakePoint(1, 40)];
    assert(hoveredCell == nil);
    [cv updateHoveredAtPoint:NSMakePoint(40, 40)];
    assert(hoveredCell == cv);
    update(&ui, @{@"scale":@150, @"screen":@{@"w":@1920,@"h":@1080}, @"cells":@[editor]});
    assert(fabs([cv cursorScale] - (1.0 / 1.5)) < 0.001);
    update(&ui, @{@"desktop":@YES});
    assert(hoveredCell == nil);
    puts("Osmose cursor tracking, scale and cleanup OK");
}

// Trackpad scroll momentum phases and pinch-to-zoom accumulator.
{
    assert(scrollGesturePhases(NSEventPhaseMayBegin, NSEventPhaseNone) == 1);
    assert(scrollGesturePhases(NSEventPhaseBegan, NSEventPhaseNone) == 1);
    assert(scrollGesturePhases(NSEventPhaseChanged, NSEventPhaseNone) == 0);
    // Finger lift must keep remainder for momentum instead of emitting End.
    assert(scrollGesturePhases(NSEventPhaseEnded, NSEventPhaseNone) == 0);
    assert(scrollGesturePhases(NSEventPhaseNone, NSEventPhaseBegan) == 0);
    assert(scrollGesturePhases(NSEventPhaseNone, NSEventPhaseChanged) == 0);
    assert(scrollGesturePhases(NSEventPhaseNone, NSEventPhaseEnded) == 2);
    assert(scrollGesturePhases(NSEventPhaseNone, NSEventPhaseCancelled) == 2);
    assert(scrollGesturePhases(NSEventPhaseCancelled, NSEventPhaseNone) == 2);

    double rem = 0;
    assert(pinchSteps(&rem, NSEventPhaseBegan, 0.05) == 0);
    assert(pinchSteps(&rem, NSEventPhaseChanged, 0.05) == 1);
    assert(fabs(rem - 0.02) < 1e-6);
    // Reversing drops the positive remainder.
    assert(pinchSteps(&rem, NSEventPhaseChanged, -0.05) == 0);
    assert(pinchSteps(&rem, NSEventPhaseChanged, -0.04) == -1);
    assert(pinchSteps(&rem, NSEventPhaseChanged, 5.0) == 10);
    assert(pinchSteps(&rem, NSEventPhaseEnded, 0.01) == 0 && rem == 0);
    puts("Osmose scroll momentum and pinch accumulator OK");
}

// Clicks, shaky clicks, tab drags and double-clicks inside the Windows caption reach Windows directly.
{
    update(&ui, @{@"begin":@YES});
    NSMutableDictionary *tabbed = [editor mutableCopy];
    tabbed[@"caption"] = @{@"h":@48, @"buttons_w":@138};
    layout(@[tabbed]);
    NSWindow *w = windows[@"2"];
    GHCellView *v = viewOf(w);
    NSPoint origin = w.frame.origin;
    CGFloat topY = v.bounds.size.height - 10; // Flipped y = 10, inside caption.h.
    int before = clicked;
    NSEvent *down1 = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(60, topY)
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil eventNumber:1 clickCount:1 pressure:1];
    NSEvent *jitter = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDragged location:NSMakePoint(62, topY)
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil eventNumber:2 clickCount:1 pressure:1];
    NSEvent *drag = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDragged location:NSMakePoint(120, topY)
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil eventNumber:3 clickCount:1 pressure:1];
    NSEvent *up1 = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp location:NSMakePoint(120, topY)
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil eventNumber:4 clickCount:1 pressure:0];
    NSEvent *down2 = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(160, topY)
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil eventNumber:5 clickCount:2 pressure:1];
    NSEvent *up2 = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp location:NSMakePoint(160, topY)
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil eventNumber:6 clickCount:2 pressure:0];
    [v mouseDown:down1];
    assert(clicked == before + 1);
    [v mouseDragged:jitter];
    [v mouseDragged:drag];
    [v mouseUp:up1];
    [v mouseDown:down2];
    [v mouseUp:up2];
    assert(clicked == before + 2);
    assert(NSEqualPoints(w.frame.origin, origin));
    update(&ui, @{@"desktop":@YES});
    puts("Osmose caption clicks, tab drags and double-clicks pass through OK");
}

// Sheet/resign/app-deactivation release modifiers, schedule and cancel blur, and click-to-focus syncs modifiers.
{
    update(&ui, @{@"begin":@YES});
    layout(@[explorer, editor]);
    GHCellView *v1 = viewOf(windows[@"1"]);
    GHCellView *v2 = viewOf(windows[@"2"]);
    [v2 updateHoveredAtPoint:NSMakePoint(40, 40)];
    assert(hoveredCell == v2);
    NSUInteger gen0 = blurGen;
    NSNotification *note = [NSNotification notificationWithName:NSWindowWillBeginSheetNotification object:windows[@"2"]];
    [v2 windowWillBeginSheet:note];
    assert(hoveredCell == nil && blurGen == gen0 + 1 && !v2.pendingKeys);
    // Becoming key on another Osmose window cancels the pending blur.
    [v1 windowDidBecomeKey:[NSNotification notificationWithName:NSWindowDidBecomeKeyNotification object:windows[@"1"]]];
    assert(blurGen == gen0 + 2);
    // Deactivating the app clears hover and schedules blur; reactivating cancels it.
    [v1 updateHoveredAtPoint:NSMakePoint(40, 40)];
    GHAppsApplicationActiveChanged(NO, v1.cb);
    assert(hoveredCell == nil && blurGen == gen0 + 3);
    GHAppsApplicationActiveChanged(YES, v1.cb);
    assert(blurGen == gen0 + 4);
    assert([v1 resignFirstResponder]);
    // Shift+Click on an unfocused Osmose window activates and clicks cleanly.
    int beforeClick = clicked;
    NSEvent *shiftClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(40, 40)
        modifierFlags:NSEventModifierFlagShift timestamp:0 windowNumber:windows[@"1"].windowNumber
        context:nil eventNumber:1 clickCount:1 pressure:1];
    [v1 mouseDown:shiftClick];
    assert(clicked == beforeClick + 1);
    // While layingOut is YES, transient key/resign notifications neither request focus nor schedule blur.
    int focBeforeLayout = focused;
    NSUInteger blurBeforeLayout = blurGen;
    wantedFocus = windows[@"2"];
    lastFocus = windows[@"2"];
    layingOut = YES;
    [v1 windowDidBecomeKey:[NSNotification notificationWithName:NSWindowDidBecomeKeyNotification object:windows[@"1"]]];
    [v2 windowDidResignKey:[NSNotification notificationWithName:NSWindowDidResignKeyNotification object:windows[@"2"]]];
    layingOut = NO;
    assert(focused == focBeforeLayout && blurGen == blurBeforeLayout && wantedFocus == windows[@"2"] && lastFocus == nil);
    // Activating W1 updates wantedFocus so a following applyFocus cannot yank focus back to W2.
    [v1 activateForInput];
    assert(wantedFocus == windows[@"1"]);
    // Refused or redirected focus and suspended notices clear pending drops and update wantedFocus.
    v1.pendingDrop = @"[\"/tmp/drop.txt\"]";
    update(&ui, @{@"refused":@"focus", @"id":@"1", @"pid":@1});
    assert(v1.pendingDrop == nil);
    v1.pendingDrop = @"[\"/tmp/drop.txt\"]";
    update(&ui, @{@"redirected":@{@"from":@"1", @"to":@"2", @"pid":@1}});
    assert(v1.pendingDrop == nil && wantedFocus == windows[@"2"]);
    v2.pendingDrop = @"[\"/tmp/drop.txt\"]";
    [v2 updateHoveredAtPoint:NSMakePoint(40, 40)];
    update(&ui, @{@"notice":@"Paused", @"suspended":@YES});
    assert(v2.pendingDrop == nil && hoveredCell == nil);
    update(&ui, @{@"notice":NSNull.null, @"suspended":@NO});
    // Reviewer #1: File -> Close Tab on unfocused B must be disabled when offered and must not fire
    // Ctrl+W while Windows still has focus on A.
    layout(@[explorer, editor]); // explorer ("1", focus=NO), editor ("2", focus=YES)
    v1 = viewOf(windows[@"1"]);
    v2 = viewOf(windows[@"2"]);
    int kMenu0 = keys, uMenu0 = ups;
    NSMenu *chkBar = GHAppsBuildMainMenu();
    NSMenuItem *closeTabItem = [[chkBar itemAtIndex:1].submenu itemWithTag:101];
    assert(closeTabItem != nil);
    NSWindow *savedWin1 = windows[@"1"];
    [fixture orderFront:nil];
    windows[@"1"] = fixture;
    input.cell = explorer; // Unfocused window B in a key fixture.
    assert(focusedOsmoseViewInWindow(fixture) == nil);
    assert(![menuTarget validateMenuItem:closeTabItem]);
    [input sendMenuShortcut:'w'];
    assert(keys == kMenu0 && ups == uMenu0);
    // Once B has confirmed focus, both offering and sending succeed.
    NSMutableDictionary *focusedB = [explorer mutableCopy];
    focusedB[@"focus"] = @YES;
    input.cell = focusedB;
    setConfirmedFocus(input);
    assert(focusedOsmoseViewInWindow(fixture) == input);
    [input sendMenuShortcut:'w'];
    assert(keys == kMenu0 + 1 && ups == uMenu0 + 1);
    // Re-check #2: window with focus=true still cached becomes key -> drops confirmed focus
    // immediately so Ctrl+W does not go out before confirmation, and stays blocked after a
    // rate-limited refusal (no error sheet) until a fresh layout confirms focus.
    int kRef0 = keys, uRef0 = ups, focRef0 = focused;
    [input windowDidBecomeKey:[NSNotification notificationWithName:NSWindowDidBecomeKeyNotification object:fixture]];
    assert(focused == focRef0 + 1 && ![input hasConfirmedFocus]);
    assert(focusedOsmoseViewInWindow(fixture) == nil);
    [input sendMenuShortcut:'w'];
    assert(keys == kRef0 && ups == uRef0);
    NSEvent *cmdWUnconf = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
        context:nil characters:@"w" charactersIgnoringModifiers:@"w" isARepeat:NO keyCode:0x0D];
    assert([input performKeyEquivalent:cmdWUnconf] && keys == kRef0 && ups == uRef0 && input.pendingKeys.count == 1);
    // Simulate a refusal where ErrorGate withheld the error sheet (no "error" key).
    update(&ui, @{@"refused":@"focus", @"id":@"1", @"pid":@1});
    assert(![input hasConfirmedFocus] && !input.pendingKeys && !fixture.attachedSheet);
    [input sendMenuShortcut:'w'];
    assert(keys == kRef0 && ups == uRef0);
    // Even if a refusal arrives directly while confirmed (with no sheet), confirmed focus clears.
    setConfirmedFocus(input);
    assert([input hasConfirmedFocus]);
    update(&ui, @{@"refused":@"focus", @"id":@"1", @"pid":@1});
    assert(![input hasConfirmedFocus]);
    [input sendMenuShortcut:'w'];
    assert(keys == kRef0 && ups == uRef0);
    [input clearPendingKeys];
    windows[@"1"] = savedWin1;
    [fixture orderOut:nil];
    // Reviewer #2: Option-click unfocused B, release Option before focus confirms -> Alt releases at once.
    NSEvent *optClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(40, 40)
        modifierFlags:NSEventModifierFlagOption timestamp:0 windowNumber:windows[@"1"].windowNumber
        context:nil eventNumber:1 clickCount:1 pressure:1];
    [v1 mouseDown:optClick];
    assert(lastFlagCode == 0xFFFF && (guest.flags & NSEventModifierFlagOption));
    int flagsBeforeUp = flagEvents;
    NSEvent *optUp = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:windows[@"1"].windowNumber context:nil
        characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:58];
    [v1 flagsChanged:optUp];
    assert(flagEvents == flagsBeforeUp + 1 &&
           lastFlagCode == 0xFFFF && !(guest.flags & NSEventModifierFlagOption));
    [v1 clearPendingKeys];
    // Re-check #3: Option-click a borderless popup, then release Option over its key parent ->
    // the parent releases the Alt sent by the popup.
    NSMutableDictionary *popupForAlt = [editor mutableCopy];
    popupForAlt[@"id"] = @"13";
    popupForAlt[@"popup"] = @YES;
    popupForAlt[@"parent"] = @"2";
    popupForAlt[@"focus"] = @NO;
    layout(@[editor, popupForAlt]);
    GHCellView *parentView = viewOf(windows[@"2"]);
    GHCellView *popupView = viewOf(windows[@"13"]);
    NSEvent *popOptClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(20, 20)
        modifierFlags:NSEventModifierFlagOption timestamp:0 windowNumber:windows[@"13"].windowNumber
        context:nil eventNumber:1 clickCount:1 pressure:1];
    [popupView mouseDown:popOptClick];
    assert(lastFlagCode == 0xFFFF && (guest.flags & NSEventModifierFlagOption));
    int flagsBeforePopUp = flagEvents;
    NSEvent *parentOptUp = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:windows[@"2"].windowNumber context:nil
        characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:58];
    [parentView flagsChanged:parentOptUp];
    assert(flagEvents == flagsBeforePopUp + 1 &&
           lastFlagCode == 0xFFFF && !(guest.flags & NSEventModifierFlagOption));
    // Reviewer #3: A has focus, hand-over to B begins, Windows accepts B and A is chosen again before
    // a layout arrives -> A's cached focus was dropped immediately, so A requests focus and defers keys.
    layout(@[explorer, editor]);
    v1 = viewOf(windows[@"1"]);
    v2 = viewOf(windows[@"2"]);
    assert([v2.cell[@"focus"] boolValue] && ![v1.cell[@"focus"] boolValue]);
    [v1 requestFocus];
    assert(![v2.cell[@"focus"] boolValue]);
    int focBeforeBack = focused;
    [v2 requestFocus];
    assert(focused == focBeforeBack + 1 && v2.pendingKeys != nil);
    [v2 clearPendingKeys];
    // Typing in A before a layout confirms A must defer instead of leaking into B.
    input.cell = v2.cell;
    int kLeak0 = keys;
    NSEvent *aKey = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"a" charactersIgnoringModifiers:@"a" isARepeat:NO keyCode:0x00];
    [input keyDown:aKey];
    assert(keys == kLeak0 && input.pendingKeys.count == 1);
    [input clearPendingKeys];
    [v1 clearPendingKeys];
    update(&ui, @{@"desktop":@YES});
    puts("Osmose sheet/focus release, blur scheduling and click-to-focus modifiers OK");
}

// Cmd+W vs Cmd+Shift+W, US/German/Russian shortcut resolution, Option chars and dead keys.
{
    TISInputSourceRef (^findLayout)(NSString *) = ^TISInputSourceRef(NSString *sourceId) {
        NSDictionary *filter = @{(__bridge NSString *)kTISPropertyInputSourceID: sourceId};
        CFArrayRef list = TISCreateInputSourceList((__bridge CFDictionaryRef)filter, true);
        TISInputSourceRef found = (list && CFArrayGetCount(list) > 0) ? (TISInputSourceRef)CFRetain(CFArrayGetValueAtIndex(list, 0)) : NULL;
        if (list) CFRelease(list);
        return found;
    };
    TISInputSourceRef usSrc = findLayout(@"com.apple.keylayout.ABC") ?: findLayout(@"com.apple.keylayout.US");
    TISInputSourceRef deSrc = findLayout(@"com.apple.keylayout.German");
    TISInputSourceRef ruSrc = findLayout(@"com.apple.keylayout.Russian");
    const UCKeyboardLayout *us = layoutDataOf(usSrc);
    const UCKeyboardLayout *de = layoutDataOf(deSrc);
    const UCKeyboardLayout *ru = layoutDataOf(ruSrc);
    assert(us && de && ru);
    // Reverse lookup matches each Latin layout's Y/Z placement.
    assert(keyCodeForShortcutChar('z', us) == 0x06 && keyCodeForShortcutChar('y', us) == 0x10);
    assert(keyCodeForShortcutChar('z', de) == 0x10 && keyCodeForShortcutChar('y', de) == 0x06);
    // Verify real macOS uchr Option characters and dead-key composition on US and German layouts.
    assert(translateKeyCode(0x25, (optionKey >> 8) & 0xFF, de) == '@');
    assert(translateKeyCode(0x17, (optionKey >> 8) & 0xFF, de) == '[');
    assert(translateKeyCode(0x0E, (optionKey >> 8) & 0xFF, de) == 0x20AC); // €
    assert(translateKeyCode(0x05, (optionKey >> 8) & 0xFF, us) == 0x00A9); // ©
    {
        // US Option+E (dead acute) then E -> é; German dead acute (0x18) then E -> é.
        UInt32 dead = 0; UniChar out[4] = {0}; UniCharCount n = 0;
        assert(UCKeyTranslate(us, 0x0E, kUCKeyActionDown, (optionKey >> 8) & 0xFF, LMGetKbdType(), 0, &dead, 4, &n, out) == noErr && dead != 0);
        assert(UCKeyTranslate(us, 0x0E, kUCKeyActionDown, 0, LMGetKbdType(), 0, &dead, 4, &n, out) == noErr && n == 1 && out[0] == 0x00E9);
        dead = 0; n = 0;
        assert(UCKeyTranslate(de, 0x18, kUCKeyActionDown, 0, LMGetKbdType(), 0, &dead, 4, &n, out) == noErr && dead != 0);
        assert(UCKeyTranslate(de, 0x0E, kUCKeyActionDown, 0, LMGetKbdType(), 0, &dead, 4, &n, out) == noErr && n == 1 && out[0] == 0x00E9);
        // Russian physical keys produce Cyrillic without modifiers, yet resolve to Latin shortcuts.
        assert(translateKeyCode(0x08, 0, ru) == 0x0441); // Cyrillic с
    }
    // Non-Latin Russian Cmd events resolve through the ASCII-capable layout.
    NSEvent *ruC = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"с" charactersIgnoringModifiers:@"с" isARepeat:NO keyCode:0x08];
    NSEvent *ruW = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"ц" charactersIgnoringModifiers:@"ц" isARepeat:NO keyCode:0x0D];
    NSEvent *ruQ = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"й" charactersIgnoringModifiers:@"й" isARepeat:NO keyCode:0x0C];
    NSEvent *ruShiftW = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand | NSEventModifierFlagShift timestamp:0
        windowNumber:fixture.windowNumber context:nil
        characters:@"Ц" charactersIgnoringModifiers:@"Ц" isARepeat:NO keyCode:0x0D];
    NSEvent *deZ = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"z" charactersIgnoringModifiers:@"z" isARepeat:NO keyCode:0x10];
    assert(shortcutChar(ruC, us) == 'c' && shortcutChar(ruW, us) == 'w' && shortcutChar(ruQ, us) == 'q');
    assert(shortcutChar(deZ, de) == 'z');

    update(&ui, @{@"begin":@YES});
    input.cell = editor;
    setConfirmedFocus(input);
    int k0 = keys, u0 = ups, c0 = closed;
    // Cmd+W sends Ctrl+W (close tab) rather than closing the window.
    NSEvent *usW = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"w" charactersIgnoringModifiers:@"w" isARepeat:NO keyCode:0x0D];
    assert([input performKeyEquivalent:usW] && keys == k0 + 1 && ups == u0 + 1 && closed == c0);
    // Russian Cmd+C and Cmd+W also reach Windows; Russian Cmd+Q stays with macOS.
    assert([input performKeyEquivalent:ruC] && keys == k0 + 2 && ups == u0 + 2);
    assert([input performKeyEquivalent:ruW] && keys == k0 + 3 && ups == u0 + 3 && closed == c0);
    assert(![input performKeyEquivalent:ruQ]);
    // German Cmd+Z reaches Windows.
    assert([input performKeyEquivalent:deZ] && keys == k0 + 4 && ups == u0 + 4);
    // Cmd+Shift+W closes the window (even on Russian layout).
    assert([input performKeyEquivalent:ruShiftW]);
    // NSTextInputClient dead-key marked state and Unicode commit (carries target window id).
    [textActions removeAllObjects];
    [input setMarkedText:@"´" selectedRange:NSMakeRange(1, 0) replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(input.hasMarkedText && input.markedRange.length == 1 && !input.markedPill.hidden);
    input.textInserted = NO;
    [input insertText:@"é" replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(!input.hasMarkedText && input.markedPill.hidden && input.textInserted);
    assert(textActions.count == 1 && [textActions[0] isEqual:@"2\né"]);
    input.textInserted = NO;
    [input insertText:@"\n" replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(!input.textInserted && textActions.count == 1);
    // Reviewer #7: >128 UTF-16 units (65 emoji = 130 units, and "a"+65 emoji = 131 units) split at scalar boundaries.
    NSMutableString *emoji65 = [NSMutableString string];
    for (int i = 0; i < 65; i++) [emoji65 appendString:@"😀"];
    [textActions removeAllObjects];
    input.textInserted = NO;
    [input insertText:emoji65 replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(input.textInserted && textActions.count == 2);
    assert([textActions[0] hasPrefix:@"2\n"] && [textActions[1] hasPrefix:@"2\n"]);
    NSString *ch0 = [textActions[0] substringFromIndex:2], *ch1 = [textActions[1] substringFromIndex:2];
    assert(ch0.length == 128 && ch1.length == 2 && [[ch0 stringByAppendingString:ch1] isEqual:emoji65]);
    NSString *shifted65 = [@"a" stringByAppendingString:emoji65];
    [textActions removeAllObjects];
    input.textInserted = NO;
    [input insertText:shifted65 replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(input.textInserted && textActions.count == 2);
    NSString *s0 = [textActions[0] substringFromIndex:2], *s1 = [textActions[1] substringFromIndex:2];
    assert(s0.length == 127 && s1.length == 4 && [[s0 stringByAppendingString:s1] isEqual:shifted65]);
    // Reviewer #8: Cmd+W while text is being composed cancels composition before sending Ctrl+W.
    [input setMarkedText:@"´" selectedRange:NSMakeRange(1, 0) replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(input.hasMarkedText && !input.markedPill.hidden);
    int kComp0 = keys, uComp0 = ups;
    assert([input performKeyEquivalent:usW] && !input.hasMarkedText && input.markedPill.hidden &&
           keys == kComp0 + 1 && ups == uComp0 + 1);
    // Cmd+Shift+W also cancels composition before closing.
    [input setMarkedText:@"´" selectedRange:NSMakeRange(1, 0) replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(input.hasMarkedText);
    assert([input performKeyEquivalent:ruShiftW] && !input.hasMarkedText);
    // Option press alone does not forward LeftAlt to Windows.
    NSEvent *optDown = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
        modifierFlags:NSEventModifierFlagOption timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:0x3A];
    [input flagsChanged:optDown];
    assert(!(guest.flags & NSEventModifierFlagOption));
    update(&ui, @{@"desktop":@YES});
    CFRelease(usSrc); CFRelease(deSrc); CFRelease(ruSrc);
    puts("Osmose layout shortcuts (US/German/Russian), Cmd+W, Option chars and dead keys OK");
}

// Extended Mac shortcuts (N T W P R O, Cmd/Opt arrows & Backspace, Cmd+Shift+Z), macOS-kept keys and menu bar.
{
    update(&ui, @{@"begin":@YES});
    input.cell = editor;
    setConfirmedFocus(input);
    int k0 = keys, u0 = ups;
    // All 14 Cmd+<letter> shortcuts reach Windows (A C V X Z Y S F N T W P R O).
    const struct { uint16_t code; const char *ch; } cmdLetters[] = {
        {0x00,"a"},{0x08,"c"},{0x09,"v"},{0x07,"x"},{0x06,"z"},{0x10,"y"},{0x01,"s"},
        {0x03,"f"},{0x2D,"n"},{0x11,"t"},{0x0D,"w"},{0x23,"p"},{0x0F,"r"},{0x1F,"o"},
    };
    int expected = 0;
    for (size_t i = 0; i < sizeof(cmdLetters)/sizeof(cmdLetters[0]); i++) {
        NSString *s = [NSString stringWithUTF8String:cmdLetters[i].ch];
        NSEvent *ev = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
            context:nil characters:s charactersIgnoringModifiers:s isARepeat:NO keyCode:cmdLetters[i].code];
        assert([input performKeyEquivalent:ev]);
        expected++;
    }
    // Cmd+Shift+Z -> Ctrl+Y (Redo) and Cmd+Shift+S/T/N -> Ctrl+Shift+S/T/N.
    const struct { uint16_t code; const char *ch; } shiftLetters[] = {
        {0x06,"z"},{0x01,"s"},{0x11,"t"},{0x2D,"n"},
    };
    for (size_t i = 0; i < sizeof(shiftLetters)/sizeof(shiftLetters[0]); i++) {
        NSString *s = [NSString stringWithUTF8String:shiftLetters[i].ch];
        NSEvent *ev = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:NSEventModifierFlagCommand | NSEventModifierFlagShift timestamp:0
            windowNumber:fixture.windowNumber context:nil characters:s.uppercaseString
            charactersIgnoringModifiers:s isARepeat:NO keyCode:shiftLetters[i].code];
        assert([input performKeyEquivalent:ev]);
        expected++;
    }
    // Cmd+Arrows (and Cmd+Shift+Arrows) map to Home/End/Ctrl+Home/Ctrl+End (+Shift).
    for (uint16_t arrow = 0x7B; arrow <= 0x7E; arrow++) {
        for (int sh = 0; sh <= 1; sh++) {
            NSEventModifierFlags m = NSEventModifierFlagCommand | NSEventModifierFlagNumericPad |
                NSEventModifierFlagFunction | (sh ? NSEventModifierFlagShift : 0);
            NSEvent *ev = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
                modifierFlags:m timestamp:0 windowNumber:fixture.windowNumber context:nil
                characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:arrow];
            assert([input performKeyEquivalent:ev]);
            expected++;
        }
    }
    // Cmd+Backspace sends Shift+Home then Backspace (two key presses).
    NSEvent *cmdBs = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
        context:nil characters:@"\x7F" charactersIgnoringModifiers:@"\x7F" isARepeat:NO keyCode:0x33];
    assert([input performKeyEquivalent:cmdBs]);
    expected += 2;
    // Option+Arrows (+Shift) and Option+Backspace / Option+Delete map to Ctrl chords without forwarding Alt.
    for (uint16_t arrow = 0x7B; arrow <= 0x7E; arrow++) {
        for (int sh = 0; sh <= 1; sh++) {
            NSEventModifierFlags m = NSEventModifierFlagOption | NSEventModifierFlagNumericPad |
                NSEventModifierFlagFunction | (sh ? NSEventModifierFlagShift : 0);
            NSEvent *ev = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
                modifierFlags:m timestamp:0 windowNumber:fixture.windowNumber context:nil
                characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:arrow];
            [input keyDown:ev];
            assert(!(guest.flags & NSEventModifierFlagOption));
            expected++;
        }
    }
    NSEvent *optBs = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagOption timestamp:0 windowNumber:fixture.windowNumber
        context:nil characters:@"\x7F" charactersIgnoringModifiers:@"\x7F" isARepeat:NO keyCode:0x33];
    NSEvent *optDel = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagOption | NSEventModifierFlagFunction timestamp:0
        windowNumber:fixture.windowNumber context:nil characters:@"" charactersIgnoringModifiers:@""
        isARepeat:NO keyCode:0x75];
    [input keyDown:optBs];
    [input keyDown:optDel];
    assert(!(guest.flags & NSEventModifierFlagOption));
    expected += 2;
    assert(keys == k0 + expected && ups == u0 + expected);

    // Re-check #1 (round 2): drive A down, Command down, A up, Command up through [NSApp sendEvent:]
    // (where NSApplication swallows Command+KeyUp before [fixture sendEvent:] / keyUp:). Test with
    // focus confirmed, pending, and refused, plus focus loss while A is down.
    {
        [fixture makeKeyAndOrderFront:nil];
        [fixture makeFirstResponder:input];
        int kd0 = keys, ku0 = ups, winUp0 = fixtureSendKeyUps;
        NSEvent *aDown = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:0 timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"a" charactersIgnoringModifiers:@"a" isARepeat:NO keyCode:0x00];
        NSEvent *cmdDown = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
            modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
            context:nil characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:55];
        NSEvent *aUpWithCmd = [NSEvent keyEventWithType:NSEventTypeKeyUp location:NSZeroPoint
            modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
            context:nil characters:@"a" charactersIgnoringModifiers:@"a" isARepeat:NO keyCode:0x00];
        NSEvent *cmdUp = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
            modifierFlags:0 timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:55];
        // Confirmed focus: driven through [NSApp sendEvent:] so AppKit swallows Command+KeyUp
        // (fixtureSendKeyUps stays unchanged) while our local key-up monitor rescues A up.
        [NSApp sendEvent:aDown];
        assert(keys == kd0 + 1 && ups == ku0 && [downKeys containsObject:@(0x00)]);
        [NSApp sendEvent:cmdDown];
        [NSApp sendEvent:aUpWithCmd];
        [NSApp sendEvent:cmdUp];
        assert(fixtureSendKeyUps == winUp0);
        assert(keys == kd0 + 1 && ups == ku0 + 1 && ![downKeys containsObject:@(0x00)]);
        // Pending focus: A down queued, Command down, A up via [NSApp sendEvent:] queued BEFORE
        // Command check; confirming focus replays 1 down and 1 up, leaving nothing held.
        clearConfirmedFocus();
        [input requestFocus];
        [NSApp sendEvent:aDown];
        [NSApp sendEvent:cmdDown];
        [NSApp sendEvent:aUpWithCmd];
        [NSApp sendEvent:cmdUp];
        assert(fixtureSendKeyUps == winUp0);
        assert(keys == kd0 + 1 && ups == ku0 + 1 && input.pendingKeys.count == 2);
        setConfirmedFocus(input);
        [input acceptFocus];
        assert(keys == kd0 + 2 && ups == ku0 + 2 && downKeys.count == 0);
        // Pending focus + refused: queued A down and A up are both discarded, 0 sent.
        clearConfirmedFocus();
        [input requestFocus];
        [NSApp sendEvent:aDown];
        [NSApp sendEvent:aUpWithCmd];
        assert(input.pendingKeys.count == 2);
        [input clearPendingKeys];
        assert(keys == kd0 + 2 && ups == ku0 + 2 && downKeys.count == 0);
        // Focus loss while A is down drives A's key-up from downKeys.
        setConfirmedFocus(input);
        [NSApp sendEvent:aDown];
        assert(keys == kd0 + 3 && ups == ku0 + 2 && [downKeys containsObject:@(0x00)]);
        [input resignFirstResponder];
        assert(keys == kd0 + 3 && ups == ku0 + 3 && downKeys.count == 0);
        [fixture orderOut:nil];
        // Re-check #4 (round 2): hold Option+Left, let Option go and keep Left held ->
        // first bare Left repeat is sent as a press (repeat=false), subsequent repeat has repeat=true,
        // then Left up releases cleanly.
        setConfirmedFocus(input);
        int kp0 = keyPresses, kuOpt0 = ups;
        NSEvent *optLeftDown = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:NSEventModifierFlagOption | NSEventModifierFlagNumericPad | NSEventModifierFlagFunction
            timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:0x7B];
        NSEvent *optRel = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
            modifierFlags:0 timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:58];
        NSEvent *leftRep1 = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:NSEventModifierFlagNumericPad | NSEventModifierFlagFunction
            timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"" charactersIgnoringModifiers:@"" isARepeat:YES keyCode:0x7B];
        NSEvent *leftRep2 = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:NSEventModifierFlagNumericPad | NSEventModifierFlagFunction
            timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"" charactersIgnoringModifiers:@"" isARepeat:YES keyCode:0x7B];
        NSEvent *leftUp = [NSEvent keyEventWithType:NSEventTypeKeyUp location:NSZeroPoint
            modifierFlags:NSEventModifierFlagNumericPad | NSEventModifierFlagFunction
            timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:0x7B];
        [input keyDown:optLeftDown]; // sends Ctrl+Left down+up (keyPresses+1, ups+1, 0x7B not in downKeys)
        assert(keyPresses == kp0 + 1 && ups == kuOpt0 + 1 && ![downKeys containsObject:@(0x7B)]);
        [input flagsChanged:optRel];
        [input keyDown:leftRep1]; // first bare repeat after Option up -> press (repeat=false)!
        assert(keyPresses == kp0 + 2 && !lastKeyRepeat && [downKeys containsObject:@(0x7B)]);
        [input keyDown:leftRep2]; // second repeat while already down -> repeat=true!
        assert(keyPresses == kp0 + 2 && lastKeyRepeat);
        [input keyUp:leftUp];
        assert(ups == kuOpt0 + 2 && ![downKeys containsObject:@(0x7B)]);
        // Re-check #5 (round 2): press Control while focus is pending, click with Control held,
        // then confirm focus -> Control stays down without toggling until released.
        clearConfirmedFocus();
        [input requestFocus];
        NSEvent *ctrlDown = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
            modifierFlags:NSEventModifierFlagControl | 0x0001 timestamp:0 windowNumber:fixture.windowNumber
            context:nil characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:59];
        NSEvent *ctrlClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(20, 20)
            modifierFlags:NSEventModifierFlagControl | 0x0001 timestamp:0 windowNumber:fixture.windowNumber
            context:nil eventNumber:1 clickCount:1 pressure:1];
        NSEvent *ctrlUp = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
            modifierFlags:0 timestamp:0 windowNumber:fixture.windowNumber context:nil
            characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:59];
        [input flagsChanged:ctrlDown];
        assert(input.pendingKeys && !guest.flags);
        [input mouseDown:ctrlClick];
        assert(guest.flags == ctrlDown.modifierFlags && lastFlagCode == 0xFFFF);
        int flagsBeforeReplay = flagEvents;
        setConfirmedFocus(input);
        [input acceptFocus];
        assert(flagEvents == flagsBeforeReplay && guest.flags == ctrlDown.modifierFlags);
        [input flagsChanged:ctrlUp];
        assert(flagEvents == flagsBeforeReplay + 1 && lastFlagCode == 0xFFFF && !guest.flags);
    }

    // Command+Q, H, Opt+H, M, comma, Tab and ` stay with macOS (performKeyEquivalent returns NO).
    int keptK0 = keys, keptU0 = ups;
    const struct { uint16_t code; const char *ch; NSEventModifierFlags extra; } kept[] = {
        {0x0C,"q",0}, {0x04,"h",0}, {0x04,"h",NSEventModifierFlagOption},
        {0x2E,"m",0}, {0x2B,",",0}, {0x30,"\t",0}, {0x32,"`",0},
        {0x0C,"й",0}, {0x04,"р",0}, {0x2E,"ь",0},
    };
    for (size_t i = 0; i < sizeof(kept)/sizeof(kept[0]); i++) {
        NSString *s = [NSString stringWithUTF8String:kept[i].ch];
        NSEvent *ev = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:NSEventModifierFlagCommand | kept[i].extra timestamp:0
            windowNumber:fixture.windowNumber context:nil characters:s charactersIgnoringModifiers:s
            isARepeat:NO keyCode:kept[i].code];
        assert(![input performKeyEquivalent:ev]);
        // Reviewer #6: when mainMenu does not handle a kept Command shortcut (like Cmd+,),
        // AppKit falls through to keyDown:/keyUp: — must be consumed without leaking a bare key.
        [input keyDown:ev];
        NSEvent *evUp = [NSEvent keyEventWithType:NSEventTypeKeyUp location:NSZeroPoint
            modifierFlags:NSEventModifierFlagCommand | kept[i].extra timestamp:0
            windowNumber:fixture.windowNumber context:nil characters:s charactersIgnoringModifiers:s
            isARepeat:NO keyCode:kept[i].code];
        [input keyUp:evUp];
    }
    assert(keys == keptK0 && ups == keptU0);

    // Menu bar: App, File, Edit and Window menus; File toggles Close Tab vs Close Window;
    // Window lists open (non-popup) and covered windows; menu shortcut acts on front view.
    NSMenu *bar = GHAppsBuildMainMenu();
    assert(bar.numberOfItems == 4);
    NSMenu *fileMenu = [bar itemAtIndex:1].submenu;
    NSMenu *editMenu = [bar itemAtIndex:2].submenu;
    NSMenu *winMenu = [bar itemAtIndex:3].submenu;
    assert([fileMenu.title isEqual:@"File"] && [editMenu.title isEqual:@"Edit"] && [winMenu.title isEqual:@"Window"]);
    [fileMenu.delegate menuNeedsUpdate:fileMenu];
    assert(![fileMenu itemWithTag:101].hidden);
    assert([fileMenu itemWithTag:102].keyEquivalentModifierMask == (NSEventModifierFlagCommand | NSEventModifierFlagShift));
    assert([editMenu itemWithTitle:@"Undo"] && [editMenu itemWithTitle:@"Redo"] &&
           [editMenu itemWithTitle:@"Copy"] && [editMenu itemWithTitle:@"Paste"] &&
           [editMenu itemWithTitle:@"Send Mac Clipboard"]);

    int kMenu0 = keys, uMenu0 = ups;
    [input sendMenuShortcut:'y'];
    assert(keys == kMenu0 + 1 && ups == uMenu0 + 1);

    NSMutableDictionary *hiddenWin = [editor mutableCopy];
    hiddenWin[@"id"] = @"9";
    hiddenWin[@"title"] = @"Hidden Calc";
    hiddenWin[@"state"] = @"covered";
    hiddenWin[@"focus"] = @NO;
    NSMutableDictionary *popupWin = [editor mutableCopy];
    popupWin[@"id"] = @"10";
    popupWin[@"popup"] = @YES;
    popupWin[@"owner"] = @"2";
    popupWin[@"focus"] = @NO;
    layout(@[editor, explorer, hiddenWin, popupWin]);
    [winMenu.delegate menuNeedsUpdate:winMenu];
    assert(![winMenu itemWithTag:201].hidden);
    assert([winMenu indexOfItemWithRepresentedObject:@"1"] >= 0);
    assert([winMenu indexOfItemWithRepresentedObject:@"2"] >= 0);
    assert([winMenu indexOfItemWithRepresentedObject:@"9"] >= 0);
    assert([winMenu indexOfItemWithRepresentedObject:@"10"] == -1);
    int foc0 = focused;
    [winMenu performActionForItemAtIndex:[winMenu indexOfItemWithRepresentedObject:@"9"]];
    assert(focused == foc0 + 1);

    // Reviewer #9: Window menu checks process PID so a reused handle cannot raise another program.
    NSMenuItem *oldNotepadItem = [winMenu itemAtIndex:[winMenu indexOfItemWithRepresentedObject:@"2"]];
    NSMenuItem *oldHiddenItem = [winMenu itemAtIndex:[winMenu indexOfItemWithRepresentedObject:@"9"]];
    assert([menuTarget validateMenuItem:oldNotepadItem] && [menuTarget validateMenuItem:oldHiddenItem]);
    NSMutableDictionary *reusedShown = [editor mutableCopy];
    reusedShown[@"pid"] = @99;
    reusedShown[@"title"] = @"Other App";
    reusedShown[@"focus"] = @NO;
    NSMutableDictionary *reusedHidden = [hiddenWin mutableCopy];
    reusedHidden[@"pid"] = @109;
    reusedHidden[@"title"] = @"Other Hidden";
    layout(@[reusedShown, explorer, reusedHidden]);
    assert(![menuTarget validateMenuItem:oldNotepadItem]);
    assert(![menuTarget validateMenuItem:oldHiddenItem]);
    int focReuse0 = focused;
    [menuTarget raise:oldNotepadItem];
    [menuTarget raise:oldHiddenItem];
    assert(focused == focReuse0);
    // Re-check #6: closing a window and making a new one with the SAME handle and SAME pid
    // invalidates the old Window menu item via its per-window serial.
    layout(@[editor]);
    [winMenu.delegate menuNeedsUpdate:winMenu];
    NSMenuItem *samePidItem = [winMenu itemAtIndex:[winMenu indexOfItemWithRepresentedObject:@"2"]];
    assert(samePidItem != nil && [menuTarget validateMenuItem:samePidItem]);
    layout(@[]);
    layout(@[editor]);
    assert(![menuTarget validateMenuItem:samePidItem]);
    int focSamePid0 = focused;
    [menuTarget raise:samePidItem];
    assert(focused == focSamePid0);
    [winMenu.delegate menuNeedsUpdate:winMenu];
    NSMenuItem *freshSamePidItem = [winMenu itemAtIndex:[winMenu indexOfItemWithRepresentedObject:@"2"]];
    assert(freshSamePidItem != nil && [menuTarget validateMenuItem:freshSamePidItem]);
    // Reviewer #11: pointer maps through the aspect-fitted shown rectangle between a resize and its confirmation.
    NSMutableDictionary *wideCell = [editor mutableCopy];
    wideCell[@"cell"] = @{@"x":@0, @"y":@0, @"w":@800, @"h":@400};
    layout(@[wideCell]);
    NSWindow *wideWin = windows[@"2"];
    GHCellView *wideView = viewOf(wideWin);
    wideView.syncing = YES;
    [wideWin setContentSize:NSMakeSize(400, 400)];
    wideView.syncing = NO;
    // Aspect-fitted picture for 800x400 inside 400x400 bounds sits at y in [100, 300], height 200.
    // In AppKit window coordinates (y bottom-up), window y=300 converts to flipped view y=100 (top of picture).
    int ptBefore = pointEvents;
    NSEvent *midTopClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(200, 300)
        modifierFlags:0 timestamp:0 windowNumber:wideWin.windowNumber context:nil eventNumber:1 clickCount:1 pressure:1];
    [wideView mouseDown:midTopClick];
    assert(pointEvents == ptBefore + 1);
    assert(fabs(lastPointX - 200.0) < 0.5 && fabs(lastPointY - 0.0) < 0.5 &&
           fabs(lastPointW - 400.0) < 0.5 && fabs(lastPointH - 200.0) < 0.5);

    update(&ui, @{@"desktop":@YES});
    [fileMenu.delegate menuNeedsUpdate:fileMenu];
    [winMenu.delegate menuNeedsUpdate:winMenu];
    assert([fileMenu itemWithTag:101].hidden);
    assert([fileMenu itemWithTag:102].keyEquivalentModifierMask == NSEventModifierFlagCommand);
    // Reviewer #12: Show Screen hides every Osmose File command and separator, leaving only Close Window.
    int visibleFileItems = 0;
    for (NSMenuItem *it in fileMenu.itemArray) {
        if (!it.hidden) {
            assert(it.tag == 102);
            visibleFileItems++;
        }
    }
    assert(visibleFileItems == 1);
    assert([winMenu itemWithTag:201].hidden);
    puts("Osmose shortcuts (arrows, Backspace, Redo, kept Mac keys) and menu bar OK");
}

// Finder file drops on Osmose windows wait for Windows focus, respect pasteboard rules and show note pills.
{
    update(&ui, @{@"begin":@YES});
    NSMutableDictionary *unfocusedWin = [explorer mutableCopy];
    unfocusedWin[@"focus"] = @NO;
    NSMutableDictionary *popupCell = [editor mutableCopy];
    popupCell[@"id"] = @"12";
    popupCell[@"popup"] = @YES;
    popupCell[@"owner"] = @"1";
    popupCell[@"focus"] = @NO;
    layout(@[unfocusedWin, popupCell]);
    GHCellView *v = viewOf(windows[@"1"]);
    GHCellView *pv = viewOf(windows[@"12"]);
    char *recordedDrop = NULL;
    GHScreenCallbacks savedCb = v.cb;
    GHScreenCallbacks dropCb = savedCb;
    dropCb.ctx = &recordedDrop;
    dropCb.on_drop_files = gh_screen_test_record_drop;
    v.cb = dropCb;
    assert([v.registeredDraggedTypes containsObject:NSPasteboardTypeFileURL]);
    NSPasteboard *board = [NSPasteboard pasteboardWithUniqueName];
    [board clearContents];
    [board writeObjects:@[
        [NSURL fileURLWithPath:@"/tmp/gh-osmose-drop-a.txt"],
        [NSURL fileURLWithPath:@"/tmp/gh-osmose-drop-b.txt"],
    ]];
    // Normal Osmose cell accepts file URLs; popups, self-source, wrong mask and text-only boards do not.
    assert([v canAcceptDropBoard:board source:nil mask:NSDragOperationCopy]);
    assert(![v canAcceptDropBoard:board source:v mask:NSDragOperationCopy]);
    assert(![v canAcceptDropBoard:board source:nil mask:NSDragOperationMove]);
    assert(![pv canAcceptDropBoard:board source:nil mask:NSDragOperationCopy]);
    NSPasteboard *textBoard = [NSPasteboard pasteboardWithUniqueName];
    [textBoard clearContents];
    [textBoard setString:@"plain" forType:NSPasteboardTypeString];
    assert(![v canAcceptDropBoard:textBoard source:nil mask:NSDragOperationCopy]);
    // Concealed pasteboards are rejected by GHShareableBoard.
    NSPasteboard *secret = [NSPasteboard pasteboardWithUniqueName];
    [secret clearContents];
    NSPasteboardItem *secretItem = [NSPasteboardItem new];
    [secretItem setString:[NSURL fileURLWithPath:@"/tmp/secret.txt"].absoluteString forType:NSPasteboardTypeFileURL];
    [secretItem setData:[NSData data] forType:@"org.nspasteboard.ConcealedType"];
    [secret writeObjects:@[secretItem]];
    assert(![v dropFromBoard:secret source:nil mask:NSDragOperationCopy] && !v.pendingDrop);
    // Drop on unfocused cell requests Windows focus and holds delivery until both host and guest focus confirm.
    int focBefore = focused;
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy]);
    assert(v.pendingDrop && [v.pendingDrop containsString:@"gh-osmose-drop-a.txt"]);
    assert(focused == focBefore + 1 && recordedDrop == NULL);
    assert(![v deliverPendingDropWhenReady:YES] && recordedDrop == NULL);
    assert(v.pendingDrop != nil);
    NSMutableDictionary *focusedWin = [unfocusedWin mutableCopy];
    focusedWin[@"focus"] = @YES;
    layout(@[focusedWin, popupCell]);
    assert(![v deliverPendingDropWhenReady:NO] && recordedDrop == NULL);
    assert(v.pendingDrop != nil);
    assert([v deliverPendingDropWhenReady:YES]);
    assert(v.pendingDrop == nil && recordedDrop != NULL);
    assert(strstr(recordedDrop, "gh-osmose-drop-a.txt") && strstr(recordedDrop, "gh-osmose-drop-b.txt"));
    free(recordedDrop);
    recordedDrop = NULL;
    // Re-check #2 (round 2): clicking tab B, pressing a key, or triggering a shortcut while a drop
    // waits for focus confirmation cancels the pending drop with "The drop target changed".
    layout(@[unfocusedWin, popupCell]);
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    NSEvent *tabClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(90, 20)
        modifierFlags:0 timestamp:0 windowNumber:windows[@"1"].windowNumber context:nil
        eventNumber:1 clickCount:1 pressure:1];
    [v mouseDown:tabClick];
    assert(v.pendingDrop == nil && !v.notePill.hidden &&
           [v.noteLabel.stringValue isEqual:@"The drop target changed"]);
    layout(@[focusedWin, popupCell]);
    assert(![v deliverPendingDropWhenReady:YES] && recordedDrop == NULL);
    // Same when a key (e.g. Ctrl+Tab) is pressed while waiting for focus confirmation.
    layout(@[unfocusedWin, popupCell]);
    GHAppsSetNote(nil);
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    NSEvent *ctrlTab = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagControl timestamp:0 windowNumber:windows[@"1"].windowNumber
        context:nil characters:@"\t" charactersIgnoringModifiers:@"\t" isARepeat:NO keyCode:0x30];
    [v keyDown:ctrlTab];
    assert(v.pendingDrop == nil && !v.notePill.hidden &&
           [v.noteLabel.stringValue isEqual:@"The drop target changed"]);
    layout(@[focusedWin, popupCell]);
    assert(![v deliverPendingDropWhenReady:YES] && recordedDrop == NULL);
    // Same when a shortcut (e.g. Cmd+T) is pressed while waiting for focus confirmation.
    layout(@[unfocusedWin, popupCell]);
    GHAppsSetNote(nil);
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    NSEvent *cmdT = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:windows[@"1"].windowNumber
        context:nil characters:@"t" charactersIgnoringModifiers:@"t" isARepeat:NO keyCode:0x11];
    assert([v performKeyEquivalent:cmdT]);
    assert(v.pendingDrop == nil && !v.notePill.hidden &&
           [v.noteLabel.stringValue isEqual:@"The drop target changed"]);
    layout(@[focusedWin, popupCell]);
    assert(![v deliverPendingDropWhenReady:YES] && recordedDrop == NULL);
    // Resigning key while a drop waits also cancels with "The drop target changed".
    layout(@[unfocusedWin, popupCell]);
    GHAppsSetNote(nil);
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    [v windowDidResignKey:[NSNotification notificationWithName:NSWindowDidResignKeyNotification object:windows[@"1"]]];
    assert(v.pendingDrop == nil && !v.notePill.hidden &&
           [v.noteLabel.stringValue isEqual:@"The drop target changed"]);
    // Osmose note pill displays progress/completion notices without capturing clicks, and clears cleanly.
    GHAppsSetNote(@"Copied to Windows Desktop");
    assert(v.notePill && !v.notePill.hidden && [v.noteLabel.stringValue isEqual:@"Copied to Windows Desktop"]);
    assert([v.notePill hitTest:NSMakePoint(4, 4)] == nil);
    GHAppsSetNote(nil);
    assert(v.notePill.hidden && noteCell == nil);
    // Covered/removed/minimizing/resizing window clears hover, note, drop and marked text.
    layout(@[unfocusedWin]);
    [v updateHoveredAtPoint:NSMakePoint(40, 40)];
    GHAppsSetNote(@"Note before resize");
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    v.markedText = @"´";
    [v windowWillStartLiveResize:[NSNotification notificationWithName:NSWindowWillStartLiveResizeNotification object:windows[@"1"]]];
    assert(hoveredCell == nil && v.pendingDrop == nil && !v.hasMarkedText);
    [v updateHoveredAtPoint:NSMakePoint(40, 40)];
    GHAppsSetNote(@"Note before minimize");
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    v.markedText = @"´";
    [v windowWillMiniaturize:[NSNotification notificationWithName:NSWindowWillMiniaturizeNotification object:windows[@"1"]]];
    assert(hoveredCell == nil && noteCell == nil && v.pendingDrop == nil && !v.hasMarkedText);
    // Covered cell clears hover, note and pending drop.
    layout(@[unfocusedWin]);
    [v updateHoveredAtPoint:NSMakePoint(40, 40)];
    GHAppsSetNote(@"Note before covered");
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    NSMutableDictionary *cov = [unfocusedWin mutableCopy];
    cov[@"state"] = @"covered";
    layout(@[cov]);
    assert(hoveredCell == nil && noteCell == nil && v.pendingDrop == nil && recordedDrop == NULL);
    // Removing a window clears hoveredCell, noteCell, pendingDrop, wantedFocus and lastFocus.
    layout(@[unfocusedWin]);
    [v updateHoveredAtPoint:NSMakePoint(40, 40)];
    GHAppsSetNote(@"Note before remove");
    assert([v dropFromBoard:board source:nil mask:NSDragOperationCopy] && v.pendingDrop != nil);
    layout(@[]);
    assert(hoveredCell == nil && noteCell == nil && v.pendingDrop == nil && wantedFocus == nil && lastFocus == nil);
    v.cb = savedCb;
    [board releaseGlobally];
    [textBoard releaseGlobally];
    [secret releaseGlobally];
    update(&ui, @{@"desktop":@YES});
    puts("Osmose Finder file drops, Windows focus handoff and note pill OK");
}

// Paused Osmose windows keep open with (Paused) in their titles, and the first click or key wakes without forwarding.
{
    update(&ui, @{@"begin":@YES});
    layout(@[editor]);
    NSWindow *w = windows[@"2"];
    GHCellView *v = viewOf(w);
    assert([w.title isEqual:@"Windows — Notepad"]);
    update(&ui, @{@"notice":@"Windows is paused.", @"suspended":@YES, @"paused":@YES});
    assert(!waiting && vmPaused && suspended);
    assert([w.title isEqual:@"Windows — Notepad (Paused)"]);
    int wakes0 = wakes, clicks0 = clicked, keys0 = keys;
    NSEvent *clickEv = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(40, 40)
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil eventNumber:1 clickCount:1 pressure:1];
    [v mouseDown:clickEv];
    assert(wakes == wakes0 + 1 && clicked == clicks0);
    NSEvent *keyEv = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:w.windowNumber context:nil
        characters:@"a" charactersIgnoringModifiers:@"a" isARepeat:NO keyCode:0];
    [v keyDown:keyEv];
    assert(wakes == wakes0 + 2 && keys == keys0);
    NSEvent *cmdC = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:w.windowNumber context:nil
        characters:@"c" charactersIgnoringModifiers:@"c" isARepeat:NO keyCode:8];
    assert([v performKeyEquivalent:cmdC]);
    assert(wakes == wakes0 + 3 && keys == keys0);
    NSEvent *cmdQ = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:w.windowNumber context:nil
        characters:@"q" charactersIgnoringModifiers:@"q" isARepeat:NO keyCode:12];
    assert(![v performKeyEquivalent:cmdQ]);
    assert(wakes == wakes0 + 3);
    update(&ui, @{@"notice":NSNull.null, @"suspended":@NO, @"paused":@NO});
    assert(!vmPaused && !suspended && [w.title isEqual:@"Windows — Notepad"]);
    // Re-check #5 (round 1) & #3 (round 2): after a paused machine wakes with an unchanged layout,
    // focus is requested for the key window so Edit/Close Tab re-enable, while held repeats stay blocked
    // until released once.
    NSWindow *savedW2 = windows[@"2"];
    [fixture orderFront:nil];
    windows[@"2"] = fixture;
    input.cell = editor;
    setConfirmedFocus(input);
    update(&ui, @{@"notice":@"Windows is paused.", @"suspended":@YES, @"paused":@YES});
    assert(![input hasConfirmedFocus]);
    int wakesBs = wakes, keysBs = keys, upsBs = ups, focResume0 = focused;
    NSEvent *wakeCmdBs = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
        context:nil characters:@"\x7F" charactersIgnoringModifiers:@"\x7F" isARepeat:NO keyCode:0x33];
    assert([input performKeyEquivalent:wakeCmdBs] && wakes == wakesBs + 1 && keys == keysBs);
    update(&ui, @{@"notice":NSNull.null, @"suspended":@NO, @"paused":@NO});
    // Waking with an unchanged layout asks Windows for focus of the key window.
    assert(focused == focResume0 + 1 && input.pendingKeys != nil);
    layout(@[editor]);
    assert(focusedOsmoseViewInWindow(fixture) == input);
    windows[@"2"] = savedW2;
    [fixture orderOut:nil];
    NSEvent *repeatCmdBs = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
        context:nil characters:@"\x7F" charactersIgnoringModifiers:@"\x7F" isARepeat:YES keyCode:0x33];
    assert([input performKeyEquivalent:repeatCmdBs] && keys == keysBs && ups == upsBs);
    // Even if Command is released while Backspace stays held, a bare Backspace repeat is still blocked.
    NSEvent *repeatBareBs = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:fixture.windowNumber
        context:nil characters:@"\x7F" charactersIgnoringModifiers:@"\x7F" isARepeat:YES keyCode:0x33];
    [input keyDown:repeatBareBs];
    assert(keys == keysBs && ups == upsBs);
    // Once Backspace is released (even with Command still held via [NSApp sendEvent:]),
    // a fresh Command+Backspace works again (Shift+Home + Backspace = 2 presses).
    [fixture makeKeyAndOrderFront:nil];
    NSEvent *bsUp = [NSEvent keyEventWithType:NSEventTypeKeyUp location:NSZeroPoint
        modifierFlags:NSEventModifierFlagCommand timestamp:0 windowNumber:fixture.windowNumber
        context:nil characters:@"\x7F" charactersIgnoringModifiers:@"\x7F" isARepeat:NO keyCode:0x33];
    [NSApp sendEvent:bsUp];
    [fixture orderOut:nil];
    assert(keys == keysBs && ups == upsBs);
    assert([input performKeyEquivalent:wakeCmdBs] && keys == keysBs + 2 && ups == upsBs + 2);
    layout(@[]);
    update(&ui, @{@"notice":@"Windows is paused.", @"suspended":@YES, @"paused":@YES});
    assert(waiting.visible);
    update(&ui, @{@"desktop":@YES});
    assert(!vmPaused && !waiting);
    puts("Paused Osmose titles, wake-on-click/key and empty-paused status OK");
}

// Full key and modifier matrix: plain keys, shortcuts, kept Mac keys, Shift/Control/Option/
// Control+Option/Command/CapsLock across confirmed, pending, refused, Command-held, and before/after wake.
{
    update(&ui, @{@"begin":@YES});
    NSWindow *savedW2 = windows[@"2"];
    layout(@[editor]);
    savedW2 = windows[@"2"];
    [fixture makeKeyAndOrderFront:nil];
    [fixture makeFirstResponder:input];
    windows[@"2"] = fixture;
    input.cell = editor;
    setConfirmedFocus(input);

    NSEvent *(^mkKey)(NSEventType, uint16_t, NSEventModifierFlags, NSString *, BOOL) =
        ^NSEvent *(NSEventType t, uint16_t code, NSEventModifierFlags f, NSString *ch, BOOL rep) {
            return [NSEvent keyEventWithType:t location:NSZeroPoint modifierFlags:f timestamp:0
                windowNumber:fixture.windowNumber context:nil characters:ch
                charactersIgnoringModifiers:ch isARepeat:rep keyCode:code];
        };

    // 1. Plain key down / repeat / up (no Command) across confirmed, pending->confirm, refused.
    {
        int k0 = keys, kp0 = keyPresses, u0 = ups;
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", NO)];
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", YES)];
        [NSApp sendEvent:mkKey(NSEventTypeKeyUp, 0x00, 0, @"a", NO)];
        assert(keys == k0 + 2 && keyPresses == kp0 + 1 && lastKeyRepeat && ups == u0 + 1 && downKeys.count == 0);
        // Pending -> confirm (no Command): down + up queued and replayed.
        clearConfirmedFocus();
        [input requestFocus];
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", NO)];
        [NSApp sendEvent:mkKey(NSEventTypeKeyUp, 0x00, 0, @"a", NO)];
        assert(keys == k0 + 2 && ups == u0 + 1 && input.pendingKeys.count == 2);
        setConfirmedFocus(input);
        [input acceptFocus];
        assert(keys == k0 + 3 && keyPresses == kp0 + 2 && ups == u0 + 2 && downKeys.count == 0);
        // Pending -> refused (no Command): discarded.
        clearConfirmedFocus();
        [input requestFocus];
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", NO)];
        [NSApp sendEvent:mkKey(NSEventTypeKeyUp, 0x00, 0, @"a", NO)];
        update(&ui, @{@"refused":@"focus", @"id":@"2", @"pid":@2});
        assert(keys == k0 + 3 && ups == u0 + 2 && !input.pendingKeys && downKeys.count == 0);
    }

    // 2. Mapped shortcut (Cmd+C) and Option+Left across pending->confirm and refused; kept Cmd+, across pending/refused.
    {
        int k0 = keys, u0 = ups;
        clearConfirmedFocus();
        [input requestFocus];
        NSEvent *cmdC = mkKey(NSEventTypeKeyDown, 0x08, NSEventModifierFlagCommand, @"c", NO);
        NSEvent *cmdComma = mkKey(NSEventTypeKeyDown, 0x2B, NSEventModifierFlagCommand, @",", NO);
        NSEvent *optLeft = mkKey(NSEventTypeKeyDown, 0x7B,
            NSEventModifierFlagOption | NSEventModifierFlagNumericPad | NSEventModifierFlagFunction, @"", NO);
        NSEvent *leftUp = mkKey(NSEventTypeKeyUp, 0x7B,
            NSEventModifierFlagNumericPad | NSEventModifierFlagFunction, @"", NO);
        assert([input performKeyEquivalent:cmdC]);
        assert(![input performKeyEquivalent:cmdComma]);
        [input keyDown:cmdComma]; // consumed, not queued
        [input keyDown:optLeft];
        [input keyUp:leftUp];
        assert(keys == k0 && ups == u0 && input.pendingKeys.count == 3);
        setConfirmedFocus(input);
        [input acceptFocus];
        // Cmd+C sends Ctrl+C (1 down + 1 up); Option+Left sends Ctrl+Left (1 down + 1 up); leftUp is a no-op.
        assert(keys == k0 + 2 && ups == u0 + 2 && downKeys.count == 0);
        // Refused discards queued Option+Left and Cmd+C; kept Cmd+, never queues.
        clearConfirmedFocus();
        [input requestFocus];
        assert([input performKeyEquivalent:cmdC]);
        assert(![input performKeyEquivalent:cmdComma]);
        [input keyDown:optLeft];
        update(&ui, @{@"refused":@"focus", @"id":@"2", @"pid":@2});
        assert(keys == k0 + 2 && ups == u0 + 2 && !input.pendingKeys && downKeys.count == 0);
    }

    // 3. Modifiers: Shift (L/R), Control (L/R), Option alone, Control+Option, Command (L/R), CapsLock
    // across confirmed (with & without Command held), pending->confirm (with & without click sync), and refused.
    {
        setConfirmedFocus(input);
        int f0 = flagEvents;
        // Command L (55) and R (54) never forward.
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 55, NSEventModifierFlagCommand, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 54, NSEventModifierFlagCommand, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 55, 0, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 54, 0, @"", NO)];
        assert(flagEvents == f0 && !guest.flags);
        // Option L (58) and R (61) alone never forward (confirmed, with Command, pending, refused).
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, NSEventModifierFlagOption | 0x0020, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 61, NSEventModifierFlagOption | NSEventModifierFlagCommand | 0x0040, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, 0, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 61, 0, @"", NO)];
        assert(flagEvents == f0 && !guest.flags);
        // Shift L (56) + Shift R (60): holding both, releasing one keeps the other; Command held does not break release.
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, NSEventModifierFlagShift | 0x0002, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 60, NSEventModifierFlagShift | 0x0002 | 0x0004, @"", NO)];
        assert(flagEvents == f0 + 2 && guest.flags == (NSEventModifierFlagShift | 6));
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, NSEventModifierFlagShift | NSEventModifierFlagCommand | 0x0004, @"", NO)];
        assert(flagEvents == f0 + 3 && guest.flags == (NSEventModifierFlagShift | 4));
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 60, NSEventModifierFlagCommand, @"", NO)];
        assert(flagEvents == f0 + 4 && !guest.flags);
        // Control + Option confirmed (with Command held on release): Alt forwarded only with Control, released cleanly.
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, NSEventModifierFlagControl | 0x0001, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, NSEventModifierFlagControl | NSEventModifierFlagOption | 0x0001 | 0x0020, @"", NO)];
        assert(guest.flags == (NSEventModifierFlagControl | NSEventModifierFlagOption | 0x0021));
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, NSEventModifierFlagOption | NSEventModifierFlagCommand | 0x0020, @"", NO)];
        assert(guest.flags == (NSEventModifierFlagOption | 0x0020));
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, NSEventModifierFlagCommand, @"", NO)];
        assert(!guest.flags);
        // Caps Lock (57): confirmed sends tap, pending queues & replays, refused discards.
        int fc0 = flagEvents;
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 57, NSEventModifierFlagCapsLock, @"", NO)];
        assert(flagEvents == fc0 + 1 && lastFlagCode == 57 && !guest.flags);
        clearConfirmedFocus();
        [input requestFocus];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 57, NSEventModifierFlagCapsLock, @"", NO)];
        assert(flagEvents == fc0 + 1 && input.pendingKeys.count == 1);
        setConfirmedFocus(input);
        [input acceptFocus];
        assert(flagEvents == fc0 + 2 && lastFlagCode == 57);
        clearConfirmedFocus();
        [input requestFocus];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 57, NSEventModifierFlagCapsLock, @"", NO)];
        update(&ui, @{@"refused":@"focus", @"id":@"2", @"pid":@2});
        assert(flagEvents == fc0 + 2 && !input.pendingKeys);
        // Pending Shift + Control+Option -> confirm (idempotent with click sync) and refused (click-synced still releases!).
        clearConfirmedFocus();
        [input requestFocus];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, NSEventModifierFlagShift | 0x0002, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, NSEventModifierFlagShift | NSEventModifierFlagControl | 0x0002 | 0x0001, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, NSEventModifierFlagShift | NSEventModifierFlagControl | NSEventModifierFlagOption | 0x0002 | 0x0001 | 0x0020, @"", NO)];
        NSEvent *modClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(20, 20)
            modifierFlags:NSEventModifierFlagShift | NSEventModifierFlagControl | NSEventModifierFlagOption | 0x0002 | 0x0001 | 0x0020
            timestamp:0 windowNumber:fixture.windowNumber context:nil eventNumber:1 clickCount:1 pressure:1];
        [input mouseDown:modClick];
        assert(guest.flags == modClick.modifierFlags);
        int fPre = flagEvents;
        setConfirmedFocus(input);
        [input acceptFocus];
        assert(flagEvents == fPre && guest.flags == modClick.modifierFlags);
        // Release all three cleanly.
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, NSEventModifierFlagShift | NSEventModifierFlagControl | 0x0002 | 0x0001, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, NSEventModifierFlagShift | 0x0002, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
        assert(!guest.flags);
        // Refused focus after a Shift+Option click still releases both modifiers when let go.
        clearConfirmedFocus();
        [input requestFocus];
        NSEvent *soClick = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:NSMakePoint(20, 20)
            modifierFlags:NSEventModifierFlagShift | NSEventModifierFlagOption | 0x0002 | 0x0020
            timestamp:0 windowNumber:fixture.windowNumber context:nil eventNumber:1 clickCount:1 pressure:1];
        [input mouseDown:soClick];
        update(&ui, @{@"refused":@"focus", @"id":@"2", @"pid":@2});
        assert(![input hasConfirmedFocus] && guest.flags == soClick.modifierFlags);
        int fRefRel = flagEvents;
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, NSEventModifierFlagShift | 0x0002, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
        assert(flagEvents == fRefRel + 2 && !guest.flags);
    }

    // 4. Before & after wake: modifiers do not wake; plain key repeat while paused does not double-wake;
    // held plain key repeat after wake stays blocked until released (even with Command held via [NSApp sendEvent:]),
    // then fresh press and modifiers work again.
    {
        setConfirmedFocus(input);
        [input keyDown:mkKey(NSEventTypeKeyDown, 123, 0, @"\uf702", NO)];
        update(&ui, @{@"notice":@"Windows is paused.", @"suspended":@YES, @"paused":@YES});
        int w0 = wakes, k0 = keys, f0 = flagEvents;
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, NSEventModifierFlagShift | 0x0002, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, NSEventModifierFlagControl | 0x0001, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, NSEventModifierFlagOption | 0x0020, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 57, NSEventModifierFlagCapsLock, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 55, NSEventModifierFlagCommand, @"", NO)];
        assert(wakes == w0 && flagEvents == f0 && !guest.flags);
        // Plain A wakes once; repeat A while paused does not wake again.
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", NO)];
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", YES)];
        assert(wakes == w0 + 1 && keys == k0);
        // Resume with unchanged layout -> focus requested automatically.
        int foc0 = focused;
        update(&ui, @{@"notice":NSNull.null, @"suspended":@NO, @"paused":@NO});
        assert(focused == foc0 + 1 && input.pendingKeys != nil);
        layout(@[editor]);
        assert([input hasConfirmedFocus] && !input.pendingKeys);
        // Left was already held before the pause and did not cause the wake.
        [input keyDown:mkKey(NSEventTypeKeyDown, 123, 0, @"\uf702", YES)];
        [input keyUp:mkKey(NSEventTypeKeyUp, 123, 0, @"\uf702", NO)];
        assert(keys == k0);
        // Held A repeat stays suppressed after wake until released (even with Command held).
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", YES)];
        assert(keys == k0);
        [NSApp sendEvent:mkKey(NSEventTypeKeyUp, 0x00, NSEventModifierFlagCommand, @"a", NO)];
        // Fresh A press + up and Shift down + up work after wake.
        [NSApp sendEvent:mkKey(NSEventTypeKeyDown, 0x00, 0, @"a", NO)];
        [NSApp sendEvent:mkKey(NSEventTypeKeyUp, 0x00, 0, @"a", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, NSEventModifierFlagShift | 0x0002, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
        assert(keys == k0 + 1 && flagEvents == f0 + 2 && downKeys.count == 0 && !guest.flags);
    }

    // A discarded down cannot start another focus request or become a press after confirmation.
    for (int reason = 0; reason < 3; reason++) {
        int k0 = keys, u0 = ups;
        [input requestFocus];
        NSEvent *press = mkKey(NSEventTypeKeyDown, 123, 0, @"\uf702", NO);
        NSEvent *repeat = mkKey(NSEventTypeKeyDown, 123, 0, @"\uf702", YES);
        NSEvent *up = mkKey(NSEventTypeKeyUp, 123, 0, @"\uf702", NO);
        [input keyDown:press];
        assert(input.pendingKeys.count == 1);
        if (reason == 0) update(&ui, @{@"refused":@"focus", @"id":@"2", @"pid":@2});
        if (reason == 1) [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:1.1]];
        if (reason == 2) {
            for (int i = 0; i < 64; i++) [input keyDown:repeat];
            assert(input.pendingKeysOverflow);
        }
        assert(!input.pendingKeys && !fixture.attachedSheet);
        int requests = focused;
        [input keyDown:repeat];
        layout(@[editor]);
        [input keyDown:repeat];
        [input keyUp:up];
        assert(focused == requests && keys == k0 && ups == u0);
        [input keyDown:press];
        [input keyUp:up];
        assert(keys == k0 + 1 && !lastKeyRepeat && ups == u0 + 1);
    }

    NSEvent *(^mouse)(NSEventType, NSEventModifierFlags) = ^NSEvent *(NSEventType t, NSEventModifierFlags f) {
        if (t == NSEventTypeRightMouseDown || t == NSEventTypeRightMouseUp ||
            t == NSEventTypeOtherMouseDown || t == NSEventTypeOtherMouseUp) {
            // The NSEvent constructor always gives us button zero.
            CGMouseButton button = t == NSEventTypeRightMouseDown || t == NSEventTypeRightMouseUp
                ? kCGMouseButtonRight : kCGMouseButtonCenter;
            CGEventRef cg = CGEventCreateMouseEvent(NULL, (CGEventType)t, CGPointMake(20, 20), button);
            CGEventSetFlags(cg, (CGEventFlags)f);
            NSEvent *event = [NSEvent eventWithCGEvent:cg];
            CFRelease(cg);
            assert(event.buttonNumber == button);
            return event;
        }
        return [NSEvent mouseEventWithType:t location:NSMakePoint(20, 20) modifierFlags:f timestamp:0
            windowNumber:fixture.windowNumber context:nil eventNumber:1 clickCount:1 pressure:1];
    };
    const NSEventModifierFlags ctrl = NSEventModifierFlagControl | 1, shift = NSEventModifierFlagShift | 2;
    const NSEventModifierFlags leftAlt = NSEventModifierFlagOption | 32, rightAlt = NSEventModifierFlagOption | 64;
    NSDictionary *pause = @{@"notice":@"Paused", @"suspended":@YES, @"paused":@YES};
    NSDictionary *resume = @{@"notice":NSNull.null, @"suspended":@NO, @"paused":@NO};
    recording = true;
    // Neither the click nor its Control may overtake the plain X.
    {
        [input requestFocus];
        [input keyDown:mkKey(NSEventTypeKeyDown, 7, 0, @"x", NO)];
        [input keyUp:mkKey(NSEventTypeKeyUp, 7, 0, @"x", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, ctrl, @"", NO)];
        [input mouseDown:mouse(NSEventTypeLeftMouseDown, ctrl)];
        [input mouseUp:mouse(NSEventTypeLeftMouseUp, ctrl)];
        assert(!guest.count);
        layout(@[editor]);
        assert(guest.count == 4 && guest.events[0].code == 7 && guest.events[0].down && !guest.events[0].flags);
        assert(guest.events[1].code == 7 && !guest.events[1].down && !guest.events[1].flags);
        assert(guest.events[2].code == -1 && guest.events[2].down && guest.events[2].flags == ctrl);
        assert(guest.events[3].code == -1 && !guest.events[3].down && guest.flags == ctrl);
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, 0, @"", NO)];
        guest.count = 0;
    }

    // Missing device bits must not move Shift to the other side during replay.
    {
        const NSEventModifierFlags rightShift = NSEventModifierFlagShift | 4;
        [input requestFocus];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 60, rightShift, @"", NO)];
        [input keyDown:mkKey(NSEventTypeKeyDown, 7, NSEventModifierFlagShift, @"X", NO)];
        [input keyUp:mkKey(NSEventTypeKeyUp, 7, NSEventModifierFlagShift, @"X", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 60, 0, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, shift, @"", NO)];
        layout(@[editor]);
        assert(guest.count == 2 && guest.events[0].flags == rightShift && guest.flags == shift);
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
        guest.count = 0;
    }

    // Refusal must release a focus click whose up was queued behind typing.
    {
        [input requestFocus];
        [input mouseDown:mouse(NSEventTypeLeftMouseDown, 0)];
        [input keyDown:mkKey(NSEventTypeKeyDown, 7, 0, @"x", NO)];
        [input mouseUp:mouse(NSEventTypeLeftMouseUp, 0)];
        assert(guest.buttons && guest.count == 1);
        update(&ui, @{@"refused":@"focus", @"id":@"2", @"pid":@2});
        [input keyUp:mkKey(NSEventTypeKeyUp, 7, 0, @"x", NO)];
        layout(@[editor]);
        assert(!guest.buttons && guest.count == 2 && guest.events[1].code == -1 && !guest.events[1].down);
        guest.count = 0;
    }

    // Shift stays down across wake and the unchanged focus layout.
    {
        update(&ui, pause);
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, shift, @"", NO)];
        [input keyDown:mkKey(NSEventTypeKeyDown, 0, shift, @"A", NO)];
        [input keyUp:mkKey(NSEventTypeKeyUp, 0, shift, @"A", NO)];
        int requests = focused;
        update(&ui, resume);
        assert(focused == requests + 1 && input.pendingKeys);
        layout(@[editor]);
        assert([input hasConfirmedFocus] && !input.pendingKeys && guest.flags == shift);
        [input keyDown:mkKey(NSEventTypeKeyDown, 11, shift, @"B", NO)];
        [input keyUp:mkKey(NSEventTypeKeyUp, 11, shift, @"B", NO)];
        assert(guest.count == 2 && guest.events[0].code == 11 && guest.events[0].flags == shift);
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
        guest.count = 0;
    }

    // The unforwarded right Option outlives the left Alt sent with Control.
    {
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, ctrl, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, ctrl | leftAlt, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, leftAlt, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 61, leftAlt | rightAlt, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 58, rightAlt, @"", NO)];
        assert(!guest.flags);
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, ctrl | rightAlt, @"", NO)];
        [input keyDown:mkKey(NSEventTypeKeyDown, 7, ctrl | rightAlt, @"x", NO)];
        [input keyUp:mkKey(NSEventTypeKeyUp, 7, ctrl | rightAlt, @"x", NO)];
        assert(guest.count == 2 && guest.events[0].flags == (ctrl | rightAlt));
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 61, ctrl, @"", NO)];
        [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, 0, @"", NO)];
        guest.count = 0;
    }
    // The wake click can be the only event telling us which Shift is down.
    update(&ui, pause);
    [input mouseDown:mouse(NSEventTypeLeftMouseDown, shift)];
    update(&ui, resume);
    layout(@[editor]);
    assert(guest.flags == shift && !guest.buttons);
    [input mouseUp:mouse(NSEventTypeLeftMouseUp, shift)];
    [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];

    fixtureActive = @YES;
    GHScreenView *screen = [[GHScreenView alloc] initWithFrame:fixture.contentView.bounds];
    screen.cb = tv.cb;
    screen.windowObservers = [NSMutableArray array];
    NSWindow *desktop = [[GHReplayScreenWindow alloc] initWithContentRect:NSMakeRect(-10000, -10000, 250, 100)
        styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
    desktop.releasedWhenClosed = NO;
    desktop.alphaValue = 0;
    desktop.contentView = screen;
    GHScreenUI screenUI = {.window = desktop, .view = screen, .presenter = ui.presenter};
    bridgeUI = &screenUI;
    void (^drain)(void) = ^{
        __block BOOL done = NO;
        dispatch_async(dispatch_get_main_queue(), ^{ done = YES; });
        NSDate *limit = [NSDate dateWithTimeIntervalSinceNow:1];
        while (!done && limit.timeIntervalSinceNow > 0) {
            [NSRunLoop.currentRunLoop runMode:NSDefaultRunLoopMode beforeDate:limit];
        }
        assert(done);
    };
    void (^endPrompt)(void) = ^{
        update(bridgeUI, @{@"blocked":@YES, @"cells":@[editor]});
        captureKeyboard(NULL);
        drain();
        assert(desktop.visible && desktop.firstResponder == screen && bridgeCaptured && !GHAppsOwnKeyboard());
        update(bridgeUI, @{@"blocked":@NO, @"cells":@[editor]});
        assert(!desktop.visible && [input hasConfirmedFocus] && bridgeCaptured && GHAppsOwnKeyboard());
    };
    // Hiding the desktop queues a responder change. By the time it runs, Shift belongs to Notepad.
    endPrompt();
    [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, shift, @"", NO)];
    assert(guest.flags == shift);
    drain();
    assert(desktop.firstResponder != screen && bridgeCaptured && guest.flags == shift);
    [NSNotificationCenter.defaultCenter postNotificationName:NSWindowDidResignKeyNotification object:desktop];
    assert(bridgeCaptured && GHAppsOwnKeyboard() && guest.flags == shift);
    [input keyDown:mkKey(NSEventTypeKeyDown, 11, shift, @"B", NO)];
    [input keyUp:mkKey(NSEventTypeKeyUp, 11, shift, @"B", NO)];
    assert(guest.count == 2 && guest.events[0].code == 11 && guest.events[0].flags == shift);
    [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
    guest.count = 0;

    // A second prompt can arrive before AppKit has finished hiding the first.
    endPrompt();
    endPrompt();
    drain();
    assert(bridgeCaptured && GHAppsOwnKeyboard());

    // While the prompt shows, the desktop has the keyboard. Nothing of Osmose takes it away: not a
    // window that hears late that it is no longer key, nor Command+Tab.
    update(bridgeUI, @{@"blocked":@YES, @"cells":@[editor]});
    captureKeyboard(NULL);
    drain();
    GHAppsSetCursorHost(screen);
    bridgeKey = true;
    [input windowDidResignKey:[NSNotification notificationWithName:NSWindowDidResignKeyNotification object:fixture]];
    assert(bridgeCaptured && bridgeKey && !GHAppsOwnKeyboard());
    GHAppsApplicationActiveChanged(NO, tv.cb);
    assert(bridgeCaptured && desktop.firstResponder == screen);
    GHAppsApplicationActiveChanged(YES, tv.cb);
    update(bridgeUI, @{@"blocked":@NO, @"cells":@[editor]});
    drain();
    assert(bridgeCaptured && GHAppsOwnKeyboard());
    GHAppsSetCursorHost(nil);

    // A short pause releases the bridge before a suspended notice reaches the viewer.
    [input mouseDown:mouse(NSEventTypeLeftMouseDown, shift)];
    [input keyDown:mkKey(NSEventTypeKeyDown, 123, shift, @"\uf702", NO)];
    assert(guest.buttons && guest.held[123] && guest.flags == shift);
    bridgePaused = true;
    releaseKeyboard(NULL, false);
    drain();
    assert(!bridgeCaptured && !GHAppsOwnKeyboard() && !sentModifiers);
    assert(!downKeys.count && !pressedKeys.count && !downButtons.count);
    [input keyDown:mkKey(NSEventTypeKeyDown, 7, shift, @"X", NO)];
    assert(!pressedKeys.count && !downKeys.count && !sentModifiers);
    bridgePaused = false;
    [input keyDown:mkKey(NSEventTypeKeyDown, 7, shift, @"X", YES)];
    [input keyUp:mkKey(NSEventTypeKeyUp, 7, shift, @"X", NO)];
    [input keyDown:mkKey(NSEventTypeKeyDown, 123, shift, @"\uf702", YES)];
    [input keyUp:mkKey(NSEventTypeKeyUp, 123, shift, @"\uf702", NO)];
    [input mouseUp:mouse(NSEventTypeLeftMouseUp, shift)];
    [input keyDown:mkKey(NSEventTypeKeyDown, 11, shift, @"B", NO)];
    [input keyUp:mkKey(NSEventTypeKeyUp, 11, shift, @"B", NO)];
    assert(bridgeCaptured && GHAppsOwnKeyboard() && guest.count == 4);
    assert(guest.events[2].code == 11 && guest.events[2].flags == shift);
    [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
    guest.count = 0;

    // A pause during the handoff also invalidates the waiting press.
    [input requestFocus];
    [input keyDown:mkKey(NSEventTypeKeyDown, 123, 0, @"\uf702", NO)];
    assert(input.pendingKeys.count == 1);
    releaseKeyboard(NULL, false);
    layout(@[editor]);
    [input keyDown:mkKey(NSEventTypeKeyDown, 123, 0, @"\uf702", YES)];
    [input keyUp:mkKey(NSEventTypeKeyUp, 123, 0, @"\uf702", NO)];
    assert(!guest.count && !input.pendingKeys);
    guest.count = 0;

    NSMutableDictionary *popup = [editor mutableCopy];
    [popup addEntriesFromDictionary:@{@"id":@"13", @"popup":@YES, @"parent":@"2", @"focus":@NO}];
    layout(@[editor, popup]);
    GHCellView *menu = viewOf(windows[@"13"]);
    [input rightMouseDown:mouse(NSEventTypeRightMouseDown, 0)];
    [menu mouseDown:mouse(NSEventTypeLeftMouseDown, 0)];
    assert(guest.buttons == 3);
    layout(@[editor]);
    assert(guest.buttons == 2 && guest.count == 3 && !guest.events[2].down);
    [menu mouseUp:mouse(NSEventTypeLeftMouseUp, 0)];
    [input rightMouseUp:mouse(NSEventTypeRightMouseUp, 0)];
    assert(!guest.buttons && guest.count == 4);
    guest.count = 0;

    [input rightMouseDown:mouse(NSEventTypeRightMouseDown, ctrl)];
    [input otherMouseDown:mouse(NSEventTypeOtherMouseDown, ctrl)];
    assert(guest.buttons == 6);
    input.resizing = YES;
    [input windowWillStartLiveResize:[NSNotification notificationWithName:NSWindowWillStartLiveResizeNotification
                                                                  object:fixture]];
    [input rightMouseUp:mouse(NSEventTypeRightMouseUp, ctrl)];
    assert(guest.buttons == 4 && guest.flags == ctrl);
    [input otherMouseUp:mouse(NSEventTypeOtherMouseUp, 0)];
    input.resizing = NO;
    assert(!guest.buttons && !guest.flags && guest.count == 4);
    guest.count = 0;

    // The corresponding down can also be waiting behind a key.
    [input requestFocus];
    [input keyDown:mkKey(NSEventTypeKeyDown, 7, 0, @"x", NO)];
    [input keyUp:mkKey(NSEventTypeKeyUp, 7, 0, @"x", NO)];
    [input otherMouseDown:mouse(NSEventTypeOtherMouseDown, 0)];
    input.resizing = YES;
    [input otherMouseUp:mouse(NSEventTypeOtherMouseUp, 0)];
    input.resizing = NO;
    layout(@[editor]);
    assert(!guest.buttons && guest.count == 4 && guest.events[3].code == -3 && !guest.events[3].down);
    guest.count = 0;

    // A borderless menu can accept the first click without ever receiving flagsChanged.
    layout(@[editor, popup]);
    menu = viewOf(windows[@"13"]);
    fixtureActive = @NO;
    GHAppsApplicationActiveChanged(NO, tv.cb);
    int beforeClick = activationRequests;
    [menu mouseDown:mouse(NSEventTypeLeftMouseDown, leftAlt)];
    [menu mouseUp:mouse(NSEventTypeLeftMouseUp, leftAlt)];
    assert(activationRequests == beforeClick + 1);
    assert(guest.count == 2 && guest.events[0].flags == leftAlt);
    assert(!guest.buttons && !guest.flags);

    // Such a click takes the keyboard although no window of Osmose is key. A prompt has to get it back.
    fixtureNotKey = YES;
    [menu mouseDown:mouse(NSEventTypeLeftMouseDown, 0)];
    [menu mouseUp:mouse(NSEventTypeLeftMouseUp, 0)];
    assert(!keyOsmoseWindow() && GHAppsOwnKeyboard());
    update(bridgeUI, @{@"blocked":@YES, @"cells":@[editor, popup]});
    assert(!GHAppsOwnKeyboard());
    update(bridgeUI, @{@"blocked":@NO, @"cells":@[editor, popup]});
    fixtureNotKey = NO;
    drain();
    fixtureActive = @YES;
    GHAppsApplicationActiveChanged(YES, tv.cb);
    layout(@[editor]);
    guest.count = 0;

    // Keep an independent transcript of physical input. Only clicks before the first
    // keystroke survive a failed handoff. A fixed sequence makes each trial reproducible.
    uint32_t seed = 0x52bad17;
    for (unsigned trial = 0; trial < 256; trial++) @autoreleasepool {
        const uint16_t code[] = {7, 123};
        NSString *chars[] = {@"x", @"\uf702"};
        bool held[] = {false, false};
        NSEventModifierFlags mods = 0;
        Stroke expected[40];
        size_t count = 0, immediate = 0;
        [input requestFocus];
        for (int step = 0; step < 12; step++) {
            seed = seed * 1664525u + 1013904223u;
            unsigned action = seed >> 29;
            if (action < 4) {
                unsigned i = action & 1;
                bool down = action < 2 || !held[i], repeat = down && held[i];
                NSEventType type = down ? NSEventTypeKeyDown : NSEventTypeKeyUp;
                NSEvent *event = mkKey(type, code[i], mods, chars[i], repeat);
                if (down) [input keyDown:event];
                else [input keyUp:event];
                expected[count++] = (Stroke){code[i], down, repeat, mods};
                held[i] = down;
            } else if (action == 4) {
                mods ^= shift;
                [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, mods, @"", NO)];
            } else if (action == 5) {
                if (mods & rightAlt) {
                    mods &= ~rightAlt;
                    [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 61, mods, @"", NO)];
                }
                mods ^= ctrl;
                [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, mods, @"", NO)];
            } else if (action == 6 && (mods & ctrl)) {
                mods ^= rightAlt;
                [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 61, mods, @"", NO)];
            } else {
                [input mouseDown:mouse(NSEventTypeLeftMouseDown, mods)];
                [input mouseUp:mouse(NSEventTypeLeftMouseUp, mods)];
                if (immediate == count) immediate += 2;
                expected[count++] = (Stroke){-1, true, false, mods};
                expected[count++] = (Stroke){-1, false, false, mods};
            }
        }
        assert(guest.count == immediate);
        unsigned outcome = trial % 4;
        if (outcome == 1) update(&ui, @{@"refused":@"focus", @"id":@"2", @"pid":@2});
        if (outcome == 2) [input clearPendingKeys]; // Timeout callback, also tested on the real timer above.
        if (outcome == 3) {
            update(&ui, pause);
            [input keyDown:mkKey(NSEventTypeKeyDown, 0, mods, @"a", NO)];
            [input keyUp:mkKey(NSEventTypeKeyUp, 0, mods, @"a", NO)];
            update(&ui, resume);
        }
        if (outcome != 0) count = immediate;
        layout(@[editor]);
        assert([input hasConfirmedFocus] && !input.pendingKeys);
        for (int i = 0; i < 2; i++) {
            if (!held[i]) continue;
            [input keyDown:mkKey(NSEventTypeKeyDown, code[i], mods, chars[i], YES)];
            [input keyUp:mkKey(NSEventTypeKeyUp, code[i], mods, chars[i], NO)];
            if (outcome == 0) {
                expected[count++] = (Stroke){code[i], true, true, mods};
                expected[count++] = (Stroke){code[i], false, false, mods};
            }
        }
        // Interrupt each kind of handoff with the modifiers still held.
        unsigned interruption = trial / 4 % 4;
        if (interruption < 2) {
            [input keyDown:mkKey(NSEventTypeKeyDown, 123, mods, @"\uf702", NO)];
            expected[count++] = (Stroke){123, true, false, mods};
            if (interruption == 0) {
                endPrompt();
                expected[count++] = (Stroke){123, false, false, mods};
                drain();
            } else {
                // Resume and type before the main queue processes the off-thread release.
                bridgePaused = true;
                dispatch_semaphore_t released = dispatch_semaphore_create(0);
                dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
                    releaseKeyboard(NULL, false);
                    dispatch_semaphore_signal(released);
                });
                assert(!dispatch_semaphore_wait(released, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)));
                assert(!bridgeCaptured && !GHAppsOwnKeyboard());
                bridgePaused = false;
            }
            [input keyDown:mkKey(NSEventTypeKeyDown, 123, mods, @"\uf702", YES)];
            [input keyUp:mkKey(NSEventTypeKeyUp, 123, mods, @"\uf702", NO)];
        } else if (interruption == 2) {
            layout(@[editor, popup]);
            GHCellView *view = viewOf(windows[@"13"]);
            [view mouseDown:mouse(NSEventTypeLeftMouseDown, mods)];
            layout(@[editor]);
            assert(!guest.buttons);
            if (seed & 0x100) [view mouseUp:mouse(NSEventTypeLeftMouseUp, mods)];
            expected[count++] = (Stroke){-1, true, false, mods};
            expected[count++] = (Stroke){-1, false, false, mods};
        } else {
            [input rightMouseDown:mouse(NSEventTypeRightMouseDown, mods)];
            input.resizing = YES;
            [input rightMouseUp:mouse(NSEventTypeRightMouseUp, mods)];
            input.resizing = NO;
            expected[count++] = (Stroke){-2, true, false, mods};
            expected[count++] = (Stroke){-2, false, false, mods};
        }
        [input keyDown:mkKey(NSEventTypeKeyDown, 11, mods, @"b", NO)];
        if (interruption == 1) drain();
        [input keyUp:mkKey(NSEventTypeKeyUp, 11, mods, @"b", NO)];
        expected[count++] = (Stroke){11, true, false, mods};
        expected[count++] = (Stroke){11, false, false, mods};
        if (mods & rightAlt) [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 61, mods & ~rightAlt, @"", NO)];
        if (mods & ctrl) [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 59, mods & shift, @"", NO)];
        if (mods & shift) [input flagsChanged:mkKey(NSEventTypeFlagsChanged, 56, 0, @"", NO)];
        if (guest.count != count) {
            printf("FAIL input trial %u: expected %zu events, got %zu\n", trial, count, guest.count);
            return 1;
        }
        for (size_t i = 0; i < count; i++) {
            Stroke got = guest.events[i], want = expected[i];
            if (got.code != want.code || got.down != want.down || got.repeat != want.repeat || got.flags != want.flags) {
                printf("FAIL input trial %u event %zu: code/down/repeat/flags expected %d/%d/%d/%lx, got %d/%d/%d/%lx\n",
                       trial, i, want.code, want.down, want.repeat, (unsigned long)want.flags,
                       got.code, got.down, got.repeat, (unsigned long)got.flags);
                return 1;
            }
        }
        for (int i = 0; i < 128; i++) assert(!guest.held[i]);
        assert(!guest.buttons && !guest.flags);
        assert(!sentModifiers && !downKeys.count && !pressedKeys.count && !downButtons.count);
        assert(bridgeCaptured && GHAppsOwnKeyboard() && [input hasConfirmedFocus]);
        guest.count = 0;
    }
    puts("Osmose 256 keyboard, focus, pause, UAC, popup and resize sequences OK");
    releaseKeyboard(NULL, false);
    drain();
    desktop.contentView = nil;
    [desktop close];
    bridgeUI = NULL;
    fixtureActive = nil;
    recording = false;
    windows[@"2"] = savedW2;
    [fixture orderOut:nil];
    update(&ui, @{@"desktop":@YES});
    puts("Osmose full key and modifier matrix OK");
}
