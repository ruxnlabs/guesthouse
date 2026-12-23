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
update(&ui,@{@"desktop":@YES});
assert(ui.window.visible && !waiting && !GHAppsActive());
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
assert(pos >= 0 && !windows[@"8"] && ui.presenter.appTargets.count == 2);
int previous = focused;
[dock performActionForItemAtIndex:pos];
assert(focused == previous + 1 && !windows[@"8"]);
third[@"state"] = @"shown";
third[@"cell"] = @{@"x":@0,@"y":@800,@"w":@360,@"h":@250};
layout(@[editor, explorer, third]);
assert(windows[@"8"].visible && ui.presenter.appTargets.count == 3 && !covered.count);
assert(GHAppsDockMenu().numberOfItems == 5);
layout(@[editor, explorer]);
assert([GHAppsDockMenu() indexOfItemWithRepresentedObject:@"8"] == -1);
update(&ui,@{@"desktop":@YES});
puts("Third program selectable in Dock before its first picture, then visible and removed OK");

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
    update(&ui, @{@"desktop":@YES});
    puts("Osmose sheet/focus release, blur scheduling and click-to-focus modifiers OK");
}
