// The monitor the windows are on, and Windows' scale and the screen they need.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Collections.Generic;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Text;

public partial class AppWindows
{
    // ================================================================ The monitor the windows are on
    // A size the display driver does not list yet makes it take its monitor away and bring it back with the new list. For that
    // moment (about a quarter of a second, measured) Windows shows on another monitor, QEMU's own display, at its mode and its
    // scale, then comes back at the old size and then at the new one. Taken as real, that moment re-placed and re-measured every
    // window at another size and scale, and the host closed and opened its windows. So while Windows shows on a monitor that is
    // not the one the windows are laid out on, the helper holds: no layout goes out, nothing is placed, parked or un-maximized,
    // and no scale is set. When the monitor comes back, every window is placed again on it. One that does not come back within
    // AwayMostMs was really replaced, and the windows go to the new one.
    const long AwayMostMs = 3000;
    string screenMonitor;                       // the monitor the windows are laid out on, as DisplayConfig names its path
    long awaySince = -1;                        // since when Windows shows on another; -1 while it shows on that one
    string takenShape;                          // a disagreeing screen taken as it is after AwayMostMs (ScreenAway)

    // The active path's adapter and target, which name the monitor for as long as Windows has it.
    static string MonitorKey(DcPath path) { return path.T.Adapter.High + ":" + path.T.Adapter.Low + ":" + path.T.Id; }

    // Whether Windows shows on another monitor than the windows' own right now. Looks at Windows each time it is asked.
    bool ScreenAway()
    {
        DcPath path;
        int sourceW, sourceH;
        if (!FirstPath(out path, out sourceW, out sourceH))
        {
            if (awaySince < 0) { awaySince = Now(); NoteSizes(); }     // no monitor at all: the same moment, as far as the windows go
            return Now() - awaySince < AwayMostMs;
        }
        string key = MonitorKey(path);
        if (screenMonitor == null) screenMonitor = key;
        long now = Now();
        // Back on its own monitor, Windows has the mode a moment before the screen's metrics say it (inferred from a layout at the
        // other monitor's 1920x1080 that went out with the path ours again): until both agree, it is still away. The moment can be
        // so short that this is the first look that sees it.
        int screenW = GetSystemMetrics(SM_CXSCREEN), screenH = GetSystemMetrics(SM_CYSCREEN);   // the main monitor's
        bool settled = sourceW <= 0 || sourceH <= 0 || (sourceW == screenW && sourceH == screenH);
        // The work area follows last: it was still the other monitor's 1920x1020 with the screen back at 6216x1300, and every window
        // packed into it hid the others (inferred from host windows closed at each change of mode). The taskbar takes one edge, so
        // a work area that is the screen's in neither direction is not this screen's yet.
        RECT wa;
        if (!SystemParametersInfo(SPI_GETWORKAREA, 0, out wa, 0)) wa = new RECT();
        if (settled && wa.R > wa.L && wa.R - wa.L != screenW && wa.B - wa.T != screenH) settled = false;
        // A screen that never agrees by these rules (bars on two edges, say) is taken as it is once it has stood AwayMostMs, and not
        // held again while it stays so.
        string shape = sourceW + "x" + sourceH + " " + screenW + "x" + screenH + " " + wa.L + "," + wa.T + "," + wa.R + "," + wa.B;
        if (!settled && key == screenMonitor && shape == takenShape) settled = true;
        if (key == screenMonitor && settled)
        {
            if (awaySince >= 0) { awaySince = -1; Back(); }
            return false;
        }
        if (awaySince < 0) { awaySince = now; NoteSizes(); }
        // The other monitor keeps a scale of its own, and every window was made to follow it there and back (measured: 125 % on
        // QEMU's display, Paint smaller and a dialog larger after each change of mode). Given the windows' scale, which Windows
        // keeps for that monitor too, the next moment there changes no window. DisplayConfig cannot set a monitor that is not shown.
        if (key != screenMonitor && wantedPercent > 0 && PercentNow() != wantedPercent)
        {
            SetScale(wantedPercent);
        }
        if (now - awaySince < AwayMostMs) return true;
        if (key == screenMonitor) takenShape = shape;
        screenMonitor = key;                    // it stayed: this is the windows' monitor now
        awaySince = -1;
        Back();
        return false;
    }

