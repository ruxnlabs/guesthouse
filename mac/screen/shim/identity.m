/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import "screen_objc.h"

#import <dlfcn.h>

static NSImage *gDefaultScreenIcon = nil;

NSImage *GHScreenDefaultIcon(void) {
    return gDefaultScreenIcon;
}

static NSImage *embeddedAppIcon(void) {
    static const unsigned char bytes[] = {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wc23-extensions"
#embed "../../Resources/Assets.xcassets/AppIcon.appiconset/icon_128x128@2x.png"
#pragma clang diagnostic pop
    };
    return [[NSImage alloc] initWithData:[NSData dataWithBytes:bytes length:sizeof bytes]];
}

static NSImage *loadBaseAppIcon(void) {
    NSString *exe = NSBundle.mainBundle.executablePath;
    if (exe.length > 0) {
        NSString *contents = exe.stringByDeletingLastPathComponent.stringByDeletingLastPathComponent;
        NSString *icnsPath = [contents stringByAppendingPathComponent:@"Resources/AppIcon.icns"];
        NSImage *icns = [[NSImage alloc] initWithContentsOfFile:icnsPath];
        if (icns && icns.isValid) {
            return icns;
        }
    }
    return embeddedAppIcon();
}

static void drawWindowsGlyph(NSRect badge) {
    CGFloat w = NSWidth(badge);
    CGFloat h = NSHeight(badge);
    CGFloat side = MIN(w, h) * 0.50;
    CGFloat gap = MAX(2.0, side * 0.11);
    CGFloat pane = (side - gap) * 0.5;
    CGFloat x0 = NSMidX(badge) - side * 0.5;
    CGFloat y0 = NSMidY(badge) - side * 0.5;
    CGFloat r = MAX(1.0, pane * 0.12);

    [NSColor.whiteColor setFill];
    NSRect panes[4] = {
        NSMakeRect(x0, y0 + pane + gap, pane, pane),
        NSMakeRect(x0 + pane + gap, y0 + pane + gap, pane, pane),
        NSMakeRect(x0, y0, pane, pane),
        NSMakeRect(x0 + pane + gap, y0, pane, pane),
    };
    for (int i = 0; i < 4; i++) {
        [[NSBezierPath bezierPathWithRoundedRect:panes[i] xRadius:r yRadius:r] fill];
    }
}

static void drawLinuxGlyph(NSRect badge) {
    // Stylized Tux penguin vector: readable from 32pt Dock tiles to 512pt switcher icons.
    CGFloat cx = NSMidX(badge);
    CGFloat cy = NSMidY(badge);
    CGFloat s = MIN(NSWidth(badge), NSHeight(badge)) * 0.62;

    // Feet (warm amber)
    NSColor *amber = [NSColor colorWithSRGBRed:0.98 green:0.70 blue:0.15 alpha:1.0];
    [amber setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - s * 0.34, cy - s * 0.45, s * 0.28, s * 0.14)] fill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx + s * 0.06, cy - s * 0.45, s * 0.28, s * 0.14)] fill];

    // Body (deep black silhouette)
    [[NSColor colorWithSRGBRed:0.06 green:0.07 blue:0.09 alpha:1.0] setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - s * 0.31, cy - s * 0.38, s * 0.62, s * 0.60)] fill];
    // Head
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - s * 0.22, cy + s * 0.04, s * 0.44, s * 0.40)] fill];

    // White belly
    [[NSColor colorWithSRGBRed:0.96 green:0.97 blue:0.99 alpha:1.0] setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - s * 0.20, cy - s * 0.33, s * 0.40, s * 0.44)] fill];

    // Eyes
    [[NSColor colorWithSRGBRed:0.98 green:0.99 blue:1.0 alpha:1.0] setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - s * 0.13, cy + s * 0.20, s * 0.11, s * 0.13)] fill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx + s * 0.02, cy + s * 0.20, s * 0.11, s * 0.13)] fill];
    [[NSColor colorWithSRGBRed:0.06 green:0.07 blue:0.09 alpha:1.0] setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - s * 0.09, cy + s * 0.23, s * 0.055, s * 0.065)] fill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx + s * 0.04, cy + s * 0.23, s * 0.055, s * 0.065)] fill];

    // Beak (warm amber triangle/rounded diamond)
    [amber setFill];
    NSBezierPath *beak = [NSBezierPath bezierPath];
    [beak moveToPoint:NSMakePoint(cx - s * 0.09, cy + s * 0.16)];
    [beak lineToPoint:NSMakePoint(cx + s * 0.09, cy + s * 0.16)];
    [beak lineToPoint:NSMakePoint(cx, cy + s * 0.05)];
    [beak closePath];
    [beak fill];
}

