// A popup's pictures, its margins, what lies beneath it, and which window it belongs to.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Collections.Generic;
using System.Drawing;
using System.Runtime.InteropServices;

public partial class AppWindows
{
    // ================================================================ A popup's pictures
    // A new popup's margins are measured in a spot of its own, on the overlay's dark, and until they are known the host is not
    // told of it. That takes as long as the popup takes to open (0.45 s for a menu of Notepad, measured), and all that time
    // its window's picture showed nothing of it, or a grey form of it that was not ours. So a second picture of the popup, whole,
    // lies over its window's picture meanwhile: where the popup really is, and as far as that picture reaches. It stays a moment
    // longer than the measuring: the first picture moves over the window then, and DWM took the second away a frame before it
    // showed the first there (measured: one picture in about fifty of a menu just opened had no menu in it).
    void Preview(Cell c)
    {
        Cell u = null;
        bool meanwhile = c.InDone ? Now() < c.PreUntil : !c.OnSite;
        bool want = c.Popup && c.Active && c.Placed && meanwhile && (u = SiteCell(c)) != null;
        RECT d = new RECT(), s = new RECT();
        if (want)
        {
            int bx = Math.Max(0, c.Frame.L - c.Win.L), by = Math.Max(0, c.Frame.T - c.Win.T);
            int l = u.X + c.Frame.L - u.Frame.L, t = u.Y + c.Frame.T - u.Frame.T;
            d.L = Math.Max(l, u.X); d.T = Math.Max(t, u.Y);
            d.R = Math.Min(l + c.SrcW - bx, u.X + u.CellW); d.B = Math.Min(t + c.SrcH - by, u.Y + u.CellH);
            s.L = bx + d.L - l; s.T = by + d.T - t; s.R = s.L + d.R - d.L; s.B = s.T + d.B - d.T;
            want = d.R > d.L && d.B > d.T;
        }
        if (!want) { DropPreview(c); return; }
        if (c.Pre == IntPtr.Zero && DwmRegisterThumbnail(Handle, c.Src, out c.Pre) != 0) { c.Pre = IntPtr.Zero; return; }
        DWM_THUMBNAIL_PROPERTIES p = new DWM_THUMBNAIL_PROPERTIES();
        p.dwFlags = DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY;
        p.rcDestination = d; p.rcSource = s; p.opacity = 255; p.fVisible = true; p.fSourceClientAreaOnly = false;
        DwmUpdateThumbnailProperties(c.Pre, ref p);
    }

    void DropPreview(Cell c)
    {
        if (c.Pre != IntPtr.Zero) { DwmUnregisterThumbnail(c.Pre); c.Pre = IntPtr.Zero; }
    }

    // A popup that hid has no picture from that moment. Until the next pass took its picture away, DWM drew in its place what it
    // draws for a window with nothing to show: a grey box with the program's icon (measured, for a frame or two).
    void HidePictures(Cell c)
    {
        DropPreview(c); Unback(c);
        if (c.Thumb == IntPtr.Zero) return;
        DWM_THUMBNAIL_PROPERTIES p = new DWM_THUMBNAIL_PROPERTIES();
        p.dwFlags = DWM_TNP_VISIBLE; p.fVisible = false;
        DwmUpdateThumbnailProperties(c.Thumb, ref p);
        c.ThumbDirty = true;                    // one that shows again before the pass has its picture again
    }

    // ================================================================ Popup margins
    // A menu of a WinUI program lives in a window that is larger than the menu: around it is room for its shadow, which the
    // window leaves clear and DWM's thumbnail shows as a dark band. Windows reports no rectangle for the menu alone, so the
    // picture the overlay shows of the popup is read from the screen, and the margin is where its edge is: the shadow is
    // dark and smooth, the menu begins at a step. A window whose outer pixels are not dark has no margin.
    static int Lum(int px) { return ((px >> 16) & 255) * 3 / 10 + ((px >> 8) & 255) * 6 / 10 + (px & 255) / 10; }

    // The distance from one end of a line of pixels to where the menu starts, or -1 if the line says nothing.
    static int EdgeMargin(int[] line)
    {
        int first = Lum(line[0]);
        if (first > ShadowMaxLum) return 0;
        int limit = Math.Min(line.Length / 2, InsetMax + 1);
        for (int i = 1; i < limit; i++)
            if (Math.Abs(Lum(line[i]) - first) > StepLum) return i;
        return -1;
    }

