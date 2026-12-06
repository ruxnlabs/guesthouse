// Reading windows and the scan that decides which have cells.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

public partial class AppWindows
{
    // ================================================================ Reading windows
    bool EnumCollect(IntPtr h, IntPtr l) { enumList.Add(h); return true; }

    static string ClassOf(IntPtr h) { StringBuilder sb = new StringBuilder(256); GetClassName(h, sb, 256); return sb.ToString(); }
    static string TextOf(IntPtr h) { StringBuilder sb = new StringBuilder(512); GetWindowText(h, sb, 512); return sb.ToString(); }

    // The program's file name, as the host lists it. Cached; the cache is dropped every 30 s so reused process ids are looked up again.
    string ExeOf(uint pid)
    {
        long now = Now();
        if (now - exeNamesAt > 30000) { exeNames.Clear(); exeNamesAt = now; }
        string n;
        if (exeNames.TryGetValue(pid, out n)) return n;
        n = "?";
        IntPtr process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid);
        if (process != IntPtr.Zero)
        {
            StringBuilder path = new StringBuilder(1024);
            int size = path.Capacity;
            if (QueryFullProcessImageNameW(process, 0, path, ref size)) n = Path.GetFileName(path.ToString());
            CloseHandle(process);
        }
        exeNames[pid] = n;
        return n;
    }

    static bool IsKnownPopupClass(string cls)
    {
        for (int i = 0; i < PopupClassParts.Length; i++)
            if (cls.IndexOf(PopupClassParts[i], StringComparison.OrdinalIgnoreCase) >= 0) return true;
        return false;
    }

    // Decides whether a top-level window is one a cell is made for. Cheap tests first.
    Probe ProbeWindow(IntPtr h)
    {
        bool iconic = IsIconic(h);
        if (!IsWindowVisible(h) && !iconic) return null;
        uint pid; GetWindowThreadProcessId(h, out pid);
        if (pid == myPid) return null;
        string cls = ClassOf(h);
        if (Array.IndexOf(AlwaysSkip, cls) >= 0) return null;
        int cloak = 0; DwmGetWindowAttribute(h, DWMWA_CLOAKED, out cloak, 4);
        if (cloak != 0 && !iconic) return null;

        long st = GetWindowLongPtr(h, GWL_STYLE).ToInt64() & MASK32;
        long ex = GetWindowLongPtr(h, GWL_EXSTYLE).ToInt64() & MASK32;
        IntPtr owner = GetWindow(h, GW_OWNER);
        bool known = IsKnownPopupClass(cls);
        bool caption = (st & WS_CAPTION) == WS_CAPTION;
        bool toolish = (ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)) != 0;
        // A popup is a menu, tip or drop-down: a known class, or a window with no title bar that is a tool window,
        // never activates, or is an owned WS_POPUP. A heuristic.
        bool popup = known || (!caption && (toolish || (owner != IntPtr.Zero && (st & WS_POPUP) != 0)));
        // An unowned tool window is no app window. One that is a captionless WS_POPUP is a program's own drop-down (Word's
        // dialogs have theirs so): a popup, which only a window of its own program may take (see ComputeParents).
        bool stray = (ex & WS_EX_TOOLWINDOW) != 0 && owner == IntPtr.Zero && !known;
        if (stray && (caption || (st & WS_POPUP) == 0)) return null;

        RECT f = new RECT();
        if (!iconic)
        {
            if (DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, out f, 16) != 0)
                if (!GetWindowRect(h, out f)) return null;
            if (f.R - f.L < MinCellSide || f.B - f.T < MinCellSide) return null;
        }
        Probe p = new Probe();
        p.H = h; p.Owner = owner; p.Pid = pid; p.Cls = cls; p.Style = st; p.Ex = ex; p.Popup = popup; p.Stray = stray; p.Iconic = iconic; p.Frame = f;
        return p;
    }

    // ================================================================ Scan: which windows have cells
    void Scan(long now)
    {
        lastScan = now;
        RaiseOverlay();
        enumList.Clear();
        EnumWindows(enumProc, IntPtr.Zero);
        IntPtr fg = GetForegroundWindow();
        HashSet<IntPtr> seen = new HashSet<IntPtr>();
        int z = 0;
        foreach (IntPtr h in enumList)
        {
            z++;
            Probe p = ProbeWindow(h);
            if (p == null) continue;
            Cell c;
            if (!cells.TryGetValue(h, out c))
            {
                if (p.Iconic) continue;                 // a window first seen minimized has no known size yet; it gets its cell when restored
                c = NewCell(p, now);
                if (c == null) continue;
            }
            else if (!c.Active)
            {
                if (!Wake(c, now)) continue;            // thumbnail could not be registered; stays dormant, tried again next scan
            }
            seen.Add(h);
            c.Z = z;
            c.Fg = (h == fg);
            c.Style = p.Style; c.ExStyle = p.Ex; c.Owner = p.Owner; c.Popup = p.Popup; c.Stray = p.Stray;
            ReadState(c, now);
            c.LocDirty = false;
            if (now - c.TitleAt >= TitleMs) { c.Title = TextOf(h); c.TitleAt = now; c.NameDirty = false; }
            if (!c.IdSettled) Identify(c);
            if (!c.Popup) KeepCured(c);
            if (!c.Popup) Unzoom(c);
        }
        // Cells whose window did not qualify this time.
        foreach (Cell c in new List<Cell>(cells.Values))
        {
            if (seen.Contains(c.Src)) continue;
            if (!IsWindow(c.Src)) { Release(c); continue; }
            if (c.Active) Sleep(c, now);
            else if (now - c.DormantAt >= (c.Popup ? PopupGraceMs : GraceMs)) Release(c);
        }
    }

    Cell NewCell(Probe p, long now)
    {
        IntPtr t;
        if (DwmRegisterThumbnail(Handle, p.H, out t) != 0) return null;
        int sw = p.Frame.R - p.Frame.L, sh = p.Frame.B - p.Frame.T;
        SIZE s;
        if (DwmQueryThumbnailSourceSize(t, out s) == 0 && s.W > 0 && s.H > 0) { sw = s.W; sh = s.H; }
        if (sw <= 0 || sh <= 0) { DwmUnregisterThumbnail(t); return null; }
        Cell c = new Cell();
        c.Src = p.H; c.Thumb = t; c.Order = ++orderCounter; c.Stamp = c.Order; c.Pid = p.Pid; c.BornAt = now;
        c.Exe = ExeOf(p.Pid); Identify(c); c.Cls = p.Cls; c.Title = TextOf(p.H); c.TitleAt = now;
        c.Style = p.Style; c.ExStyle = p.Ex; c.Owner = p.Owner; c.Popup = p.Popup; c.Stray = p.Stray;
        c.Frame = p.Frame; c.Win = p.Frame;
        c.Active = true; c.ThumbDirty = true;
        c.InDone = !c.Popup; c.InAt = now + InsetFirstMs;
        c.SrcW = sw; c.SrcH = sh;
        c.CellW = Math.Min(sw, ovW); c.CellH = Math.Min(sh, ovH);
        cells[p.H] = c;
        if (!c.Popup) ReadCaption(c);
        if (!c.Popup) CutToMonitor(c);
        if (!c.Popup) Cure(c);              // "when it first appears": before it can be covered
        Square(c);
        return c;
    }

    bool Wake(Cell c, long now)
    {
        IntPtr t;
        if (DwmRegisterThumbnail(Handle, c.Src, out t) != 0) return false;
        c.Thumb = t; c.Active = true; c.ThumbDirty = true; c.ThumbApplied = false;
        if (c.ClearWait != 0) { c.ClearWait = 0; c.InTries = 0; c.InAt = now + InsetFirstMs; }   // shown anew, it may have something in it
        if (c.Popup && c.Placed && Collides(c, c.X, c.Y, c.CellW, c.CellH)) c.Placed = false;   // its place was given to another meanwhile: it is placed again
        return true;
    }

    // The window stopped qualifying (hidden, cloaked, filtered) but still exists: keep its place for a grace period.
    void Sleep(Cell c, long now)
    {
        DropPreview(c); Unback(c);
        if (c.Thumb != IntPtr.Zero) { DwmUnregisterThumbnail(c.Thumb); c.Thumb = IntPtr.Zero; }
        c.Active = false; c.DormantAt = now; c.ThumbApplied = false;
    }

    void Release(Cell c)
    {
        DropPreview(c); Unback(c);
        if (c.Thumb != IntPtr.Zero) { DwmUnregisterThumbnail(c.Thumb); c.Thumb = IntPtr.Zero; }
        Uncure(c); Unsquare(c);
        cells.Remove(c.Src);
    }

    void ReleaseAll()
    {
        foreach (Cell c in new List<Cell>(cells.Values)) Release(c);
    }

    // Reads the window's real rectangles, minimized state and picture size.
    void ReadState(Cell c, long now)
    {
        IntPtr h = c.Src;
        c.Iconic = IsIconic(h);
        int cloak = 0; DwmGetWindowAttribute(h, DWMWA_CLOAKED, out cloak, 4);
        c.Cloaked = cloak != 0;
        if (c.Iconic) return;                           // GetWindowRect says -32000 and the thumbnail size means nothing: keep the last values
        RECT w;
        bool read = GetWindowRect(h, out w);
        if (read && c.AwayW > 0)
        {
            // Its size from before the screen changed is on its way back to it (PutSizesBack). Until it has it, the size Windows
            // left it at is not taken, only its place: taken, its host window followed it down and up again.
            if ((w.R - w.L != c.AwayW || w.B - w.T != c.AwayH) && !IsZoomed(h))
            {
                int dx = w.L - c.Win.L, dy = w.T - c.Win.T;
                c.Win.L += dx; c.Win.R += dx; c.Win.T += dy; c.Win.B += dy;
                c.Frame.L += dx; c.Frame.R += dx; c.Frame.T += dy; c.Frame.B += dy;
                return;
            }
            if (!(c.Told && now < sizesGuardUntil)) c.AwayW = c.AwayH = 0;     // kept a while after a scale of Windows' own
        }
        if (read) c.Win = w;
        RECT f;
        if (DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, out f, 16) == 0) c.Frame = f; else c.Frame = c.Win;
        int sw = 0, sh = 0;
        SIZE s;
        if (c.Thumb != IntPtr.Zero && DwmQueryThumbnailSourceSize(c.Thumb, out s) == 0) { sw = s.W; sh = s.H; }
        if (sw <= 0 || sh <= 0) { sw = c.Frame.R - c.Frame.L; sh = c.Frame.B - c.Frame.T; }
        if (sw > 0 && sh > 0 && (sw != c.SrcW || sh != c.SrcH)) OnSrcSize(c, sw, sh, now);
    }

    // The title bar as Windows reports it for this window: its height down from the top of the frame, and the width of the
    // caption buttons at its right end. A window that has no title bar, or reports none, gets 0. Read when the window is
    // first seen and when its size changes, which is when a title bar changes.
    void ReadCaption(Cell c)
    {
        int height = 0, buttons = 0;
        TITLEBARINFO info = new TITLEBARINFO();
        info.cbSize = Marshal.SizeOf(typeof(TITLEBARINFO));
        info.rgstate = new int[6];
        if ((c.Style & WS_CAPTION) == WS_CAPTION && GetTitleBarInfo(c.Src, ref info)
            && (info.rgstate[0] & (STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN)) == 0)
        {
            height = Math.Max(0, info.rcTitleBar.B - c.Frame.T);
            RECT b;
            if (DwmGetWindowAttribute(c.Src, DWMWA_CAPTION_BUTTON_BOUNDS, out b, 16) == 0) buttons = Math.Max(0, b.R - b.L);
            // Store apps (Calculator, Settings) draw their title bar in a frame window that reports no button bounds. Without a width the
            // host's drag strip would cover the buttons, so the width is worked out from the style, as Windows' own buttons are 46 px
            // (at 100%) wide, and a little more is left for the border at the right.
            if (buttons == 0 && (c.Style & WS_SYSMENU) != 0)
            {
                int count = 1 + ((c.Style & (WS_MINIMIZEBOX | WS_MAXIMIZEBOX)) != 0 ? 2 : 0);
                buttons = (count * 46 + 8) * (int)GetDpiForWindow(c.Src) / 96;
            }
        }
        c.CaptionH = height; c.ButtonsW = buttons;
    }
}

}