static void drawGenericGlyph(NSRect badge) {
    NSImageSymbolConfiguration *cfg =
        [NSImageSymbolConfiguration configurationWithPointSize:MIN(NSWidth(badge), NSHeight(badge)) * 0.44
                                                        weight:NSFontWeightSemibold];
    NSImage *sym = [NSImage imageWithSystemSymbolName:@"desktopcomputer" accessibilityDescription:nil];
    if (cfg && sym) {
        sym = [sym imageWithSymbolConfiguration:cfg];
    }
    if (!sym) return;
    NSSize sz = sym.size;
    if (sz.width <= 0.0 || sz.height <= 0.0) return;
    CGFloat maxSide = MIN(NSWidth(badge), NSHeight(badge)) * 0.54;
    CGFloat scale = maxSide / MAX(sz.width, sz.height);
    CGFloat w = sz.width * scale;
    CGFloat h = sz.height * scale;
    NSRect dst = NSMakeRect(NSMidX(badge) - w * 0.5, NSMidY(badge) - h * 0.5, w, h);
    NSImage *tinted = [NSImage imageWithSize:dst.size flipped:NO drawingHandler:^BOOL(NSRect r) {
        [sym drawInRect:r fromRect:NSZeroRect operation:NSCompositingOperationSourceOver fraction:1.0];
        [NSColor.whiteColor setFill];
        NSRectFillUsingOperation(r, NSCompositingOperationSourceIn);
        return YES;
    }];
    [tinted drawInRect:dst];
}

static NSImage *drawOsBadgeIcon(NSImage *baseIcon, NSString *kind) {
    const CGFloat side = 512.0;
    NSString *norm = [kind ?: @"" lowercaseString];
    return [NSImage imageWithSize:NSMakeSize(side, side) flipped:NO drawingHandler:^BOOL(NSRect rect) {
        NSGraphicsContext.currentContext.imageInterpolation = NSImageInterpolationHigh;
        if (baseIcon) {
            [baseIcon drawInRect:rect fromRect:NSZeroRect operation:NSCompositingOperationSourceOver fraction:1.0];
        } else {
            [[NSColor colorWithSRGBRed:0.14 green:0.18 blue:0.26 alpha:1.0] setFill];
            [[NSBezierPath bezierPathWithRoundedRect:NSInsetRect(rect, 32, 32) xRadius:96 yRadius:96] fill];
        }

        CGFloat d = side * 0.38;
        CGFloat margin = side * 0.03;
        NSRect badge = NSMakeRect(NSMaxX(rect) - d - margin, margin, d, d);
        NSBezierPath *disc = [NSBezierPath bezierPathWithOvalInRect:badge];

        [NSGraphicsContext saveGraphicsState];
        NSShadow *shadow = [[NSShadow alloc] init];
        shadow.shadowOffset = NSMakeSize(0, -side * 0.015);
        shadow.shadowBlurRadius = side * 0.04;
        shadow.shadowColor = [NSColor colorWithWhite:0.0 alpha:0.42];
        [shadow set];

        NSColor *fillColor = nil;
        if ([norm isEqualToString:@"windows"]) {
            fillColor = [NSColor colorWithSRGBRed:0.0 green:0.471 blue:0.831 alpha:1.0]; // #0078D4
        } else if ([norm isEqualToString:@"linux"]) {
            fillColor = [NSColor colorWithSRGBRed:0.122 green:0.141 blue:0.176 alpha:1.0]; // #1F242D
        } else {
            fillColor = [NSColor colorWithSRGBRed:0.20 green:0.24 blue:0.30 alpha:1.0];
        }
        [fillColor setFill];
        [disc fill];
        [NSGraphicsContext restoreGraphicsState];

        [[NSColor colorWithWhite:1.0 alpha:0.85] setStroke];
        disc.lineWidth = side * 0.016;
        [disc stroke];

        if ([norm isEqualToString:@"windows"]) {
            drawWindowsGlyph(badge);
        } else if ([norm isEqualToString:@"linux"]) {
            drawLinuxGlyph(badge);
        } else {
            drawGenericGlyph(badge);
        }
        return YES;
    }];
}

static void applyLaunchServicesDisplayName(NSString *name) {
    if (name.length == 0) return;
    typedef CFTypeRef (*LSGetCurrentASN_fn)(void);
    typedef OSStatus (*LSSetAppInfoItem_fn)(int, CFTypeRef, CFStringRef, CFTypeRef, CFDictionaryRef *);

    LSGetCurrentASN_fn getASN = (LSGetCurrentASN_fn)dlsym(RTLD_DEFAULT, "_LSGetCurrentApplicationASN");
    LSSetAppInfoItem_fn setInfo = (LSSetAppInfoItem_fn)dlsym(RTLD_DEFAULT, "_LSSetApplicationInformationItem");
    CFStringRef *keyPtr = (CFStringRef *)dlsym(RTLD_DEFAULT, "_kLSDisplayNameKey");
    if (!getASN || !setInfo || !keyPtr || !*keyPtr) return;

    CFTypeRef asn = getASN();
    if (!asn) return;
    // -2 == kLSDefaultSessionID
    (void)setInfo(-2, asn, *keyPtr, (__bridge CFStringRef)name, NULL);
}

void gh_screen_apply_identity(const char *vm_name, const char *machine_kind) {
    NSString *name = (vm_name && vm_name[0] != '\0') ? [NSString stringWithUTF8String:vm_name] : nil;
    NSString *kind = (machine_kind && machine_kind[0] != '\0') ? [NSString stringWithUTF8String:machine_kind] : @"";
    void (^apply)(void) = ^{
        NSImage *icon = drawOsBadgeIcon(loadBaseAppIcon(), kind);
        if (icon) {
            gDefaultScreenIcon = icon;
            NSApp.applicationIconImage = icon;
            [NSApp.dockTile display];
        }
        if (name.length > 0) {
            applyLaunchServicesDisplayName(name);
            NSApp.mainMenu = GHAppsBuildMainMenuForTitle(name);
        }
    };
    if ([NSThread isMainThread]) {
        apply();
    } else {
        dispatch_sync(dispatch_get_main_queue(), apply);
    }
}
