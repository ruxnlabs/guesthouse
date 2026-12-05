// Start-up, the form and its message loop, the events that wake it, and the input desktop.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Drawing;
using System.IO;
using System.Text;
using System.Threading;
using System.Windows.Forms;

public partial class AppWindows
{
    // ================================================================ Form plumbing
    protected override CreateParams CreateParams
    {
        get
        {
            CreateParams cp = base.CreateParams;
            cp.ExStyle |= (int)(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOPMOST);
            return cp;
        }
    }
    protected override bool ShowWithoutActivation { get { return true; } }

    AppWindows(string token)
    {
        this.token = token;
        FormBorderStyle = FormBorderStyle.None;
        ShowInTaskbar = false;
        StartPosition = FormStartPosition.Manual;
        BackColor = Color.FromArgb(40, 40, 48);
        SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.OptimizedDoubleBuffer, true);
        enumProc = EnumCollect;
        winEventProc = OnWinEvent;
        FitToScreen();
        work.Tick += OnWorkTick;
        heartbeat.Interval = HeartbeatMs;
        heartbeat.Tick += OnHeartbeat;
        pendingTimer.Interval = PendingStepMs;
        pendingTimer.Tick += OnPendingTick;
    }

    void FitToScreen()
    {
        vx = GetSystemMetrics(SM_XVIRTUALSCREEN); vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        ovW = GetSystemMetrics(SM_CXVIRTUALSCREEN); ovH = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        Bounds = new Rectangle(vx, vy, ovW, ovH);
        FitPackArea();
    }

    // Windows pack inside the work area, so that a click at the bottom of a cell is not a click at the taskbar, which lies above everything.
    void FitPackArea()
    {
        packL = 0; packT = 0; packR = ovW; packB = ovH;
        RECT wa;
        if (SystemParametersInfo(SPI_GETWORKAREA, 0, out wa, 0))
        {
            packL = Math.Max(0, wa.L - vx); packT = Math.Max(0, wa.T - vy);
            packR = Math.Min(ovW, wa.R - vx); packB = Math.Min(ovH, wa.B - vy);
        }
    }

    protected override void OnHandleCreated(EventArgs e)
    {
        base.OnHandleCreated(e);
        // Fully opaque; only here so that WS_EX_LAYERED + WS_EX_TRANSPARENT makes the overlay click-through.
        SetLayeredWindowAttributes(Handle, 0, 255, LWA_ALPHA);
        WTSRegisterSessionNotification(Handle, 0);
        try { File.Delete(QuitFile); } catch { }
        InstallHooks();
        heartbeat.Start();
        scanDue = true; Kick();
        Thread listening = new Thread(Listen);
        listening.IsBackground = true;
        listening.Start();
    }

    protected override void OnFormClosed(FormClosedEventArgs e)
    {
        Shutdown();
        base.OnFormClosed(e);
    }

    // The overlay is its dark all over, but for the white beneath a light popup in a spot of its own (Back).
    protected override void OnPaint(PaintEventArgs e)
    {
        base.OnPaint(e);
        foreach (Cell c in cells.Values)
            if (c.Backed.R > c.Backed.L) e.Graphics.FillRectangle(Brushes.White, c.Backed.L, c.Backed.T, c.Backed.R - c.Backed.L, c.Backed.B - c.Backed.T);
    }

    protected override void WndProc(ref Message m)
    {
        if (m.Msg == WM_DPICHANGED)
        {
            // The overlay keeps covering the screen in physical pixels: Windows' suggested rectangle is not taken.
            if (ScreenAway()) { m.Result = IntPtr.Zero; return; }
            FitToScreen();
            KeepScale(); scaleWatchUntil = Now() + ScaleWatchMs;
            foreach (Cell c in cells.Values) { c.ThumbDirty = true; if (!c.Popup) ReadCaption(c); }
            scanDue = true; Kick();
            m.Result = IntPtr.Zero;
            return;
        }
        if (m.Msg == WM_DISPLAYCHANGE) OnDisplayChange();
        else if (m.Msg == WM_SETTINGCHANGE) OnWorkAreaChange();
        else if (m.Msg == WM_WTSSESSION_CHANGE)
        {
            int what = m.WParam.ToInt32();
            if (what == WTS_SESSION_LOCK) sessionLocked = true;
            else if (what == WTS_SESSION_UNLOCK) sessionLocked = false;
            CheckDesktop();
        }
        base.WndProc(ref m);
    }

    // The screen size changed: the overlay follows, and cells that no longer fit are placed again (the one time cells may jump).
    void OnDisplayChange()
    {
        if (ScreenAway()) return;
        KeepSizes();
        FitToScreen();
        KeepScale(); scaleWatchUntil = Now() + ScaleWatchMs;
        PlaceAgain();
    }

    // The taskbar settles on a new screen after the change of mode, so the work area the windows were packed in just now was
    // the old screen's: a window that did not fit in it stayed an overflow cell over the others on a screen grown for it.
    void OnWorkAreaChange()
    {
        if (ScreenAway()) return;
        KeepSizes();
        int l = packL, t = packT, r = packR, b = packB;
        FitPackArea();
        if (l != packL || t != packT || r != packR || b != packB) PlaceAgain();
    }

    void PlaceAgain()
    {
        foreach (Cell c in cells.Values)
        {
            // A larger screen may have room for an overflow cell, and a window cut to the old screen gets its whole size back.
            c.CellW = Math.Min(c.SrcW > 0 ? c.SrcW - c.InL - c.InR : c.CellW, ovW); c.CellH = Math.Min(c.SrcH > 0 ? c.SrcH - c.InT - c.InB : c.CellH, ovH);
            // Every window is placed again, in order, so the packing is the one the need was worked out for.
            if (!c.Popup) c.Placed = false;
            if (c.Placed && (c.X + c.CellW > packR || c.Y + c.CellH > packB)) c.Placed = false;
            c.ThumbDirty = true;
        }
        scanDue = true; Kick();
    }

    // ================================================================ Events
    void InstallHooks()
    {
        // Narrow ranges only: one wide range would deliver every focus, state and value change in the system.
        uint flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        uint[,] ranges = new uint[,] {
            { EV_FOREGROUND, EV_FOREGROUND }, { EV_MOVESIZESTART, EV_MOVESIZEEND }, { EV_MINIMIZESTART, EV_MINIMIZEEND },
            { EV_DESTROY, EV_HIDE }, { EV_LOCATION, EV_NAME }, { EV_CLOAKED, EV_UNCLOAKED } };
        for (int i = 0; i < ranges.GetLength(0); i++)
        {
            IntPtr hk = SetWinEventHook(ranges[i, 0], ranges[i, 1], IntPtr.Zero, winEventProc, 0, 0, flags);
            if (hk != IntPtr.Zero) hooks.Add(hk);
        }
    }

    // Runs on the UI thread. Cheap on purpose: it only sets flags and arms the timer.
    void OnWinEvent(IntPtr hook, uint evt, IntPtr hwnd, int idObject, int idChild, uint thread, uint time)
    {
        if (shutDown || hwnd == IntPtr.Zero) return;
        if (idObject != 0 || idChild != 0) return;      // caret, cursor, children: the cursor alone fires LOCATIONCHANGE on every move
        Cell c;
        switch (evt)
        {
            case EV_LOCATION:
                if (cells.TryGetValue(hwnd, out c)) { c.LocDirty = true; Kick(); }
                break;
            case EV_MOVESIZESTART:
            case EV_MOVESIZEEND:
                // The end is when a window the user dragged away is put back.
                if (cells.TryGetValue(hwnd, out c)) { c.LocDirty = true; Kick(); }
                break;
            case EV_NAME:
                if (cells.TryGetValue(hwnd, out c))
                {
                    // A title that changes every frame must not wake the pass every frame: wait out TitleMs.
                    c.NameDirty = true;
                    long since = Now() - c.TitleAt;
                    ArmWork(since >= TitleMs ? DebounceMs : (int)(TitleMs - since));
                }
                break;
            case EV_FOREGROUND:
                Kick();                                  // foreground only changes the "focus" flag, found by the next pass
                break;
            case EV_DESTROY:
                if (cells.ContainsKey(hwnd)) { scanDue = true; Kick(); }
                break;
            default:                                     // show, hide, cloak, uncloak, minimize, restore
                if ((evt == EV_HIDE || evt == EV_CLOAKED) && cells.TryGetValue(hwnd, out c) && c.Popup && c.Active) HidePictures(c);
                if (GetAncestor(hwnd, GA_PARENT) == GetDesktopWindow()) { scanDue = true; Kick(); }
                break;
        }
    }

    // Arm the work timer to fire in DebounceMs, unless it already fires sooner.
    void Kick() { ArmWork(DebounceMs); }

    void ArmWork(int ms)
    {
        if (shutDown) return;
        if (ms < 1) ms = 1;
        long due = Now() + ms;
        if (work.Enabled && workDue <= due) return;
        work.Stop();
        work.Interval = ms;
        workDue = due;
        work.Start();
    }

    void OnWorkTick(object sender, EventArgs e)
    {
        work.Stop();
        try { Work(); }
        catch { }
    }

    // Only a slow safety net. Hooks can miss windows of higher integrity and windows that change without an event.
    void OnHeartbeat(object sender, EventArgs e)
    {
        try
        {
            long now = Now();
            if (File.Exists(QuitFile)) quitting = true;
            if (quitting) { Close(); return; }
            CheckDesktop();
            if (now - lastTop >= 1000) { lastTop = now; RaiseOverlay(); }
            if (now - lastScan >= ScanMs) scanDue = true;
            foreach (Cell c in cells.Values) if (!c.Active) { scanDue = true; break; }   // lets dormant cells expire
            if (scanDue) Kick();
        }
        catch { }
    }

    void RaiseOverlay()
    {
        // Menus and tips are topmost too; putting the overlay back on top keeps real windows out of the picture.
        SetWindowPos(Handle, new IntPtr(-1), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }

    // ================================================================ The input desktop
    // While the secure desktop (UAC) or the lock screen has the input, no window of this session can be seen or moved.
    void CheckDesktop()
    {
        string kind = "normal";
        IntPtr d = OpenInputDesktop(0, false, DESKTOP_READOBJECTS);
        if (d == IntPtr.Zero) kind = sessionLocked ? "locked" : "secure";
        else
        {
            StringBuilder name = new StringBuilder(256);
            int needed;
            if (GetUserObjectInformation(d, UOI_NAME, name, name.Capacity * 2, out needed) && !string.Equals(name.ToString(), "Default", StringComparison.OrdinalIgnoreCase))
                kind = sessionLocked ? "locked" : "secure";
            CloseDesktop(d);
        }
        // The lock screen itself (LockApp) runs on the user's own desktop, which stays the input desktop until a key is
        // pressed: the session's lock is what says it, not the desktop's name.
        if (sessionLocked) kind = "locked";
        if (kind == desktopKind) return;
        desktopKind = kind;
        Link link = Current();
        if (link != null) link.Send(DesktopLine());
        if (kind == "normal") { scanDue = true; Kick(); }
    }

    string DesktopLine() { return "{\"t\":\"desktop\",\"kind\":\"" + desktopKind + "\"}"; }

    // Runs until the form closes, which the stop script asks for with the quit file.
    public static void Run(string token)
    {
        SetProcessDpiAwarenessContext(new IntPtr(-4));      // per-monitor v2, before any window exists
        Application.EnableVisualStyles();
        Application.Run(new AppWindows(token));
    }
}

}
