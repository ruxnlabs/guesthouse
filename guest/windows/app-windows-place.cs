// Placing, parking and curing cells, the work pass and popup parents.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public partial class AppWindows
{
    // ================================================================ Placement
    static bool Hit(int ax, int ay, int aw, int ah, int bx, int by, int bw, int bh)
    {
        return ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah;
    }

    // Does a box of the given size at (x, y) collide with another cell's box? Overflow cells take no space of their own.
    bool Collides(Cell self, int x, int y, int bw, int bh)
    {
        foreach (Cell o in cells.Values)
        {
            // A menu that closed keeps its place only so it can come back, not against other windows. A cell on site lies over its
            // program's window and takes no space of its own either, or that window could not have its place back after a change of mode.
            // An overflow cell takes no space either, as a window under it is only hidden; a popup there would never be seen.
            if (o == self || !o.Placed || (o.Overflow && !self.Popup) || o.OnSite || (o.Popup && !o.Active)) continue;
            if (Hit(x, y, bw, bh, o.X, o.Y, o.CellW, o.CellH)) return true;
        }
        return false;
    }

    // The window's picture changed size. The cell keeps its place when the new size still fits there, otherwise
    // it keeps showing the part that fits and moves once after SettleMs (so a drag-resize moves it once, not per step).
    void OnSrcSize(Cell c, int sw, int sh, long now)
    {
        c.SrcW = sw; c.SrcH = sh;
        if (!c.Popup) ReadCaption(c);
        else if (c.InDone) { c.InDone = false; c.InTries = 0; c.HaveCand = false; c.InAt = now + InsetFirstMs; c.InL = c.InT = c.InR = c.InB = 0; }   // a new size has new margins
        int wantW = Math.Min(sw - c.InL - c.InR, ovW), wantH = Math.Min(sh - c.InT - c.InB, ovH);
        c.ThumbDirty = true;
        if (!c.Placed) { c.CellW = wantW; c.CellH = wantH; return; }
        if (c.OnSite) { c.CellW = wantW; c.CellH = wantH; c.MoveAt = 0; c.Placed = false; return; }   // it never fits "in place": it lies over its window
        if (wantW == c.CellW && wantH == c.CellH && c.MoveAt == 0) return;
        if (c.Overflow || !FitsInPlace(c, wantW, wantH))
        {
            c.CellW = Math.Min(c.CellW, wantW); c.CellH = Math.Min(c.CellH, wantH);
            c.WantW = wantW; c.WantH = wantH;
            c.MoveAt = now + SettleMs;
            if (c.MoveAt == 0) c.MoveAt = 1;
        }
        else { c.CellW = wantW; c.CellH = wantH; c.MoveAt = 0; }
    }

    bool FitsInPlace(Cell c, int w, int h)
    {
        if (c.X + w > packR || c.Y + h > packB) return false;
        return !Collides(c, c.X, c.Y, w, h);
    }

    // Moves cells whose resize settled. This is the only time a cell moves because of its own size.
    void Settle(long now)
    {
        foreach (Cell c in cells.Values)
        {
            if (c.MoveAt == 0 || now < c.MoveAt) continue;
            c.MoveAt = 0;
            c.ThumbDirty = true;
            // Unmaximize and HoldZoomed ask for a move with no size of their own: the window's picture is the size. A size wanted
            // before and left over made the cell that size for good, as the picture's size did not change again (the cell of
            // Word at 0x0, measured; a left-over size is the inferred cause of Word left an overflow cell once).
            if (c.WantW <= 0 || c.WantH <= 0) { c.WantW = Math.Min(c.SrcW - c.InL - c.InR, ovW); c.WantH = Math.Min(c.SrcH - c.InT - c.InB, ovH); }
            if (!c.Overflow && FitsInPlace(c, c.WantW, c.WantH)) { c.CellW = c.WantW; c.CellH = c.WantH; continue; }
            c.CellW = c.WantW; c.CellH = c.WantH;
            c.Placed = false;                           // PlaceAll finds a new spot
        }
    }

    // First spot (top to bottom, left to right) where the cell's box fits among the cells that are already placed.
    // Candidates are the corners next to existing boxes, so cells pack against each other and the edge of the work area.
    bool TrySpot(Cell c)
    {
        int bw = c.CellW, bh = c.CellH;
        List<int> xs = new List<int>(); List<int> ys = new List<int>();
        xs.Add(packL); ys.Add(packT);
        foreach (Cell o in cells.Values)
        {
            if (o == c || !o.Placed || o.Overflow || o.OnSite || (o.Popup && !o.Active)) continue;
            xs.Add(o.X + o.CellW);
            ys.Add(o.Y + o.CellH);
        }
        xs.Sort(); ys.Sort();
        foreach (int y in ys)
        {
            if (y + bh > packB) break;
            foreach (int x in xs)
            {
                if (x + bw > packR) break;
                if (!Collides(c, x, y, bw, bh)) { c.X = x; c.Y = y; c.Placed = true; c.Overflow = false; return true; }
            }
        }
        return false;
    }

    // Place a cell: a free spot; else an overflow cell at the corner of the work area that hides the cells it lies over.
    // A popup never overflows (it would hide real cells for a moment). With no free spot, which is the case whenever a window
    // fills the screen (a maximized one does, after Unzoom), it is shown where it really is (PlaceOnSite); else it has no picture.
    void PlaceCell(Cell c)
    {
        c.OnSite = false;
        if (c.Popup && c.InDone && PlaceInside(c)) return;
        if (TrySpot(c)) return;
        // A dialog comes up before the screen has grown for it. As an overflow cell it would hide its own program's window,
        // whose host window would go and come back over it. Where it really is, it hides nothing until the screen has grown.
        if (c.Popup || c.Owner != IntPtr.Zero) { if (PlaceOnSite(c)) return; }
        // A window that just came gets the screen grown for it (NeedJson counts it) before it would hide the others: as an overflow
        // cell it closed every host window it lay over for the second the screen took to grow, and they opened again after (measured).
        if (!c.Popup && Waiting(c, Now())) { c.Placed = false; c.Overflow = false; return; }
        if (!c.Popup) { c.X = packL; c.Y = packT; c.Placed = true; c.Overflow = true; }
        else { c.Placed = false; c.Overflow = false; }
    }

    const long NewcomerWaitMs = 3000;           // the host grows the screen after 0.5 s; the new mode takes about a second more

    // Whether a window with no spot still waits for the screen to grow for it.
    // One that has been shown already does not go out of sight again for this.
    static bool Waiting(Cell c, long now) { return !c.Popup && !c.EverPlaced && now - c.BornAt < NewcomerWaitMs; }

    // Where a popup's picture goes in the overlay to be at the same point of its window's picture as the popup really is over
    // that window: its real place, moved as far as the window's cell lies from the window (nothing for a parked window). One
    // that reaches past an edge (Word opens its dialogs 5 px above the screen, then moves them) is shown that much inside it.
    int SiteX(Cell c) { return Math.Max(0, Math.Min(c.Frame.L + c.InL - vx + c.SiteDX, ovW - c.CellW)); }
    int SiteY(Cell c) { return Math.Max(0, Math.Min(c.Frame.T + c.InT - vy + c.SiteDY, ovH - c.CellH)); }

    // The window of its own program a popup belongs to: the one its owners lead to, else the one it lies over the most.
    Cell SiteCell(Cell c)
    {
        for (IntPtr o = c.Owner; o != IntPtr.Zero; o = GetWindow(o, GW_OWNER))
        {
            Cell oc;
            if (cells.TryGetValue(o, out oc) && SiteWindow(c, oc)) return oc;
        }
        Cell under = null;
        long best = 0;
        foreach (Cell b in cells.Values)
        {
            if (!SiteWindow(c, b)) continue;
            long ix = Math.Min(c.Frame.R, b.Frame.R) - Math.Max(c.Frame.L, b.Frame.L);
            long iy = Math.Min(c.Frame.B, b.Frame.B) - Math.Max(c.Frame.T, b.Frame.T);
            if (ix > 0 && iy > 0 && ix * iy > best) { best = ix * iy; under = b; }
        }
        return under;
    }

    // A popup with no free spot is shown on site, against the window of its own program it belongs to: the one its owners lead
    // to, else the one it lies over the most. Its picture then sits at the same point of that window's cell as in the window the
    // app drew it over, so the window's host window shows it where the popup's host surface is anyway. A window that covers the
    // screen and is not parked (a maximized one Windows keeps so) counts too: the offset of its cell is taken along.
    bool PlaceOnSite(Cell c)
    {
        int w = c.CellW, h = c.CellH;
        if (w <= 0 || h <= 0 || w > ovW || h > ovH) return false;
        Cell under = SiteCell(c);
        if (under == null) return false;
        c.SiteDX = vx + under.X - under.Frame.L; c.SiteDY = vy + under.Y - under.Frame.T; c.SiteUnder = under.Src;
        c.X = SiteX(c); c.Y = SiteY(c);
        if (!Hit(c.X, c.Y, w, h, under.X, under.Y, under.CellW, under.CellH)) { c.SiteDX = c.SiteDY = 0; return false; }
        c.Placed = true; c.Overflow = false; c.OnSite = true;
        return true;
    }

    // A popup that lies wholly over a window of its own program is shown there, over that window's picture, and not on a spot of
    // its own. DWM then draws it over the window as on a real desktop: what it lets through (a WinUI menu's acrylic, its round
    // corners, its shadow) has the window behind it and not the overlay's dark (measured: such a menu was grey with dark wedges
    // at its corners), and when it opens or closes its cell shows the window, never an empty spot. Its margins have to be known
    // first, as they say where the popup itself lies; until then it has a spot of its own, where they are measured, and a
    // second picture over its window (Preview).
    bool PlaceInside(Cell c)
    {
        int x = c.X, y = c.Y; bool placed = c.Placed, overflow = c.Overflow;
        Cell u;
        if (PlaceOnSite(c) && cells.TryGetValue(c.SiteUnder, out u)
            && c.X == c.Frame.L + c.InL - vx + c.SiteDX && c.Y == c.Frame.T + c.InT - vy + c.SiteDY      // not moved in from an edge of the screen
            && c.X >= u.X && c.Y >= u.Y && c.X + c.CellW <= u.X + u.CellW && c.Y + c.CellH <= u.Y + u.CellH) return true;
        c.X = x; c.Y = y; c.Placed = placed; c.Overflow = overflow; c.OnSite = false; c.SiteDX = c.SiteDY = 0;
        return false;
    }

    // Whether the window a cell on site is shown against is still there, with its cell as far from it as when it was placed.
    bool SiteHolds(Cell c)
    {
        Cell u;
        return cells.TryGetValue(c.SiteUnder, out u) && SiteWindow(c, u) && vx + u.X - u.Frame.L == c.SiteDX && vy + u.Y - u.Frame.T == c.SiteDY;
    }

    // A window a popup or dialog can be shown on site against: a shown window of the same program.
    static bool SiteWindow(Cell c, Cell b)
    {
        return b != c && (b.Pid == c.Pid || b.AppPid == c.Pid) && b.Active && !b.Popup && b.Placed && !b.Hidden && !b.Iconic && !b.OnSite;
    }

    void PlaceAll()
    {
        // A popup shown on site goes where the popup went, and gets a free spot again if one has come up meanwhile.
        foreach (Cell c in cells.Values)
            if (c.OnSite && c.Placed && c.Active && (c.X != SiteX(c) || c.Y != SiteY(c) || !SiteHolds(c))) c.Placed = false;
        // A dialog first shows up where it cannot be on site (off the screen, before its program moves it over itself), so an
        // overflow dialog tries again on each pass rather than hide its program's window until the screen has grown.
        foreach (Cell c in cells.Values)
            if (c.Overflow && c.Placed && c.Active && !c.Popup && c.Owner != IntPtr.Zero && PlaceOnSite(c)) c.ThumbDirty = true;
        // An overflow cell takes a free spot as soon as there is one: a window that closed, or a work area that grew after the
        // change of mode had placed every cell (the taskbar settles after WM_DISPLAYCHANGE, measured), frees one without any change
        // of mode, and the screen the windows need is then the one they have, so nothing else would place it again.
        List<Cell> over = new List<Cell>();
        foreach (Cell c in cells.Values) if (c.Overflow && c.Placed && c.Active && !c.Popup) over.Add(c);
        over.Sort(delegate(Cell a, Cell b) { return a.Order.CompareTo(b.Order); });
        foreach (Cell c in over) if (TrySpot(c)) c.ThumbDirty = true;
        List<Cell> todo = new List<Cell>();
        foreach (Cell c in cells.Values) if (!c.Placed && c.Active) todo.Add(c);
        if (todo.Count == 0) return;
        todo.Sort(delegate(Cell a, Cell b) { return a.Order.CompareTo(b.Order); });
        foreach (Cell c in todo) { PlaceCell(c); c.ThumbDirty = true; if (c.Placed) c.EverPlaced = true; }
    }

    // An overflow cell hides (not moves) every cell it lies over; of two overflow cells the one raised last wins.
    void UpdateHidden()
    {
        foreach (Cell a in cells.Values)
        {
            bool hid = false;
            if (a.Active && a.Placed && !a.OnSite)            // one on site lies over its own window by design
            {
                foreach (Cell b in cells.Values)
                {
                    if (b == a || !b.Active || !b.Placed || !b.Overflow) continue;
                    if (a.Overflow && b.Stamp < a.Stamp) continue;
                    if (Hit(a.X, a.Y, a.CellW, a.CellH, b.X, b.Y, b.CellW, b.CellH)) { hid = true; break; }
                }
            }
            if (hid != a.Hidden) { a.Hidden = hid; a.ThumbDirty = true; }
        }
    }

    // Writes the thumbnail properties of cells that changed. Destination = source size = cell size, so nothing is scaled.
    void ApplyThumbs()
    {
        foreach (Cell c in cells.Values)
        {
            if (!c.Active || c.Thumb == IntPtr.Zero || !c.ThumbDirty) continue;
            if (c.Iconic && c.ThumbApplied) { c.ThumbDirty = false; continue; }   // keep what a minimized window last showed
            int w = Math.Min(c.CellW, c.SrcW - c.InL - c.InR), h = Math.Min(c.CellH, c.SrcH - c.InT - c.InB);
            DWM_THUMBNAIL_PROPERTIES p = new DWM_THUMBNAIL_PROPERTIES();
            p.dwFlags = DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY;
            // The source rectangle is measured from the window rectangle's corner, which on Windows 10 and 11 lies in the
            // invisible resize border, about 7 px left of what DWM calls the frame. Start at the frame, or the picture
            // sits that much to the right with the border's emptiness on its left (seen on a GPU guest).
            int ox = Math.Max(0, c.Frame.L - c.Win.L) + c.InL, oy = Math.Max(0, c.Frame.T - c.Win.T) + c.InT;
            // A popup on site shows its margins too, as far as they lie over its window: its shadow, in that window's picture.
            int ml = 0, mt = 0, mr = 0, mb = 0;
            Cell u;
            if (c.Popup && c.OnSite && cells.TryGetValue(c.SiteUnder, out u))
            {
                ml = Math.Max(0, Math.Min(c.InL, c.X - u.X)); mt = Math.Max(0, Math.Min(c.InT, c.Y - u.Y));
                mr = Math.Max(0, Math.Min(c.InR, u.X + u.CellW - c.X - w)); mb = Math.Max(0, Math.Min(c.InB, u.Y + u.CellH - c.Y - h));
            }
            p.rcDestination = new RECT { L = c.X - ml, T = c.Y - mt, R = c.X + w + mr, B = c.Y + h + mb };
            p.rcSource = new RECT { L = ox - ml, T = oy - mt, R = ox + w + mr, B = oy + h + mb };
            p.opacity = 255;
            p.fVisible = c.Placed && !c.Hidden;
            p.fSourceClientAreaOnly = false;
            if (DwmUpdateThumbnailProperties(c.Thumb, ref p) == 0) { c.ThumbDirty = false; c.ThumbApplied = true; }
            Preview(c);
        }
    }

    // A new popup's margins are measured in a spot of its own, on the overlay's dark, and until they are known the host is not
    // told of it. That takes as long as the popup takes to open (0.45 s for a menu of Notepad, measured), and all that time
    // its window's picture showed nothing of it, or a grey form of it that was not ours. So a second picture of the popup, whole,
    // lies over its window's picture meanwhile: where the popup really is, and as far as that picture reaches.
    void Preview(Cell c)
    {
        Cell u = null;
        bool want = c.Popup && c.Active && c.Placed && !c.OnSite && !c.InDone && (u = SiteCell(c)) != null;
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
        DropPreview(c);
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
    void MeasureInsets(long now)
    {
        foreach (Cell c in cells.Values)
        {
            if (c.InDone || !c.Active || !c.Popup || !c.Placed || c.Thumb == IntPtr.Zero || c.ThumbDirty || now < c.InAt) continue;
            int w = c.SrcW, h = c.SrcH;
            int[] px = (w >= 8 && h >= 8 && w <= 4096 && h <= 4096) ? CaptureOverlay(vx + c.X, vy + c.Y, w, h) : null;
            bool blank = px == null;
            if (!blank)
            {
                blank = true;
                for (int i = 0; i < px.Length && blank; i += 37) if ((px[i] & 0xFFFFFF) != 0) blank = false;
            }
            if (blank && ++c.InTries < InsetTriesMax) { c.InAt = now + InsetRetryMs; continue; }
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
            c.CellW = Math.Min(w - l - r, ovW); c.CellH = Math.Min(h - t - b, ovH);
            if (c.OnSite) { c.X = SiteX(c); c.Y = SiteY(c); }   // the menu alone, still where it really is
            else PlaceInside(c);                                 // its margins known, it may lie wholly over its window
            c.InDone = true; c.ThumbDirty = true;
            ApplyThumbs();
        }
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

    // ================================================================ Parking
    static bool InMoveSize(IntPtr h)
    {
        uint pid;
        uint thread = GetWindowThreadProcessId(h, out pid);
        GUITHREADINFO info = new GUITHREADINFO();
        info.cbSize = Marshal.SizeOf(typeof(GUITHREADINFO));
        return GetGUIThreadInfo(thread, ref info) && (info.flags & GUI_INMOVESIZE) != 0;
    }

    bool CoversScreen(Cell c)
    {
        return (c.Frame.R - c.Frame.L) >= GetSystemMetrics(SM_CXSCREEN) && (c.Frame.B - c.Frame.T) >= GetSystemMetrics(SM_CYSCREEN);
    }

    // Moves every app window that has a cell so that its frame sits at its cell, and puts back one that has left. Left alone: popups, which
    // cannot be moved; minimized and maximized windows and ones as big as the screen, which Windows places itself; a window the user is
    // moving or sizing right now (it is put back when the user lets go); a window that is stuck; and a window that keeps leaving.
    void ParkAll(long now)
    {
        if (desktopKind != "normal") return;
        foreach (Cell c in cells.Values) Park(c, now);
    }

    void Park(Cell c, long now)
    {
        if (!c.Active || c.Popup || !c.Placed || c.Iconic || c.Cloaked) return;
        if (now < c.ParkAfter) return;
        IntPtr h = c.Src;
        if ((IsZoomed(h) && !c.HeldZoomed) || CoversScreen(c) || IsHungAppWindow(h) || InMoveSize(h)) return;
        ReadState(c, now);                              // the pass may have run before the window's last move was seen
        int wantL = vx + c.X, wantT = vy + c.Y;
        if (c.Frame.L == wantL && c.Frame.T == wantT) { c.ParkTries = 0; return; }
        if (++c.ParkTries > ParkTriesMax) { c.ParkTries = 0; c.ParkAfter = now + ParkBackoffMs; return; }
        // The window rectangle reaches past the frame into the invisible border, so the corner to aim at is further out.
        int x = wantL - (c.Frame.L - c.Win.L), y = wantT - (c.Frame.T - c.Win.T);
        if (!c.HasOrig) { c.HasOrig = true; c.OrigL = c.Win.L; c.OrigT = c.Win.T; }
        SetWindowPos(h, IntPtr.Zero, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        c.ParkAfter = now + ParkSettleMs;
    }

    // ================================================================ Layered cure
    // Chromium treats a window as covered, and stops painting, when a window above it fully covers it, unless that
    // window is layered. So each app window is given WS_EX_LAYERED with alpha 254 once. Only styles set here are undone.
    void Cure(Cell c)
    {
        if (c.Popup || c.Cured || c.CureTries >= 3) return;
        IntPtr h = c.Src;
        if (IsHungAppWindow(h)) return;                 // SetWindowLongPtr would wait for a stuck window
        long ex = GetWindowLongPtr(h, GWL_EXSTYLE).ToInt64();
        if ((ex & WS_EX_LAYERED) != 0) return;          // the app's own layered window: leave it alone
        bool noCaption = (c.Style & WS_CAPTION) != WS_CAPTION;
        if (noCaption && CoversScreen(c)) return;       // borderless fullscreen (a game): layering could cost it direct presentation
        SetWindowLongPtr(h, GWL_EXSTYLE, new IntPtr(ex | WS_EX_LAYERED));
        SetLayeredWindowAttributes(h, 0, (byte)AlphaForCure, LWA_ALPHA);
        if ((GetWindowLongPtr(h, GWL_EXSTYLE).ToInt64() & WS_EX_LAYERED) != 0) { c.Cured = true; c.CureTries++; }
    }

    // A maximized window covers the whole guest screen, which hides every other cell, takes no size the host asks for, and grows
    // with the screen. So it comes out of that as a window like the others, a monitor's work area at most (the host's floor), and is
    // maximized again at the end. A borderless full screen window (a game) is left alone. One that goes back to maximized at once
    // 3 times stays maximized, but at that same size and parked like any other (Windows keeps a maximized window maximized at a
    // size and place it is given, measured with Word): left covering the screen, it hid every other window. One the user maximizes
    // again after a while is taken out of that again.
    void Unzoom(Cell c)
    {
        long now = Now();
        if (!IsZoomed(c.Src))
        {
            c.HeldZoomed = false;
            if (c.UnzoomTries > 0 && now - c.UnzoomAt > UnzoomForgetMs) c.UnzoomTries = 0;
            return;
        }
        if (desktopKind != "normal" || IsHungAppWindow(c.Src)) return;
        if ((c.Style & WS_CAPTION) != WS_CAPTION) return;
        if (c.UnzoomTries >= 3) { HoldZoomed(c); return; }
        // A host that maximizes its own window for it is told, and the window goes back to the size it had: the host's window
        // is then maximized as its desktop does that, and asks for the size it has there. Taken out at a monitor's size instead,
        // the window was no maximized one on the host, and came out wider than the screen by what a maximized window's frame
        // has over a plain one's (measured at 125 %: 3844 on a screen of 3840, so the screen grew for it and shrank again).
        // One back in maximize as soon as it is out is the program's doing, which the old way below deals with.
        if (hostMaximizes && now - c.UnzoomAt >= ZoomAgainMs && Unmaximize(c, 0, 0))
        {
            c.UnzoomAt = now; c.Maximized++; c.WasZoomed = (c.Maximized & 1) == 1;
            ReadState(c, now);
            if (c.Overflow) c.Placed = false;
            return;
        }
        c.UnzoomTries++; c.UnzoomAt = now;
        int w, h;
        // Its new size is read at once, so the pass places it at that size: placed at the screen's size it was an overflow
        // cell that hid every other for a pass, and the host closed their windows (measured with Word, maximized again by
        // Windows as its monitor came back).
        if (UnzoomSize(c, out w, out h) && Unmaximize(c, w, h))
        {
            ReadState(c, now);
            if (c.Overflow) c.Placed = false;
        }
    }

    const long UnzoomForgetMs = 5000;
    const long ZoomAgainMs = 700;               // maximized again within this of being taken out: not the user's hand

    // The size a window comes out of maximized at: its frame, a monitor's work area at most. False when it would be too small.
    bool UnzoomSize(Cell c, out int w, out int h)
    {
        int borderW = (c.Win.R - c.Win.L) - (c.Frame.R - c.Frame.L), borderH = (c.Win.B - c.Win.T) - (c.Frame.B - c.Frame.T);
        w = c.Frame.R - c.Frame.L; h = c.Frame.B - c.Frame.T;
        if (floorW > 0 && floorH > 0)
        {
            int taskbarW = Math.Max(0, ovW - (packR - packL)), taskbarH = Math.Max(0, ovH - (packB - packT));
            w = Math.Min(w, floorW - taskbarW); h = Math.Min(h, floorH - taskbarH);
        }
        if (w < MinCellSide || h < MinCellSide) return false;
        w += borderW; h += borderH;
        return true;
    }

    // A window that keeps going back to maximized is left maximized at the size it would come out at; Park then moves it like the
    // others. Windows makes it cover the screen again at each change of the screen or the work area, and this sizes it again.
    void HoldZoomed(Cell c)
    {
        c.HeldZoomed = true;
        int w, h;
        if (!UnzoomSize(c, out w, out h)) return;
        if (c.Win.R - c.Win.L == w && c.Win.B - c.Win.T == h) return;
        SetWindowPos(c.Src, IntPtr.Zero, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        c.WantW = c.WantH = 0; c.AwayW = c.AwayH = 0;
        c.MoveAt = Now() + 1;
    }

    // Takes a maximized window out of that, at an outer size of w x h, or with none given at the size it had before it was
    // maximized, without the focus. Its place is the helper's to set, as for any.
    bool Unmaximize(Cell c, int w, int h)
    {
        WINDOWPLACEMENT wp = new WINDOWPLACEMENT();
        wp.length = Marshal.SizeOf(typeof(WINDOWPLACEMENT));
        if (!GetWindowPlacement(c.Src, ref wp)) return false;
        bool sized = w > 0 && h > 0;
        if (sized) { wp.normal.R = wp.normal.L + w; wp.normal.B = wp.normal.T + h; }
        wp.showCmd = SW_SHOWNOACTIVATE;
        wp.flags = 0;
        if (!SetWindowPlacement(c.Src, ref wp)) return false;
        // Some windows come back at a size they keep themselves (WinForms does, measured), so the size is set again.
        if (sized) SetWindowPos(c.Src, IntPtr.Zero, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        c.WasZoomed = true;
        c.AwayW = c.AwayH = 0;                  // a size owed from before the screen changed is not this one
        c.WantW = c.WantH = 0;                  // Settle takes the picture's size then, not one wanted before (see Settle)
        c.MoveAt = Now() + 1;
        return true;
    }

    // Called on each scan: sets the cure on windows that qualified late, and again where an app cleared it (at most 3 times).
    void KeepCured(Cell c)
    {
        if (c.Cured)
        {
            long ex = GetWindowLongPtr(c.Src, GWL_EXSTYLE).ToInt64();
            if ((ex & WS_EX_LAYERED) != 0) return;
            c.Cured = false;
        }
        Cure(c);
    }

    void Uncure(Cell c)
    {
        if (!c.Cured) return;
        c.Cured = false;
        IntPtr h = c.Src;
        if (!IsWindow(h) || IsHungAppWindow(h)) return;
        long ex = GetWindowLongPtr(h, GWL_EXSTYLE).ToInt64();
        if ((ex & WS_EX_LAYERED) != 0) SetWindowLongPtr(h, GWL_EXSTYLE, new IntPtr(ex & ~WS_EX_LAYERED));
    }

    // ================================================================ Work: one coalesced pass
    void Work()
    {
        if (shutDown) return;
        if (ScreenAway()) { ArmWork(HeartbeatMs); return; }      // held until the windows' monitor is back (see ScreenAway)
        KeepSizes();                            // before any window is read on a screen of another size
        // Windows keeps its scale as a step from the one it recommends, which grows with the resolution: a larger screen took
        // Windows from 100 % to 150 % by itself (measured, 6144x1300). The scale changes only when the host asks, so the one it had
        // when the helper started is kept until then.
        if (!scaleTaken)
        {
            scaleTaken = true;
            if (wantedPercent == 0) wantedPercent = PercentNow();
            if (wantedPercent == DpiSteps[0]) SetScale(wantedPercent);        // kept as the lowest step (see SetScale)
        }
        long now = Now();
        if (scanDue) { scanDue = false; Scan(now); }
        int next = FastPass(now);
        Settle(now);
        PlaceAll();
        UpdateHidden();
        ApplyThumbs();
        MeasureInsets(now);
        ComputeParents();
        ParkAll(now);
        LayoutStep();
        foreach (Cell c in cells.Values)
        {
            if (c.MoveAt != 0) { long r = c.MoveAt - now; if (r < 1) r = 1; if (r < next) next = (int)r; }
            if (c.AwayW > 0) { long r = Math.Min(c.AwayUntil - now, PutBackStepMs); if (r < 1) r = 1; if (r < next) next = (int)r; }
            if (c.ParkAfter > now) { long r = c.ParkAfter - now; if (r < next) next = (int)r; }
            if (c.Active && !c.Placed && Waiting(c, now)) { long r = c.BornAt + NewcomerWaitMs - now; if (r < 1) r = 1; if (r < next) next = (int)r; }
            if (!c.InDone && c.Active && c.Popup && c.Placed && c.Thumb != IntPtr.Zero) { long r = c.InAt - now; if (r < 10) r = 10; if (r < next) next = (int)r; }   // never a timer of 1 ms for a popup that has no place
        }
        if (next != int.MaxValue) ArmWork(next);
    }

    // Handles cells flagged by location and name events without a full scan. Returns ms until a deferred title is due.
    int FastPass(long now)
    {
        int next = int.MaxValue;
        IntPtr fg = GetForegroundWindow();
        foreach (Cell c in cells.Values)
        {
            if (!c.Active) continue;
            c.Fg = (c.Src == fg);
            if (c.AwayW > 0) { if (now >= c.AwayUntil) c.AwayW = c.AwayH = 0; c.LocDirty = true; }   // owed its size: looked at each pass, until the wait is over
            if (c.LocDirty) { c.LocDirty = false; ReadState(c, now); if (!c.Popup) Unzoom(c); }   // maximized: out of it before it is placed
            if (c.NameDirty)
            {
                long since = now - c.TitleAt;
                if (since >= TitleMs) { c.Title = TextOf(c.Src); c.TitleAt = now; c.NameDirty = false; }
                else { long r = TitleMs - since; if (r < next) next = (int)r; }   // title changes at most once per TitleMs
            }
        }
        return next;
    }

    // The nearest owner of a window that is an app window here: the host keeps a dialog over its program's window.
    IntPtr OwnerCellOf(Cell c)
    {
        IntPtr o = c.Owner;
        for (int depth = 0; o != IntPtr.Zero && depth < 8; depth++)
        {
            Cell oc;
            if (cells.TryGetValue(o, out oc) && oc.Active && !oc.Popup) return o;
            o = GetWindow(o, GW_OWNER);
        }
        return IntPtr.Zero;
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