    // Windows fits every window into the other monitor for that moment and puts them back about, not exactly: Word came back 1 px
    // taller than the work area and became an overflow cell that hid the others, until the screen grew for it (measured). So
    // the size each window had before is noted, and given back to a window Windows left at another size. Parking does the place.
    // One still owed its size from the change before keeps that one: two changes can follow each other within half a second.
    //
    // A size belongs to the scale Windows was at: at another scale every program gives its window another size, and that one
    // is the window's own. The size from before a change of scale, given back, left every window a fifth larger than it had
    // been (measured: a helper that started with Windows at 150 % and was asked for 125 %; Notepad stayed 1906x1069 for 1586x893).
    // So a size is given back only at the scale it was read at. At the scale the host asked for it is dropped; at one Windows
    // took by itself for a moment (Work) it waits for the scale to be back, SizesWaitMs at most.
    //
    // A scale Windows took by itself and was put back from (KeepScale) reaches each program twice, there and back, when the
    // program next looks, and a window can take only the way back: a dialog the host had just heard of had its size, then
    // 150/175 of it (measured: 1755x909 to 1506x779 as the screen grew to 2880 wide; its host window closed and opened). So
    // for SizesGuardMs after such a scale is put back, a window the host knows keeps its size noted though it has it, and is
    // given it again whenever it is found at another.
    int readPercent;                            // Windows' scale when the windows' sizes were last read (Work)
    long sizesWaitSince = -1;                   // since when a size waits for its scale
    const long SizesWaitMs = 3000, SizesGuardMs = 1500;
    long sizesGuardUntil;                       // until when a noted size is kept after a scale of Windows' own

    void NoteSizes()
    {
        foreach (Cell c in cells.Values)
        {
            if (c.AwayW > 0 || c.Popup || !c.Active || c.Iconic || IsZoomed(c.Src)) continue;
            c.AwayW = c.Win.R - c.Win.L; c.AwayH = c.Win.B - c.Win.T; c.AwayUntil = long.MaxValue;
            c.AwayPercent = readPercent;
        }
    }

    // The size is given back without waiting for the window, which takes it when its program next looks (350 ms later, measured
    // with Notepad). Until it has it, or PutBackMs is over, the size Windows left it at is not taken as its own (ReadState).
    const long PutBackMs = 1500;
    const int PutBackStepMs = 100;

