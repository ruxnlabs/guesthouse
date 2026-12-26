/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import <AppKit/AppKit.h>

// Guest bytes reach Apple's PNG decoder in this process. Pass on only the header
// and the pixel data of a plain square 64..512 px picture with 8 bits a channel.
// A colour profile, palette, text, animation or interlacing never gets that far.
static BOOL validIconSide(NSUInteger side) {
    return side == 64 || side == 128 || side == 256 || side == 512;
}

static NSData *plainIcon(NSData *png) {
    static const unsigned char magic[] = {137,80,78,71,13,10,26,10};
    const unsigned char *p = png.bytes;
    NSUInteger n = png.length, at = sizeof magic;
    if (n < at || n > 1024 * 1024 || memcmp(p, magic, at)) return nil;
    NSMutableData *plain = [NSMutableData dataWithBytes:magic length:sizeof magic];
    BOOL header = NO, pixels = NO;
    while (n - at >= 12) {
        NSUInteger len = (NSUInteger)p[at] << 24 | (NSUInteger)p[at+1] << 16 | (NSUInteger)p[at+2] << 8 | p[at+3];
        const unsigned char *type = p + at + 4;
        if (len > n - at - 12) return nil;
        NSUInteger whole = len + 12;
        if (!header) {
            if (len != 13 || memcmp(type, "IHDR", 4)) return nil;
            NSUInteger w = (NSUInteger)type[4] << 24 | (NSUInteger)type[5] << 16 | (NSUInteger)type[6] << 8 | type[7];
            NSUInteger h = (NSUInteger)type[8] << 24 | (NSUInteger)type[9] << 16 | (NSUInteger)type[10] << 8 | type[11];
            // Square 8-bit RGB or RGBA, deflate, standard filter and no interlacing.
            if (w != h || !validIconSide(w) || type[12] != 8 ||
                (type[13] != 2 && type[13] != 6) || type[14] || type[15] || type[16]) return nil;
            header = YES;
            [plain appendBytes:p + at length:whole];
        } else if (!memcmp(type, "IDAT", 4)) {
            pixels = YES;
            [plain appendBytes:p + at length:whole];
        } else if (!memcmp(type, "IEND", 4)) {
            if (len || !pixels) return nil;
            [plain appendBytes:p + at length:whole];
            return plain;
        }
        at += whole;
    }
    return nil;
}

// The helper returns one square PNG (64..512 px) for a window. Keep the icon
// independent of any file representation or alternate image types an NSImage could contain.
static NSImage *windowIcon(NSData *png) {
    png = png ? plainIcon(png) : nil;
    if (!png) return nil;
    CGDataProviderRef provider = CGDataProviderCreateWithCFData((__bridge CFDataRef)png);
    if (!provider) return nil;
    CGImageRef image = CGImageCreateWithPNGDataProvider(provider, NULL, false, kCGRenderingIntentDefault);
    CGDataProviderRelease(provider);
    if (!image) return nil;
    size_t w = CGImageGetWidth(image), h = CGImageGetHeight(image);
    if (w != h || !validIconSide(w)) {
        CGImageRelease(image);
        return nil;
    }
    NSImage *icon = [[NSImage alloc] initWithCGImage:image size:NSMakeSize((CGFloat)w, (CGFloat)h)];
    CGImageRelease(image);
    return icon;
}

// Both executables carry the same trusted Retina image, including a viewer launched as a
// standalone helper where NSApp.applicationIconImage can be the generic app icon.
static NSImage *guesthouseBadge(void) {
    static const unsigned char bytes[] = {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wc23-extensions"
#embed "../../Resources/Assets.xcassets/AppIcon.appiconset/icon_128x128@2x.png"
#pragma clang diagnostic pop
    };
    return [[NSImage alloc] initWithData:[NSData dataWithBytes:bytes length:sizeof bytes]];
}

static NSImage *markedIconSize(NSImage *icon, NSImage *own, CGFloat side) {
    return [NSImage imageWithSize:NSMakeSize(side, side) flipped:NO drawingHandler:^BOOL(NSRect rect) {
        NSGraphicsContext.currentContext.imageInterpolation = NSImageInterpolationHigh;
        CGFloat k = side / 128.0;
        if (icon) {
            [icon drawInRect:rect];
        } else {
            // The Windows helper only has a picture once the program opens.
            [[NSColor colorWithSRGBRed:0.14 green:0.36 blue:0.73 alpha:1] setFill];
            [[NSBezierPath bezierPathWithRoundedRect:NSInsetRect(rect, 5 * k, 5 * k)
                                             xRadius:22 * k yRadius:22 * k] fill];
            [NSColor.whiteColor setFill];
            NSRectFill(NSMakeRect(26 * k, 45 * k, 76 * k, 58 * k));
            [NSColor.systemBlueColor setFill];
            NSRectFill(NSMakeRect(31 * k, 50 * k, 66 * k, 40 * k));
        }
        CGFloat badge = 56.0 * k;
        [own drawInRect:NSMakeRect(NSMaxX(rect) - badge, 0, badge, badge)];
        return YES;
    }];
}

static NSImage *markedIcon(NSImage *icon, NSImage *own) {
    return markedIconSize(icon, own, 256.0);
}