    // Finds the margins of the popups whose picture is up. A picture that is not there yet (all black) is tried again shortly.
    // The picture is the popup's own, as DWM has it, on black (PrintPopup): what the popup leaves clear is black in it wherever
    // the popup is shown. Read from the screen it was only so in a spot of its own on the overlay's dark, and a popup with no
    // such spot (a menu of a window nearly as wide as the screen) was shown whole, its shadow's room as part of it, and, pushed
    // in from the screen's edge by that room, beside itself in its window's picture (measured at 1920x1080 and 125 %).
    void MeasureInsets(long now)
    {
        foreach (Cell c in cells.Values)
        {
            if (c.InDone || !c.Active || !c.Popup || !c.Placed || c.Thumb == IntPtr.Zero || c.ThumbDirty || now < c.InAt) continue;
            int w = c.SrcW, h = c.SrcH;
            bool sized = w >= 8 && h >= 8 && w <= 4096 && h <= 4096;
            int[] px = sized ? PrintPopup(c, w, h) : null;
            if (px == null && sized && !c.OnSite) px = CaptureOverlay(vx + c.X, vy + c.Y, w, h);
            bool unread = px == null, blank = unread;
            if (!blank)
            {
                blank = true;
                for (int i = 0; i < px.Length && blank; i += 37) if ((px[i] & 0xFFFFFF) != 0) blank = false;
            }
            if (blank && c.ClearWait == 0 && ++c.InTries < InsetTriesMax) { c.InAt = now + InsetRetryMs; continue; }
            // A popup whose picture was read and still has nothing in it shows nothing. File Explorer keeps such a window over
            // its right-click menu, as room for a row of buttons that a click on no file does not have: shown, it covered the
            // menu's upper half with the window beneath it (measured). It gets no cell until something is in it, and is looked
            // at again, more and more rarely.
            if (blank && !unread)
            {
                c.ClearWait = c.ClearWait == 0 ? ClearRetryMs : Math.Min(c.ClearWait * 2, ClearRetryMaxMs);
                c.InAt = now + c.ClearWait;
                continue;
            }
            if (c.ClearWait != 0) { c.ClearWait = 0; c.InTries = 0; c.HaveCand = false; }   // something is in it now: read as a popup that just came
            int l = 0, t = 0, r = 0, b = 0;
            if (!blank)
            {
                int[] row = new int[w], col = new int[h];
                int mid = h / 2, cmid = w / 2;
                for (int x = 0; x < w; x++) row[x] = px[mid * w + x];
                int[] rrow = new int[w]; for (int x = 0; x < w; x++) rrow[x] = row[w - 1 - x];
                for (int y = 0; y < h; y++) col[y] = px[y * w + cmid];
                int[] rcol = new int[h]; for (int y = 0; y < h; y++) rcol[y] = col[h - 1 - y];
                int ml = EdgeMargin(row), mr = EdgeMargin(rrow), mt = EdgeMargin(col), mb = EdgeMargin(rcol);
                bool all = ml >= 0 && mr >= 0 && mt >= 0 && mb >= 0;
                // A WinUI menu opens with an animation, and its picture is not the final one until that is over. Two readings
                // of the same margins, a beat apart, are taken as the real ones; a menu that never settles is shown whole.
                bool same = all && c.HaveCand && c.CandL == ml && c.CandT == mt && c.CandR == mr && c.CandB == mb;
                if (!same && ++c.InTries < InsetTriesMax)
                {
                    if (all) { c.HaveCand = true; c.CandL = ml; c.CandT = mt; c.CandR = mr; c.CandB = mb; } else c.HaveCand = false;
                    c.InAt = now + InsetRetryMs;
                    continue;
                }
                if (same) { l = ml; r = mr; t = mt; b = mb; }
            }
            if (l + r >= w - MinCellSide || t + b >= h - MinCellSide) { l = t = r = b = 0; }
            c.InL = l; c.InT = t; c.InR = r; c.InB = b;
            c.Light = !blank && ReadsLight(px, w, h, l, t, r, b);
            c.CellW = Math.Min(w - l - r, ovW); c.CellH = Math.Min(h - t - b, ovH);
            if (c.OnSite) { c.X = SiteX(c); c.Y = SiteY(c); }   // the menu alone, still where it really is
            else PlaceInside(c);                                 // its margins known, it may lie wholly over its window
            c.InDone = true; c.ThumbDirty = true;
            if (c.Pre != IntPtr.Zero) c.PreUntil = now + PreviewHoldMs;
            ApplyThumbs();
            Update();                                            // what Back painted is on the screen before the host hears of the popup
        }
    }

