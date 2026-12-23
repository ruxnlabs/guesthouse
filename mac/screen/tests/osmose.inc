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
    // NSTextInputClient dead-key marked state and Unicode commit.
    [input setMarkedText:@"´" selectedRange:NSMakeRange(1, 0) replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(input.hasMarkedText && input.markedRange.length == 1 && !input.markedPill.hidden);
    input.textInserted = NO;
    [input insertText:@"é" replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(!input.hasMarkedText && input.markedPill.hidden && input.textInserted);
    input.textInserted = NO;
    [input insertText:@"\n" replacementRange:NSMakeRange(NSNotFound, 0)];
    assert(!input.textInserted);
    // Option press alone does not forward LeftAlt to Windows.
    NSEvent *optDown = [NSEvent keyEventWithType:NSEventTypeFlagsChanged location:NSZeroPoint
        modifierFlags:NSEventModifierFlagOption timestamp:0 windowNumber:fixture.windowNumber context:nil
        characters:@"" charactersIgnoringModifiers:@"" isARepeat:NO keyCode:0x3A];
    [input flagsChanged:optDown];
    assert(!input.altForwarded);
    update(&ui, @{@"desktop":@YES});
    CFRelease(usSrc); CFRelease(deSrc); CFRelease(ruSrc);
    puts("Osmose layout shortcuts (US/German/Russian), Cmd+W, Option chars and dead keys OK");
}
