// Placing, parking and curing cells, and the work pass.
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
            if (Hit(x, y, bw + CellGap, bh + CellGap, o.X, o.Y, o.CellW + CellGap, o.CellH + CellGap)) return true;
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
        else if (c.ClearWait != 0) { c.ClearWait = 0; c.InTries = 0; c.InAt = now + InsetFirstMs; }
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
            xs.Add(o.X + o.CellW + CellGap);
            ys.Add(o.Y + o.CellH + CellGap);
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
        PlaceTodo();
        if (PackAgain()) PlaceTodo();
    }

    void PlaceTodo()
    {
        List<Cell> todo = new List<Cell>();
        foreach (Cell c in cells.Values) if (!c.Placed && c.Active) todo.Add(c);
        if (todo.Count == 0) return;
        todo.Sort(delegate(Cell a, Cell b) { return a.Order.CompareTo(b.Order); });
        foreach (Cell c in todo) { PlaceCell(c); c.ThumbDirty = true; if (c.Placed) c.EverPlaced = true; }
    }

    // A window with no spot on a screen that has room for all of them, packed anew: the room is in pieces, left by a window
    // that closed or became smaller. The screen the windows need is worked out for a fresh packing, so it does not grow, and
    // the window stayed an overflow cell over another, whose host window was gone for good (measured: four windows on a screen
    // wide enough for them, one hidden). Every window is placed again then, in order, as after a change of mode: once for
    // the windows and the screen there are, so that one a popup keeps from its spot is not tried over and over.
    string packedAgainFor = "";

    bool PackAgain()
    {
        bool stuck = false;
        List<Cell> all = new List<Cell>();
        foreach (Cell c in cells.Values)
        {
            if (!c.Active || c.Popup || c.OnSite || c.CellW <= 0 || c.CellH <= 0) continue;
            all.Add(c);
            if (c.Owner == IntPtr.Zero && (c.Overflow || !c.Placed)) stuck = true;
        }
        if (!stuck) return false;
        all.Sort(delegate(Cell a, Cell b) { return a.Order.CompareTo(b.Order); });
        List<int[]> sizes = new List<int[]>();
        System.Text.StringBuilder what = new System.Text.StringBuilder().Append(packR - packL).Append('x').Append(packB - packT);
        foreach (Cell c in all) { sizes.Add(new int[] { c.CellW, c.CellH }); what.Append(' ').Append(c.Src.ToInt64()).Append(':').Append(c.CellW).Append('x').Append(c.CellH); }
        if (what.ToString() == packedAgainFor || !PacksInto(sizes, packR - packL, packB - packT)) return false;
        packedAgainFor = what.ToString();
        foreach (Cell c in all) { c.Placed = false; c.Overflow = false; c.ThumbDirty = true; }
        return true;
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
            Preview(c); Back(c);
        }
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

    // A window that comes larger than the host's monitor, as one whose program remembers its size from a larger monitor does,
    // is cut to the monitor before it gets a cell. The host cuts its own window to the monitor a moment later anyway, and
    // until then the window was an overflow cell over every other, whose host windows closed and opened again, on a screen
    // grown to the largest there is (measured: System Information came 4850 wide to a monitor of 1920).
    void CutToMonitor(Cell c)
    {
        if (floorW <= 0 || floorH <= 0 || (c.Style & WS_THICKFRAME) == 0 || IsZoomed(c.Src) || IsIconic(c.Src) || IsHungAppWindow(c.Src)) return;
        int w, h;
        if (!UnzoomSize(c, out w, out h)) return;
        int hadW = c.Win.R - c.Win.L, hadH = c.Win.B - c.Win.T;
        if (w >= hadW && h >= hadH) return;
        SetWindowPos(c.Src, IntPtr.Zero, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        // Its cell is the size it will have, so the screen is not grown for the one it came with.
        c.SrcW = Math.Max(MinCellSide, c.SrcW - (hadW - w)); c.SrcH = Math.Max(MinCellSide, c.SrcH - (hadH - h));
        c.CellW = Math.Min(c.SrcW, ovW); c.CellH = Math.Min(c.SrcH, ovH);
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

    // ================================================================ Square corners
    // Windows 11 rounds a window's corners, and what lies outside the round is the overlay's dark in the window's picture: four
    // dark wedges at the corners of its host window (measured). A host window has the corners its own desktop gives it, so the
    // guest's window is asked to have square ones, and is given its rounding back when the helper lets it go. A program that
    // has a wish of its own keeps it.
    void Square(Cell c)
    {
        if (c.Popup || c.Squared) return;
        int had, square = DWMWCP_DONOTROUND;
        try
        {
            if (DwmGetWindowAttribute(c.Src, DWMWA_WINDOW_CORNER_PREFERENCE, out had, 4) != 0 || had != DWMWCP_DEFAULT) return;
            if (DwmSetWindowAttribute(c.Src, DWMWA_WINDOW_CORNER_PREFERENCE, ref square, 4) == 0) c.Squared = true;
        }
        catch { }                                       // a dwmapi.dll from before these attributes
    }

    void Unsquare(Cell c)
    {
        if (!c.Squared) return;
        c.Squared = false;
        int round = DWMWCP_DEFAULT;
        if (IsWindow(c.Src)) DwmSetWindowAttribute(c.Src, DWMWA_WINDOW_CORNER_PREFERENCE, ref round, 4);
    }

    // ================================================================ Work: one coalesced pass
    void Work()
    {
        if (shutDown) return;
        if (ScreenAway()) { ArmWork(HeartbeatMs); return; }      // held until the windows' monitor is back (see ScreenAway)
        KeepSizes();                            // before any window is read on a screen of another size
        if (sizesWaitSince >= 0 || Now() < sizesGuardUntil) PutSizesBack();   // a size waits for its scale to be back, or is kept after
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
        // Windows keeps its scale as a step from the one it recommends, and a new mode can move that one: for a moment Windows
        // is at another scale, and setting it back from inside the message that says so did not always hold (measured: the host
        // saw 175 % after a wider screen and asked for 125 % again). So it is looked at for a while after, and the host is not
        // told of the moment between (Held).
        if (now < scaleWatchUntil && wantedPercent > 0 && PercentNow() != wantedPercent) { KeepScale(); Hold(now + ScaleSettleMs); }
        if (scanDue) { scanDue = false; Scan(now); }
        int next = FastPass(now);
        Settle(now);
        PlaceAll();
        UpdateHidden();
        ApplyThumbs();
        MeasureInsets(now);
        foreach (Cell c in cells.Values) if (c.Pre != IntPtr.Zero && c.InDone && now >= c.PreUntil) DropPreview(c);
        ComputeParents();
        ParkAll(now);
        LayoutStep();
        ReleaseHeld(now);
        if (heldBack) { long r = holdUntil > now ? holdUntil - now : 100; if (r < 10) r = 10; if (r < next) next = (int)r; }
        if (waitingLaunches.Count > 0) { long r = launchBy - now; if (r < 10) r = 10; if (r < next) next = (int)r; }
        if ((now < scaleWatchUntil || sizesWaitSince >= 0 || now < sizesGuardUntil) && next > 50) next = 50;
        readPercent = PercentNow();
        foreach (Cell c in cells.Values)
        {
            if (c.MoveAt != 0) { long r = c.MoveAt - now; if (r < 1) r = 1; if (r < next) next = (int)r; }
            if (c.AwayW > 0) { long r = Math.Min(c.AwayUntil - now, PutBackStepMs); if (r < 10) r = 10; if (r < next) next = (int)r; }   // not 1 ms: a size noted for a window that is not looked at stays past its time
            if (c.ParkAfter > now) { long r = c.ParkAfter - now; if (r < next) next = (int)r; }
            if (c.Active && !c.Placed && Waiting(c, now)) { long r = c.BornAt + NewcomerWaitMs - now; if (r < 1) r = 1; if (r < next) next = (int)r; }
            // Only as long as Still waits at the most: a window the host is not told of for another reason is not looked at a hundred times a second.
            if (c.Active && !c.Popup && !c.Told && now - c.BornAt <= NewSizeMostMs) { long r = c.StillAt + NewSizeStillMs - now; if (r < 10) r = 10; if (r < next) next = (int)r; }
            if (c.Pre != IntPtr.Zero && c.InDone) { long r = c.PreUntil - now; if (r < 10) r = 10; if (r < next) next = (int)r; }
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

}

}