    // The popup's own picture on black, as large as its thumbnail's source and from the same corner (its frame's), or null.
    int[] PrintPopup(Cell c, int w, int h)
    {
        IntPtr win = c.Src;
        RECT wr;
        if (IsHungAppWindow(win) || !GetWindowRect(win, out wr)) return null;
        int ww = wr.R - wr.L, wh = wr.B - wr.T;
        int ox = Math.Max(0, c.Frame.L - wr.L), oy = Math.Max(0, c.Frame.T - wr.T);
        if (ww < ox + w || wh < oy + h || ww > 8192 || wh > 8192) return null;
        IntPtr screen = GetDC(IntPtr.Zero);
        if (screen == IntPtr.Zero) return null;
        IntPtr dc = CreateCompatibleDC(screen), bmp = CreateCompatibleBitmap(screen, ww, wh);
        int[] bits = null;
        if (dc != IntPtr.Zero && bmp != IntPtr.Zero)
        {
            IntPtr old = SelectObject(dc, bmp);
            bool printed = PrintWindow(win, dc, PW_RENDERFULLCONTENT);
            SelectObject(dc, old);                      // GetDIBits wants a bitmap that no device context holds
            if (printed)
            {
                BITMAPINFOHEADER info = new BITMAPINFOHEADER();
                info.biSize = Marshal.SizeOf(typeof(BITMAPINFOHEADER)); info.biWidth = ww; info.biHeight = -wh; info.biPlanes = 1; info.biBitCount = 32;
                int[] all = new int[ww * wh];
                if (GetDIBits(dc, bmp, 0, (uint)wh, all, ref info, 0) != 0)
                {
                    bits = new int[w * h];
                    for (int y = 0; y < h; y++) Array.Copy(all, (oy + y) * ww + ox, bits, y * w, w);
                }
            }
        }
        if (bmp != IntPtr.Zero) DeleteObject(bmp);
        if (dc != IntPtr.Zero) DeleteDC(dc);
        ReleaseDC(IntPtr.Zero, screen);
        return bits;
    }

    // Whether a popup's picture, read over the overlay's dark, is a light one: its middle row and column inside its margins.
    static bool ReadsLight(int[] px, int w, int h, int l, int t, int r, int b)
    {
        long sum = 0; int n = 0;
        for (int x = l; x < w - r; x++, n++) sum += Lum(px[(h / 2) * w + x]);
        for (int y = t; y < h - b; y++, n++) sum += Lum(px[y * w + w / 2]);
        return n > 0 && sum / n >= LightMinLum;
    }

    // ================================================================ What lies beneath a popup
    // What a popup lets through (the acrylic of a WinUI menu, its round corners) shows what lies under its picture on the overlay.
    // Over its window that is the window (PlaceInside). In a spot of its own it was the overlay's dark: a light menu that hangs
    // out of its window came out grey, with dark wedges at its corners (measured). So a popup that reads light has white beneath
    // it there, as it has over a white window: it is its own colour, and its corners are square in it. A dark one keeps the dark.
    void Back(Cell c)
    {
        RECT want = new RECT();
        if (c.Active && c.Popup && c.Light && c.InDone && c.Placed && !c.OnSite && !c.Hidden)
            want = new RECT { L = c.X, T = c.Y, R = c.X + c.CellW + 1, B = c.Y + c.CellH + 1 };   // and the pixel beyond (CellGap)
        if (want.L == c.Backed.L && want.T == c.Backed.T && want.R == c.Backed.R && want.B == c.Backed.B) return;
        Unback(c);
        c.Backed = want;
        if (want.R > want.L) Invalidate(new Rectangle(want.L, want.T, want.R - want.L, want.B - want.T));
    }