    void PutSizesBack()
    {
        long now = Now();
        int percent = PercentNow();
        bool waits = false, guard = now < sizesGuardUntil;
        foreach (Cell c in cells.Values)
        {
            if (c.AwayW <= 0) continue;
            if (c.AwayPercent != 0 && c.AwayPercent != percent)
            {
                bool settled = percent == wantedPercent || wantedPercent == 0 || (sizesWaitSince >= 0 && now - sizesWaitSince >= SizesWaitMs);
                if (settled) c.AwayW = c.AwayH = 0; else waits = true;
                continue;
            }
            RECT w;
            bool owed = !c.Popup && IsWindow(c.Src) && !IsIconic(c.Src) && !IsZoomed(c.Src) && !IsHungAppWindow(c.Src)
                && GetWindowRect(c.Src, out w) && (w.R - w.L != c.AwayW || w.B - w.T != c.AwayH);
            if (!owed) { if (guard && c.Told) c.AwayUntil = sizesGuardUntil; else c.AwayW = c.AwayH = 0; continue; }
            SetWindowPos(c.Src, IntPtr.Zero, 0, 0, c.AwayW, c.AwayH, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
            c.AwayUntil = now + PutBackMs;
        }
        if (!waits) sizesWaitSince = -1; else if (sizesWaitSince < 0) sizesWaitSince = now;
    }

    // Windows sizes windows at a change of mode on their own monitor as well, with no moment on another. One that reaches
    // past the new screen is cut to the work area less a pixel on each side, and a window as wide as the host's monitor
    // always does, by its invisible borders (measured: 2560x1440 was 2548x1433 after a second program closed and the screen
    // shrank; other times it was given a size it had had before). Windows has done so before WM_DISPLAYCHANGE is here, and
    // a pass can run before the message (16 ms before, measured). So whoever first sees a screen of another size, the
    // message or a pass, gives the sizes last read back, before any is read again. The work area counts as the screen
    // here: it is what Windows fits the windows into, and the taskbar can settle after the change of mode.
    int seenW, seenH;                           // the screen's size and its work area when the windows' sizes were last looked after
    RECT seenWork;

    void KeepSizes()
    {
        bool first = seenW == 0;
        if (!NewScreen() || first) return;
        NoteSizes();
        PutSizesBack();
    }

    // Whether the screen or its work area is another than at the last call.
    bool NewScreen()
    {
        int w = GetSystemMetrics(SM_CXSCREEN), h = GetSystemMetrics(SM_CYSCREEN);
        RECT wa;
        if (!SystemParametersInfo(SPI_GETWORKAREA, 0, out wa, 0)) wa = seenWork;
        if (w == seenW && h == seenH && wa.L == seenWork.L && wa.T == seenWork.T && wa.R == seenWork.R && wa.B == seenWork.B) return false;
        seenW = w; seenH = h; seenWork = wa;
        return true;
    }

    // Windows shows on the windows' monitor again, at whatever it is now: the overlay, the scale and every cell follow it.
    // Windows moved windows onto the other monitor meanwhile; parking puts each back under its cell.
    void Back()
    {
        NewScreen();
        PutSizesBack();
        FitToScreen();
        KeepScale(); scaleWatchUntil = Now() + ScaleWatchMs;
        // Windows can maximize again a window that opened maximized when the monitor comes back (measured: Paint 7468x1309 at -1,-8
        // right after one). That is not the window insisting, so it does not count towards giving up (Unzoom).
        foreach (Cell c in cells.Values) { c.ParkTries = 0; c.ParkAfter = 0; c.UnzoomTries = 0; if (!c.Popup) ReadCaption(c); }
        PlaceAgain();
    }

    // What the helper changed in Windows, undone as far as it can be: each window it moved that is still there and is neither minimized
    // nor maximized goes back to where it was, and the scale goes back to the one before the host first asked for another.
    void PutBack()
    {
        foreach (Cell c in cells.Values)
        {
            try
            {
                IntPtr h = c.Src;
                if (c.HeldZoomed && IsZoomed(h) && !IsHungAppWindow(h)) { ShowWindowAsync(h, SW_RESTORE); ShowWindowAsync(h, SW_MAXIMIZE); continue; }
                if (c.Popup || !IsWindow(h) || IsIconic(h) || IsZoomed(h) || IsHungAppWindow(h)) continue;
                if (c.WasZoomed) { ShowWindowAsync(h, SW_MAXIMIZE); continue; }
                if (!c.HasOrig) continue;
                SetWindowPos(h, IntPtr.Zero, c.OrigL, c.OrigT, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
            }
            catch { }
        }
        try
        {
            wantedPercent = 0;
            if (originalPercent > 0 && PercentNow() != originalPercent) SetScale(originalPercent);
            PutStepsBack();
        }
        catch { }
    }

    void Shutdown()
    {
        if (shutDown) return;
        shutDown = true;
        work.Stop(); heartbeat.Stop(); pendingTimer.Stop();
        foreach (IntPtr hk in hooks) UnhookWinEvent(hk);
        hooks.Clear();
        WTSUnRegisterSessionNotification(Handle);
        PutBack();                              // the windows to where they were, and Windows' scale to what it was
        ReleaseAll();                           // unregisters thumbnails and undoes the layered cure
        Link link;
        lock (linkGate) { link = current; current = null; }
        if (link != null) link.Close();
    }

    static long Now() { return Clock.ElapsedMilliseconds; }

    // ================================================================ Windows' scale and the screen the windows need
    // Windows has one scale for its one monitor. The host asks for a step ("scale"), and the helper sets it live with the undocumented
    // DisplayConfigSetDeviceInfo type -4 (what Settings uses; no rights needed), which takes the step relative to the step Windows
    // recommends for the monitor. The recommended step changes with the resolution, so the helper works in percentages and sets the
    // percentage again after a change of mode. Only Windows' steps can be set live: a custom percentage takes a sign-out.
    [StructLayout(LayoutKind.Sequential)] struct LUID { public uint Low; public int High; }
    [StructLayout(LayoutKind.Sequential)] struct DcHeader { public int Type; public int Size; public LUID Adapter; public uint Id; }
    [StructLayout(LayoutKind.Sequential)] struct DcDpiGet { public DcHeader H; public int Min, Cur, Max; }
    [StructLayout(LayoutKind.Sequential)] struct DcDpiSet { public DcHeader H; public int Rel; }
    [StructLayout(LayoutKind.Sequential)] struct DcPathSource { public LUID Adapter; public uint Id, ModeIdx, Flags; }
    [StructLayout(LayoutKind.Sequential)] struct DcPathTarget { public LUID Adapter; public uint Id, ModeIdx; public int Tech, Rot, Scaling; public uint RateN, RateD; public int Order, Avail; public uint Flags; }
    [StructLayout(LayoutKind.Sequential)] struct DcPath { public DcPathSource S; public DcPathTarget T; public uint Flags; }
    [StructLayout(LayoutKind.Sequential)] struct DcMode { public int Type; public uint Id; public LUID Adapter; [MarshalAs(UnmanagedType.ByValArray, SizeConst = 48)] public byte[] Data; }
    [DllImport("user32.dll")] static extern int GetDisplayConfigBufferSizes(uint flags, out uint paths, out uint modes);
    [DllImport("user32.dll")] static extern int QueryDisplayConfig(uint flags, ref uint np, [Out] DcPath[] p, ref uint nm, [Out] DcMode[] m, IntPtr topology);
    [DllImport("user32.dll")] static extern int DisplayConfigGetDeviceInfo(ref DcDpiGet g);
    [DllImport("user32.dll")] static extern int DisplayConfigSetDeviceInfo(ref DcDpiSet s);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr h);
    [DllImport("user32.dll")] static extern IntPtr MonitorFromWindow(IntPtr h, uint flags);
    [DllImport("shcore.dll")] static extern int GetDpiForMonitor(IntPtr monitor, int type, out uint x, out uint y);
    const int DC_MODE_SOURCE = 1, QDC_ONLY_ACTIVE_PATHS = 2, DC_GET_DPI_SCALE = -3, DC_SET_DPI_SCALE = -4, WM_DPICHANGED = 0x02E0;
    static readonly int[] DpiSteps = { 100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500 };

    int originalPercent;                        // the scale before the host first asked for another, put back when the helper ends
    // Each monitor's relative step before the helper first set one (SetScale), written back when the helper ends. One that
    // is not shown then (QEMU's display, set while it stood in) cannot be: DisplayConfig takes only a shown monitor.
    readonly Dictionary<string, int> originalSteps = new Dictionary<string, int>();
    bool scaleTaken;                            // wantedPercent was taken from Windows, or from the host before that
    int wantedPercent;                          // the step the host asked for last, else the one Windows had when the helper
                                                // started: set again after a change of mode
    int floorW, floorH, ceilW, ceilH;           // from the host's "screen": the smallest and largest screen it wants
    volatile bool hostMaximizes;                   // from the host's "can": it maximizes its own window when one is maximized here (Unzoom)
    string lastDisplay = "";

    // The active path of the windows' monitor when Windows shows on it, else the first active path.
    bool FirstPath(out DcPath path)
    {
        int w, h;
        return FirstPath(out path, out w, out h);
    }

    // The same, with the size of its source mode (0 when DisplayConfig does not say).
    bool FirstPath(out DcPath path, out int sourceW, out int sourceH)
    {
        path = new DcPath(); sourceW = sourceH = 0;
        uint np, nm;
        if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, out np, out nm) != 0 || np == 0) return false;
        DcPath[] paths = new DcPath[np]; DcMode[] modes = new DcMode[nm];
        if (QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, ref np, paths, ref nm, modes, IntPtr.Zero) != 0 || np == 0) return false;
        path = paths[0];
        for (int i = 0; i < np; i++) if (MonitorKey(paths[i]) == screenMonitor) { path = paths[i]; break; }
        uint m = path.S.ModeIdx;
        if (m < nm && modes[m].Type == DC_MODE_SOURCE && modes[m].Data != null)
        {
            sourceW = BitConverter.ToInt32(modes[m].Data, 0); sourceH = BitConverter.ToInt32(modes[m].Data, 4);
        }
        return true;
    }

    // Windows' percentage now, from the monitor (the helper is per-monitor aware). GetDpiForSystem keeps the one of sign-in, and the
    // overlay's own DPI follows a change only once its WM_DPICHANGED has come.
    int PercentNow()
    {
        uint x, y;
        if (GetDpiForMonitor(MonitorFromWindow(Handle, 1), 0, out x, out y) != 0) x = GetDpiForWindow(Handle);
        return (int)Math.Round(x * 100.0 / 96.0);
    }

    // The steps Windows offers now, from the smallest; empty when DisplayConfig does not say.
    List<int> OfferedSteps(out int recommendedIndex)
    {
        List<int> offered = new List<int>();
        recommendedIndex = -1;
        DcPath path;
        if (!FirstPath(out path)) return offered;
        DcDpiGet g = new DcDpiGet();
        g.H.Type = DC_GET_DPI_SCALE; g.H.Size = Marshal.SizeOf(typeof(DcDpiGet)); g.H.Adapter = path.S.Adapter; g.H.Id = path.S.Id;
        if (DisplayConfigGetDeviceInfo(ref g) != 0) return offered;
        // The steps count from the one Windows recommends, and the smallest it offers is always 100 %, so the recommended one is
        // as many steps above 100 % as the smallest lies below it. Cur is no base: Windows keeps the step it was last set to and
        // clamps it (measured: cur -3 with min 0, at 100 %), so "the percentage now minus cur" offered 175 % and up at 100 %.
        recommendedIndex = -g.Min;
        if (recommendedIndex < 0 || recommendedIndex >= DpiSteps.Length) { recommendedIndex = -1; return offered; }
        for (int rel = g.Min; rel <= g.Max; rel++)
        {
            int i = recommendedIndex + rel;
            if (i >= 0 && i < DpiSteps.Length) offered.Add(DpiSteps[i]);
        }
        return offered;
    }

    // Sets Windows' scale to a step it offers. Null when it took it, else why not.
    string SetScale(int percent)
    {
        int recommended;
        List<int> offered = OfferedSteps(out recommended);
        if (!offered.Contains(percent)) return "Windows does not offer " + percent + " % at this resolution (it offers " + string.Join(",", offered) + ")";
        if (PercentNow() == percent && percent != DpiSteps[0]) return null;   // the smallest is written again as the lowest step
        DcPath path;
        if (!FirstPath(out path)) return "no display path";
        DcDpiSet set = new DcDpiSet();
        set.H.Type = DC_SET_DPI_SCALE; set.H.Size = Marshal.SizeOf(typeof(DcDpiSet)); set.H.Adapter = path.S.Adapter; set.H.Id = path.S.Id;
        set.Rel = Array.IndexOf(DpiSteps, percent) - recommended;
        // Windows keeps the step relative to the one it recommends, which grows with the resolution: 100 % kept as "two below" became
        // 150 % on a wider screen, by itself, and every window was scaled up and back (measured, 6128x1300). It takes a step below the
        // smallest it offers and shows the smallest (measured: cur -10 with min -4, at 100 %), so the smallest is kept as the lowest
        // step there is, which stays 100 % at every resolution.
        if (percent == DpiSteps[0]) set.Rel = -(DpiSteps.Length - 1);
        string key = MonitorKey(path);
        if (!originalSteps.ContainsKey(key))
        {
            DcDpiGet g = new DcDpiGet();
            g.H.Type = DC_GET_DPI_SCALE; g.H.Size = Marshal.SizeOf(typeof(DcDpiGet)); g.H.Adapter = path.S.Adapter; g.H.Id = path.S.Id;
            if (DisplayConfigGetDeviceInfo(ref g) == 0) originalSteps[key] = g.Cur;
        }
        int result = DisplayConfigSetDeviceInfo(ref set);
        return result == 0 ? null : "Windows refused the scale, error " + result;
    }

    // Writes back each shown monitor's relative step from before the helper set one.
    void PutStepsBack()
    {
        uint np, nm;
        if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, out np, out nm) != 0 || np == 0) return;
        DcPath[] paths = new DcPath[np]; DcMode[] modes = new DcMode[nm];
        if (QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, ref np, paths, ref nm, modes, IntPtr.Zero) != 0) return;
        for (int i = 0; i < np; i++)
        {
            int rel;
            if (!originalSteps.TryGetValue(MonitorKey(paths[i]), out rel)) continue;
            DcDpiSet set = new DcDpiSet();
            set.H.Type = DC_SET_DPI_SCALE; set.H.Size = Marshal.SizeOf(typeof(DcDpiSet)); set.H.Adapter = paths[i].S.Adapter; set.H.Id = paths[i].S.Id;
            set.Rel = rel;
            DisplayConfigSetDeviceInfo(ref set);
        }
    }

    // Whether boxes of these sizes, in this order, all find a spot in a pack area of w x h, by the same rule as TrySpot: the first
    // spot, top to bottom and left to right, among the corners next to boxes already placed.
    static bool PacksInto(List<int[]> sizes, int w, int h)
    {
        List<int[]> placed = new List<int[]>();
        foreach (int[] size in sizes)
        {
            List<int> xs = new List<int>(); List<int> ys = new List<int>();
            xs.Add(0); ys.Add(0);
            foreach (int[] b in placed) { xs.Add(b[0] + b[2] + CellGap); ys.Add(b[1] + b[3] + CellGap); }
            xs.Sort(); ys.Sort();
            bool found = false;
            foreach (int y in ys)
            {
                if (y + size[1] > h) break;
                foreach (int x in xs)
                {
                    if (x + size[0] > w) break;
                    bool hit = false;
                    foreach (int[] b in placed) if (Hit(x, y, size[0] + CellGap, size[1] + CellGap, b[0], b[1], b[2] + CellGap, b[3] + CellGap)) { hit = true; break; }
                    if (!hit) { placed.Add(new int[] { x, y, size[0], size[1] }); found = true; break; }
                }
                if (found) break;
            }
            if (!found) return false;
        }
        return true;
    }

    // The smallest screen, within the host's floor and ceiling, that holds every window at its own size with none overflowing,
    // packed as the helper packs them after a change of mode (every cell placed again, in order). The height is the floor's, or
    // the tallest window's; the width grows from the floor in steps of 16 until all fit. Null until the host has said its floor.
    // The taskbar's strip is on top of that, so that the room left for windows is a monitor's worth: a window the host sized
    // to its monitor (maximized there, or tiled) then fits as it is. With the taskbar inside the floor, a window as tall as
    // the monitor cost a new screen 48 px taller and one back after (measured with a tile), and Windows gives a window back
    // about its size after a new screen, not exactly.
    string NeedJson()
    {
        int w, h;
        return Need(out w, out h) ? "{\"w\":" + I(w) + ",\"h\":" + I(h) + "}" : null;
    }

    bool Need(out int w, out int h)
    {
        w = h = 0;
        if (floorW <= 0 || floorH <= 0) return false;
        int taskbarH = Math.Max(0, ovH - (packB - packT)), taskbarW = Math.Max(0, ovW - (packR - packL));
        List<Cell> order = new List<Cell>();
        foreach (Cell c in cells.Values)
        {
            if (!c.Active || c.Popup || c.Iconic) continue;
            // A maximized window, and one that follows the screen's size, takes the screen it is given, and the floor is a
            // monitor's worth: counting it would make the screen grow to the ceiling and stay there.
            if ((IsZoomed(c.Src) && !c.HeldZoomed) || FollowsScreen(c, Now())) continue;
            if (c.SrcW - c.InL - c.InR <= 0 || c.SrcH - c.InT - c.InB <= 0) continue;
            order.Add(c);
        }
        order.Sort(delegate(Cell a, Cell b) { return a.Order.CompareTo(b.Order); });
        List<int[]> sizes = new List<int[]>();
        int tallest = 0, widest = 0;
        foreach (Cell c in order)
        {
            int cw = c.SrcW - c.InL - c.InR, ch = c.SrcH - c.InT - c.InB;
            sizes.Add(new int[] { cw, ch });
            tallest = Math.Max(tallest, ch); widest = Math.Max(widest, cw);
        }
        int maxW = ceilW > 0 ? ceilW : 7680, maxH = ceilH > 0 ? ceilH : 4320;
        int needH = Math.Min(Math.Max(floorH, tallest) + taskbarH, maxH);
        int needW = Math.Min(Math.Max(floorW, widest) + taskbarW, maxW);
        while (needW < maxW && !PacksInto(sizes, needW - taskbarW, needH - taskbarH)) needW = Math.Min(maxW, needW + 16);
        // Even sizes, rounded up: rounded down, a window of an odd height one short of the screen got a screen 1 px short of it,
        // and stayed an overflow cell over the others with the need already met (measured: Word 1261 high, 6128x1308).
        w = (needW + 1) & ~1; h = (needH + 1) & ~1;
        return true;
    }

    const long FollowWatchMs = 10000;           // a new screen is there within 2 s of the need, and a window that follows it soon after

    // Whether a window is as large as the screen because it follows the screen, as a game in borderless full screen does, and
    // not because it was sized so. The host sizes a window to its monitor when it is maximized there with no panel in the way,
    // and in a guest whose taskbar hides itself that is the whole screen. Such a window has a title bar and keeps its size.
    // Left out of the need, the need is met without it and the next program never gets room beside it (measured before the
    // taskbar's strip was added to the need: a program started then was never seen). Counted, the screen grows to hold the
    // next window beside it. One with a title bar that covers the screen again after the screen grew has followed it after
    // all, and is left out from then on (measured with a test window: one step up, one back, then still).
    // A window that sets its own bounds to the screen's has a frame narrower than the screen by its unseen borders, and
    // follows the screen as much as one whose frame covers it (measured with a test window: 42 px taller every 1.5 s, on and on).
    bool FollowsScreen(Cell c, long now)
    {
        int w = GetSystemMetrics(SM_CXSCREEN), h = GetSystemMetrics(SM_CYSCREEN);
        // By its outer rectangle, which is what such a window sets: its picture is narrower than that by the unseen borders, so
        // by its picture it was never as large as the screen, and the screen grew to the largest there is (measured).
        bool covers = CoversScreen(c);
        if (!covers && (c.Win.R - c.Win.L < w || c.Win.B - c.Win.T < h)) return false;
        if (c.Follows || (covers && (c.Style & WS_CAPTION) != WS_CAPTION)) return true;
        if (c.CoverW == 0 || now - c.CoverAt > FollowWatchMs) { c.CoverW = w; c.CoverH = h; c.CoverAt = now; }
        else if (w > c.CoverW || h > c.CoverH) c.Follows = true;
        return c.Follows;
    }

    string DisplayLine()
    {
        int recommended;
        List<int> offered = OfferedSteps(out recommended);
        StringBuilder sb = new StringBuilder("{\"t\":\"display\",\"scale\":" + I(PercentNow()) + ",\"steps\":[");
        for (int i = 0; i < offered.Count; i++) { if (i > 0) sb.Append(','); sb.Append(I(offered[i])); }
        sb.Append(']');
        // While a scale settles the windows are not at the sizes they will have, and the screen they need is not said: said
        // as a link came up with Windows at 150 %, it was the largest there is, and the host set it (measured).
        string need = Now() < holdUntil ? null : NeedJson();
        if (need != null) sb.Append(",\"need\":").Append(need);
        return sb.Append('}').ToString();
    }

    // Sends the display line when anything in it changed, after each layout.
    void DisplayStep(bool always)
    {
        KeepScale();                                   // a scale Windows took by itself is not said (KeepScale)
        if (!always && Now() < holdUntil) return;      // a scale is settling: the host hears of it with the windows (Held)
        string line = DisplayLine();
        if (line == lastDisplay && !always) return;
        lastDisplay = line;
        Link link = Current();
        if (link != null && link.Greeted) link.Send(line);
    }

    // A change of mode can change the step Windows recommends, and with it the percentage a relative step means. Windows may
    // apply that after WM_DISPLAYCHANGE, so this runs at WM_DPICHANGED too; the host's own asks set wantedPercent first.
    // It runs before anything is said to the host as well (Held, DisplayStep): Windows can be at its own scale in the middle
    // of a pass, before either message has come. Told of 150 % for that moment, the host asked a maximized window to be
    // 2304x1296 on a screen 1140 high, and the window closed and opened again (measured: a second program started beside it).
    // A step Windows does not offer, or has not taken after ScaleWatchMs, is left: the host hears what Windows has and asks anew.
    long strayedAt = -1;                        // since when Windows has been at a scale nobody asked for
    void KeepScale()
    {
        if (wantedPercent <= 0 || PercentNow() == wantedPercent) { strayedAt = -1; return; }
        long now = Now();
        if (strayedAt < 0) strayedAt = now;
        if (now - strayedAt > ScaleWatchMs || SetScale(wantedPercent) != null) return;
        Hold(now + ScaleSettleMs);              // the host is not told of the moment between (Held)
        if (readPercent == wantedPercent) NoteSizes();      // as last read at the scale that is back (PutSizesBack)
        sizesGuardUntil = now + ScaleSettleMs + SizesGuardMs;
    }

    void OnScaleRequest(Link link, long n, Dictionary<string, object> r)
    {
        int percent = (int)Num(r, "percent", 0);
        if (ScreenAway()) { Answer(link, n, false, "Windows shows on another monitor for a moment"); return; }
        if (originalPercent == 0) originalPercent = PercentNow();
        // Wanted first: Windows may send WM_DPICHANGED while the scale is set, and KeepScale there would set the old one back.
        int before = wantedPercent, had = PercentNow();
        wantedPercent = percent;
        string why = SetScale(percent);
        if (why != null) wantedPercent = before;
        Answer(link, n, why == null, why);
        scanDue = true; Kick();
        long now = Now();
        // Every program lays itself out at a new scale: the host hears of the scale and of the windows together, once they
        // have (Held). A host that asks for the scale Windows has is waited for no longer.
        // At a larger scale the windows need a larger screen, and until it is there one of them has no place: told of that
        // moment, the host closed its window and opened it again two seconds later (measured, 125 to 150 % with two windows).
        // So the host hears of the windows once the screen has grown for them, as at its link's start.
        if (why == null && PercentNow() != had) { greeting = true; greetAt = now; Hold(now + ScaleSettleMs); return; }
        if (greeting && holdUntil > now) holdUntil = now;
        DisplayStep(true);
    }

    void OnScreenRequest(Link link, long n, Dictionary<string, object> r)
    {
        Dictionary<string, object> floor = r.ContainsKey("floor") ? r["floor"] as Dictionary<string, object> : null;
        Dictionary<string, object> ceiling = r.ContainsKey("ceiling") ? r["ceiling"] as Dictionary<string, object> : null;
        if (floor == null) { Answer(link, n, false, "screen needs a floor"); return; }
        floorW = (int)Num(floor, "w", 0); floorH = (int)Num(floor, "h", 0);
        ceilW = ceiling != null ? (int)Num(ceiling, "w", 0) : 0; ceilH = ceiling != null ? (int)Num(ceiling, "h", 0) : 0;
        Answer(link, n, true, null);
        if (!ScreenAway()) DisplayStep(true);   // else the next pass after the monitor is back says it
    }
}

}
