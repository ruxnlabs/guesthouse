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