    void Unback(Cell c)
    {
        if (c.Backed.R > c.Backed.L) Invalidate(new Rectangle(c.Backed.L, c.Backed.T, c.Backed.R - c.Backed.L, c.Backed.B - c.Backed.T));
        c.Backed = new RECT();
    }

    static int[] CaptureOverlay(int x, int y, int w, int h)
    {
        IntPtr screen = GetDC(IntPtr.Zero);
        if (screen == IntPtr.Zero) return null;
        IntPtr dc = CreateCompatibleDC(screen), bmp = CreateCompatibleBitmap(screen, w, h);
        int[] bits = null;
        if (dc != IntPtr.Zero && bmp != IntPtr.Zero)
        {
            IntPtr old = SelectObject(dc, bmp);
            bool copied = BitBlt(dc, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT);
            SelectObject(dc, old);                      // GetDIBits wants a bitmap that no device context holds
            if (copied)
            {
                BITMAPINFOHEADER info = new BITMAPINFOHEADER();
                info.biSize = Marshal.SizeOf(typeof(BITMAPINFOHEADER)); info.biWidth = w; info.biHeight = -h; info.biPlanes = 1; info.biBitCount = 32;
                bits = new int[w * h];
                if (GetDIBits(dc, bmp, 0, (uint)h, bits, ref info, 0) == 0) bits = null;
            }
        }
        if (bmp != IntPtr.Zero) DeleteObject(bmp);
        if (dc != IntPtr.Zero) DeleteDC(dc);
        ReleaseDC(IntPtr.Zero, screen);
        return bits;
    }

    // ================================================================ Popup parents
    // Owner chain first: the outermost owner that is an app window here. An owner the user never sees (a toolkit's hidden
    // window that owns every window of the program) has no cell and would leave the popup with nothing to hang on. Failing
    // that, the app window the popup lies over the most, windows of the same process before others.
    void ComputeParents()
    {
        foreach (Cell c in cells.Values)
        {
            if (!c.Active) continue;
            c.Parent = IntPtr.Zero; c.HasRel = false;
            c.OwnerCell = c.Popup ? IntPtr.Zero : OwnerCellOf(c);
            if (!c.Popup) continue;
            IntPtr root = IntPtr.Zero, o = c.Owner;
            for (int depth = 0; o != IntPtr.Zero && depth < 8; depth++)
            {
                Cell oc;
                if (cells.TryGetValue(o, out oc) && oc.Active) root = o;
                o = GetWindow(o, GW_OWNER);
            }
            if (root != IntPtr.Zero) c.Parent = root;
            else
            {
                long best = 0; IntPtr bestH = IntPtr.Zero;
                foreach (Cell b in cells.Values)
                {
                    if (b == c || !b.Active || b.Popup || b.Iconic) continue;
                    if (c.Stray && b.Pid != c.Pid && b.AppPid != c.Pid) continue;
                    long ix = Math.Min(c.Frame.R, b.Frame.R) - Math.Max(c.Frame.L, b.Frame.L);
                    long iy = Math.Min(c.Frame.B, b.Frame.B) - Math.Max(c.Frame.T, b.Frame.T);
                    if (ix <= 0 || iy <= 0) continue;
                    long score = ix * iy + (b.Pid == c.Pid ? (1L << 40) : 0);
                    if (score > best || (score == best && b.Z < ZOf(bestH))) { best = score; bestH = b.Src; }
                }
                if (bestH != IntPtr.Zero) c.Parent = bestH;
            }
            if (c.Parent != IntPtr.Zero)
            {
                RECT pf;
                Cell pc;
                if (cells.TryGetValue(c.Parent, out pc) && !pc.Iconic) pf = pc.Frame;
                else if (DwmGetWindowAttribute(c.Parent, DWMWA_EXTENDED_FRAME_BOUNDS, out pf, 16) != 0 && !GetWindowRect(c.Parent, out pf)) continue;
                c.HasRel = true; c.RelX = c.Frame.L + c.InL - pf.L; c.RelY = c.Frame.T + c.InT - pf.T;
            }
        }
    }

    int ZOf(IntPtr h) { Cell c; return cells.TryGetValue(h, out c) ? c.Z : int.MaxValue; }
}

}
