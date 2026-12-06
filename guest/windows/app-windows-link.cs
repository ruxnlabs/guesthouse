// Messages to the host, its connection, and the requests it sends.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading;
using System.Windows.Forms;

public partial class AppWindows
{
    // ================================================================ Messages to the host
    static string I(int v) { return v.ToString(CultureInfo.InvariantCulture); }
    static string L(long v) { return v.ToString(CultureInfo.InvariantCulture); }
    static string B(bool v) { return v ? "true" : "false"; }

    static void Js(StringBuilder sb, string s)
    {
        sb.Append('"');
        foreach (char ch in s)
        {
            switch (ch)
            {
                case '"': sb.Append("\\\""); break;
                case '\\': sb.Append("\\\\"); break;
                case '\n': sb.Append("\\n"); break;
                case '\r': sb.Append("\\r"); break;
                case '\t': sb.Append("\\t"); break;
                default:
                    if (ch < 0x20) sb.Append("\\u").Append(((int)ch).ToString("x4", CultureInfo.InvariantCulture));
                    else sb.Append(ch);
                    break;
            }
        }
        sb.Append('"');
    }

    static void Rc(StringBuilder sb, string name, int x, int y, int w, int h)
    {
        sb.Append(",\"").Append(name).Append("\":{\"x\":").Append(I(x)).Append(",\"y\":").Append(I(y))
          .Append(",\"w\":").Append(I(w)).Append(",\"h\":").Append(I(h)).Append('}');
    }

    // A window with no place yet (one that waits for the screen to grow, see Waiting) has no picture: the host shows it as covered.
    static string StateOf(Cell c) { return c.Iconic ? "minimized" : (c.Hidden || (!c.Popup && !c.Placed) ? "covered" : "shown"); }

    void AppendCell(StringBuilder sb, Cell c)
    {
        sb.Append("{\"id\":\"").Append(L(c.Src.ToInt64())).Append('"');
        sb.Append(",\"pid\":").Append(L(c.Pid));
        sb.Append(",\"exe\":"); Js(sb, c.Exe);
        sb.Append(",\"app\":"); Js(sb, c.App);
        sb.Append(",\"name\":"); Js(sb, c.Name);
        sb.Append(",\"cls\":"); Js(sb, c.Cls);
        sb.Append(",\"title\":"); Js(sb, c.Title);
        // cell: screen coordinates of the picture's top-left; w,h = size shown, 0 when not placed
        int w = c.Placed ? Math.Min(c.CellW, c.SrcW - c.InL - c.InR) : 0, h = c.Placed ? Math.Min(c.CellH, c.SrcH - c.InT - c.InB) : 0;
        Rc(sb, "cell", c.Placed ? vx + c.X : 0, c.Placed ? vy + c.Y : 0, w, h);
        Rc(sb, "frame", c.Frame.L + c.InL, c.Frame.T + c.InT, c.Frame.R - c.Frame.L - c.InL - c.InR, c.Frame.B - c.Frame.T - c.InT - c.InB);   // where the window really is: where input goes
        sb.Append(",\"popup\":").Append(B(c.Popup));
        sb.Append(",\"parent\":\"").Append(c.Parent == IntPtr.Zero ? "" : L(c.Parent.ToInt64())).Append('"');
        sb.Append(",\"owner\":\"").Append(c.OwnerCell == IntPtr.Zero ? "" : L(c.OwnerCell.ToInt64())).Append('"');
        sb.Append(",\"rel\":{\"x\":").Append(I(c.HasRel ? c.RelX : 0)).Append(",\"y\":").Append(I(c.HasRel ? c.RelY : 0)).Append('}');
        sb.Append(",\"state\":\"").Append(StateOf(c)).Append('"');
        sb.Append(",\"overflow\":").Append(B(c.Overflow));
        sb.Append(",\"focus\":").Append(B(c.Fg));
        sb.Append(",\"caption\":{\"h\":").Append(I(c.CaptionH)).Append(",\"buttons_w\":").Append(I(c.ButtonsW)).Append('}');
        sb.Append(",\"resizable\":").Append(B(!c.Popup && (c.Style & WS_THICKFRAME) != 0));
        sb.Append(",\"corner\":").Append(I(CornerOf(c)));
        sb.Append(",\"maximized\":").Append(I(c.Maximized)).Append('}');
    }

    // The radius of the rounded corners Windows 11 draws on a window, in pixels: 8 at 100 %, scaled with the window's dpi,
    // 4 for the small preference, none when maximized, when the program opts out, for a popup, or on a system that does not round.
    int CornerOf(Cell c)
    {
        if (c.Popup || c.Iconic) return c.Popup ? 0 : 8;
        try
        {
            if (IsZoomed(c.Src)) return 0;
            int preference;
            if (DwmGetWindowAttribute(c.Src, DWMWA_WINDOW_CORNER_PREFERENCE, out preference, 4) != 0) return 0;     // absent before Windows 11
            if (preference == DWMWCP_DONOTROUND) return 0;
            uint dpi = GetDpiForWindow(c.Src);
            if (dpi == 0) dpi = 96;
            return (int)Math.Round((preference == DWMWCP_ROUNDSMALL ? 4.0 : 8.0) * dpi / 96.0);
        }
        catch { return 0; }
    }

    string ScreenJson() { return "{\"w\":" + I(ovW) + ",\"h\":" + I(ovH) + "}"; }

    string HelloLine()
    {
        int scale = PercentNow();
        return "{\"t\":\"hello\",\"v\":" + I(ProtocolVersion) + ",\"session\":\"" + session + "\",\"screen\":" + ScreenJson() + ",\"scale\":" + I(scale) + "}";
    }

    // Builds the layout from the current cells and, when something in it changed, sends the whole of it again.
    void LayoutStep()
    {
        List<Cell> list = new List<Cell>();
        // A popup waits until its margins are known, and a window until it has had a place (see Waiting): one the host heard of
        // first with no place opened as a 1x1 host window, and stayed so (measured with Word).
        long now = Now();
        foreach (Cell c in cells.Values) if (c.Active && c.InDone && c.IdSettled && (c.Popup || (c.EverPlaced && Still(c, now)))) list.Add(c);
        // A popup goes only with the window it belongs to, directly or through other popups: one of a program with no
        // app window here (the shell's own tips and menus) would be a host popup with no window to hang on.
        for (bool dropped = true; dropped; )
        {
            Dictionary<IntPtr, bool> ids = new Dictionary<IntPtr, bool>();
            foreach (Cell c in list) ids[c.Src] = true;
            dropped = list.RemoveAll(delegate(Cell c) { return c.Popup && (c.Parent == IntPtr.Zero || !ids.ContainsKey(c.Parent)); }) > 0;
        }
        list.Sort(delegate(Cell a, Cell b) { return a.Order.CompareTo(b.Order); });
        StringBuilder core = new StringBuilder();
        core.Append("\"screen\":").Append(ScreenJson()).Append(",\"cells\":[");
        for (int i = 0; i < list.Count; i++)
        {
            if (i > 0) core.Append(',');
            AppendCell(core, list[i]);
        }
        core.Append(']');
        string cs = core.ToString();
        if (cs != lastCore || seq == 0)
        {
            lastCore = cs;
            seq++;
            lastLayout = "{\"t\":\"layout\",\"seq\":" + I(seq) + "," + cs + "}";
            Link link = Current();
            if (link != null && link.Greeted) { if (Held(Now())) heldBack = true; else link.SendLayout(lastLayout); }
        }
        DisplayStep(false);
    }

    // A window is told of once its size has stood for a moment and its cell holds all of it. The dialog that opens a file
    // comes at one size and takes the size it had last time 0.1 s later, and its cell keeps the first size until it has been
    // moved to where the second fits. The host opened its window at the first, its desktop placed it by that, and at the
    // second it reached out over the screen's edge (measured on KWin: 742x668, then 1468x1012, 12 px left of the screen).
    const long NewSizeStillMs = 200, NewSizeMostMs = 1500;
    bool Still(Cell c, long now)
    {
        if (c.Told) return true;
        if (c.SrcW != c.StillW || c.SrcH != c.StillH) { c.StillW = c.SrcW; c.StillH = c.SrcH; c.StillAt = now; }
        bool whole = c.MoveAt == 0 && c.CellW == Math.Min(c.SrcW - c.InL - c.InR, ovW) && c.CellH == Math.Min(c.SrcH - c.InT - c.InB, ovH);
        if ((now - c.StillAt < NewSizeStillMs || !whole) && now - c.BornAt < NewSizeMostMs) return false;
        c.Told = true;
        return true;
    }

    // ================================================================ What the host is not told for a moment
    // A host opens a window for every cell it hears of, at the size the cell has. When its link comes up, Windows' scale is
    // whatever Windows had and the screen whatever it was: the host asks for its own, and every window changed size under the
    // user's eyes (measured: a window opened at 200 %, 2256x1271, and was 1408x793 two seconds later, with two changes of mode).
    // So the layout waits: for the host's scale, which it asks for as its link comes up, for the programs to lay themselves
    // out at it, and for the larger screen the windows then need. Each wait has a limit. A change of scale later, and the scale
    // Windows takes by itself for a moment at a new mode (Work), are held back the same way. The display line is held only
    // while a scale settles: the host needs it to ask for the screen.
    bool Held(long now)
    {
        KeepScale();                            // Windows at a scale of its own is put back before the host hears of its windows
        if (now < holdUntil) return true;
        return greeting && now < greetAt + GreetMostMs && NeedUnmet();
    }

    // Whether the windows need a larger screen than the one the cells are packed into: the host sets one when it has heard so.
    // Not the screen Windows has by now: Windows has the new size before this form is told of it, and a pass between the two
    // let go of a layout packed into the old screen, with one window laid over the others. The host closed their windows and
    // opened them again a second later (measured: three windows, the monitor's scale from 1 to 1.25).
    bool NeedUnmet()
    {
        int w, h;
        return Need(out w, out h) && (w > ovW || h > ovH);
    }

    void Hold(long until) { if (until > holdUntil) holdUntil = until; heldBack = true; Kick(); }

    // The wait is over: the host hears what there is now, and a program that waited for the scale is started (Launch).
    void ReleaseHeld(long now)
    {
        if (waitingLaunches.Count > 0 && (scaleSettled || now >= launchBy || (heldBack && !Held(now))))
        {
            scaleSettled = true;
            List<MethodInvoker> go = waitingLaunches;
            waitingLaunches = new List<MethodInvoker>(); launchBy = 0;
            foreach (MethodInvoker one in go) one();
        }
        if (!heldBack || Held(now)) return;
        heldBack = false; greeting = false; scaleSettled = true;
        Link link = Current();
        if (link == null || !link.Greeted) return;
        DisplayStep(false);
        link.SendLayout(lastLayout);
    }

    Link Current() { lock (linkGate) { return current; } }

    // ================================================================ The host's connection
    void Listen()
    {
        TcpListener listener = new TcpListener(IPAddress.Any, Port);
        // With the port taken or the listener gone there is nothing to serve, and the helper that is not listening ends so it can be started again.
        try { listener.Start(); } catch { Environment.Exit(1); }
        while (true)
        {
            TcpClient client;
            try { client = listener.AcceptTcpClient(); } catch { Environment.Exit(1); return; }
            Thread serving = new Thread(delegate() { Serve(client); });
            serving.IsBackground = true;
            serving.Start();
        }
    }

    // One line, up to a limit. Null when the other end closed, the line is too long, or the line is not whole within deadlineMs
    // altogether (a stream's read timeout is per read, and a byte now and then would keep a thread for ever). With a deadline of 0
    // there is none, and the stream's own read timeout applies.
    static string ReadLine(Stream stream, int limit, int deadlineMs)
    {
        MemoryStream line = new MemoryStream();
        byte[] one = new byte[1];
        NetworkStream network = stream as NetworkStream;
        Stopwatch since = Stopwatch.StartNew();
        while (true)
        {
            if (deadlineMs > 0 && network != null)
            {
                long left = deadlineMs - since.ElapsedMilliseconds;
                if (left <= 0) return null;
                network.ReadTimeout = (int)left;
            }
            if (stream.Read(one, 0, 1) != 1) return null;
            if (one[0] == (byte)'\n') break;
            if (line.Length >= limit) return null;
            line.WriteByte(one[0]);
        }
        return Encoding.UTF8.GetString(line.ToArray()).TrimEnd('\r');
    }

    int unauthenticated;

    void Serve(TcpClient client)
    {
        Link link = null;
        bool counted = false, waiting = false;
        try
        {
            IPAddress from = ((IPEndPoint)client.Client.RemoteEndPoint).Address;
            if (from.ToString() != HostAddress) return;
            if (Interlocked.Increment(ref unauthenticated) > UnauthenticatedMax) { Interlocked.Decrement(ref unauthenticated); return; }
            waiting = true;
            client.NoDelay = true;
            NetworkStream stream = client.GetStream();
            stream.ReadTimeout = TokenWaitMs;
            stream.WriteTimeout = WriteTimeoutMs;
            string first = ReadLine(stream, TokenMaxBytes, TokenWaitMs);
            if (first == null) return;
            // "TOKEN side": a command's connection, which does not take the viewer's.
            bool side = false;
            int space = first.IndexOf(' ');
            if (space > 0 && first.Substring(space + 1) == "side") { side = true; first = first.Substring(0, space); }
            if (first != token) return;
            waiting = false; Interlocked.Decrement(ref unauthenticated);
            stream.ReadTimeout = Timeout.Infinite;
            link = new Link(client, stream);
            link.Side = side;
            if (side)
            {
                lock (linkGate) { if (sideLinks >= SideLinksMax) return; sideLinks++; counted = true; }
            }
            else
            {
                // A connection the host gave up on can still come through: QEMU goes on knocking for a helper that was not
                // listening yet and brings the token along once one is (measured: 18 s after a viewer's start, its link was
                // taken by such a connection, which was over at once, and the viewer had to connect again). The host closed
                // it long before, so it is at its end as soon as its token is read, and takes nobody's place.
                if (client.Client.Poll(GhostWaitMs * 1000, SelectMode.SelectRead) && client.Client.Available == 0) return;
                Link old;
                lock (linkGate) { old = current; current = link; }
                hostMaximizes = false;                  // what the last host could do is not what this one can: it says so again
                if (old != null) old.Close();
            }
            Thread writing = new Thread(link.WriteLoop);
            writing.IsBackground = true;
            writing.Start();
            Link mine = link;
            BeginInvoke(new MethodInvoker(delegate { Greet(mine); }));
            string line;
            while ((line = ReadLine(stream, LineMaxBytes, 0)) != null)
            {
                string text = line;
                BeginInvoke(new MethodInvoker(delegate { OnRequest(mine, text); }));
            }
        }
        catch { }
        finally
        {
            if (waiting) Interlocked.Decrement(ref unauthenticated);
            if (link != null)
            {
                lock (linkGate) { if (current == link) current = null; if (counted) sideLinks--; }
                link.Close();
            }
            try { client.Close(); } catch { }
        }
    }

    // On the UI thread, so that what the host is told first is what the helper is in.
    void Greet(Link link)
    {
        // The host's own connection hears of the windows once its scale is theirs (Held); a command's looks at what there is.
        if (!link.Side) { long now = Now(); greeting = true; greetAt = now; Hold(now + GreetHoldMs); }
        link.Greeted = true;
        link.Send(HelloLine());
        if (seq == 0) LayoutStep();
        if (link.Side) link.SendLayout(lastLayout);
        if (desktopKind != "normal") link.Send(DesktopLine());
        lastDisplay = DisplayLine();
        link.Send(lastDisplay);
    }

    // ================================================================ Requests
    static string Str(Dictionary<string, object> r, string key)
    {
        object v;
        return r.TryGetValue(key, out v) && v != null ? Convert.ToString(v, CultureInfo.InvariantCulture) : "";
    }

    static long Num(Dictionary<string, object> r, string key, long fallback)
    {
        object v;
        if (!r.TryGetValue(key, out v) || v == null) return fallback;
        try { return Convert.ToInt64(v, CultureInfo.InvariantCulture); } catch { return fallback; }
    }

    static void Answer(Link link, long n, bool ok, string error)
    {
        StringBuilder sb = new StringBuilder("{\"t\":\"answer\",\"re\":" + L(n) + ",\"ok\":" + B(ok));
        if (!ok) { sb.Append(",\"error\":"); Js(sb, error); }
        link.Send(sb.Append('}').ToString());
    }

    Cell CellOf(string id)
    {
        long handle;
        Cell c;
        if (long.TryParse(id, NumberStyles.None, CultureInfo.InvariantCulture, out handle) && cells.TryGetValue(new IntPtr(handle), out c) && c.Active) return c;
        return null;
    }

    void OnRequest(Link link, string line)
    {
        Dictionary<string, object> r;
        try { r = json.DeserializeObject(line) as Dictionary<string, object>; } catch { return; }
        if (r == null) return;
        long n = Num(r, "n", -1);
        try
        {
            string kind = Str(r, "t");
            // A side connection looks and starts programs. What changes a window belongs to the driving connection.
            if (link.Side && (kind == "focus" || kind == "minimize" || kind == "restore" || kind == "resize" || kind == "close" || kind == "scale" || kind == "screen" || kind == "can"))
            {
                Answer(link, n, false, "a side connection cannot " + kind + " a window");
                return;
            }
            switch (kind)
            {
                case "layout":
                    // The host's own link asks for the layout as it comes up: held back, it hears of it when the wait is over.
                    if (!link.Side && Held(Now())) heldBack = true; else link.SendLayout(lastLayout);
                    Answer(link, n, true, null);
                    break;
                case "focus": Wait(link, n, "focus", r); break;
                case "minimize": Wait(link, n, "minimize", r); break;
                case "restore": Wait(link, n, "restore", r); break;
                case "resize": Wait(link, n, "resize", r); break;
                case "close": CloseWindow(link, n, r); break;
                case "launch": Launch(link, n, r); break;
                case "apps": Apps(link, n, Str(r, "icons") != "False"); break;
                case "icon": IconOf(link, n, r); break;
                case "scale": OnScaleRequest(link, n, r); break;
                case "screen": OnScreenRequest(link, n, r); break;
                case "can": hostMaximizes = Str(r, "maximize") == "True"; Answer(link, n, true, null); break;
                default: Answer(link, n, false, "this helper does not know the request " + Str(r, "t")); break;
            }
        }
        catch (Exception ex) { Answer(link, n, false, ex.Message); }
    }

    // Starts a request that Windows takes its time over, and answers it from what the window is found to be.
    void Wait(Link link, long n, string kind, Dictionary<string, object> r)
    {
        Cell c = CellOf(Str(r, "id"));
        if (c == null || !IsWindow(c.Src)) { Answer(link, n, false, "no window has that id"); return; }
        Pending p = new Pending();
        p.Link = link; p.N = n; p.Kind = kind; p.Win = c.Src;
        long now = Now();
        switch (kind)
        {
            case "minimize": p.Deadline = now + MinimizeWaitMs; break;
            case "restore": p.Deadline = now + RestoreWaitMs; break;
            case "focus":
                if (c.Popup) { Answer(link, n, false, "a popup takes no focus"); return; }
                p.Win = FocusTarget(c.Src);
                p.Deadline = now + FocusWaitMs;
                // The host window got the focus, so an overflow cell lying under others comes to the top.
                c.Stamp = ++orderCounter; c.ThumbDirty = true; Kick();
                break;
            case "resize":
                p.W = (int)Num(r, "w", 0); p.H = (int)Num(r, "h", 0);
                if (c.Popup || (c.Style & WS_THICKFRAME) == 0) { Answer(link, n, false, "this window cannot be resized"); return; }
                if (c.Iconic) { Answer(link, n, false, "a minimized window cannot be resized"); return; }
                if (p.W < MinCellSide || p.H < MinCellSide) { Answer(link, n, false, "the size is too small"); return; }
                p.W = Math.Min(p.W, ovW); p.H = Math.Min(p.H, ovH);
                p.Deadline = now + ResizeWaitMs;
                // Windows' size includes the invisible border around the frame.
                int outerW = p.W + (c.Win.R - c.Win.L) - (c.Frame.R - c.Frame.L), outerH = p.H + (c.Win.B - c.Win.T) - (c.Frame.B - c.Frame.T);
                // A maximized window takes no size: it comes out of that at the size asked for. A tiling desktop asks for one at once.
                if (IsZoomed(c.Src)) { if (!Unmaximize(c, outerW, outerH)) { Answer(link, n, false, "the maximized window could not be restored"); return; } }
                else SetWindowPos(c.Src, IntPtr.Zero, 0, 0, outerW, outerH, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
                c.AwayW = c.AwayH = 0;          // the host's size stands, not one owed from before the screen changed
                // Its cell is placed anew at once, not after the wait a user's drag gets.
                c.MoveAt = now + 1;
                break;
        }
        pending.Add(p);
        CheckPending();
        if (pending.Count > 0 && !pendingTimer.Enabled) pendingTimer.Start();
    }

    // A window that a modal dialog has disabled takes no input, and given the focus it would keep it from the dialog, which
    // then sits unseen behind it. The focus goes to the window Windows says is the enabled one it owns, as a click on it would.
    static IntPtr FocusTarget(IntPtr h)
    {
        if ((GetWindowLongPtr(h, GWL_STYLE).ToInt64() & WS_DISABLED) == 0) return h;
        IntPtr enabled = GetWindow(h, GW_ENABLEDPOPUP);
        return enabled != IntPtr.Zero && IsWindowVisible(enabled) ? enabled : h;
    }

    void OnPendingTick(object sender, EventArgs e)
    {
        try { CheckPending(); } catch { }
    }

    void CheckPending()
    {
        long now = Now();
        foreach (Pending p in new List<Pending>(pending))
        {
            bool done = false, ok = false;
            string failure = "";
            IntPtr h = p.Win;
            if (!IsWindow(h)) { done = true; failure = "the window is gone"; }
            else switch (p.Kind)
            {
                case "minimize":
                    if (IsIconic(h)) { done = true; ok = true; }
                    else if (now >= p.NextTry) { ShowWindowAsync(h, SW_MINIMIZE); p.NextTry = now + RestoreRetryMs * 2; }
                    failure = "Windows did not minimize the window";
                    break;
                case "restore":
                    // A restore asked for during the minimize animation is ignored, so it is asked again until the window is up.
                    if (!IsIconic(h)) { done = true; ok = true; GiveFocus(h); }
                    else if (now >= p.NextTry) { ShowWindowAsync(h, SW_RESTORE); p.NextTry = now + RestoreRetryMs; }
                    failure = "Windows did not restore the window";
                    break;
                case "focus":
                    if (GetForegroundWindow() == h) { done = true; ok = true; }
                    else if (now >= p.NextTry) { GiveFocus(h); p.NextTry = now + FocusRetryMs; }
                    failure = "Windows kept the focus elsewhere";
                    break;
                case "resize":
                    RECT f;
                    if (DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, out f, 16) == 0 && f.R - f.L == p.W && f.B - f.T == p.H) { done = true; ok = true; }
                    failure = "the window did not take the size";
                    break;
            }
            if (!done && now >= p.Deadline) done = true;
            if (done) { pending.Remove(p); Answer(p.Link, p.N, ok, failure); }
        }
        if (pending.Count == 0) pendingTimer.Stop();
    }

    // SetForegroundWindow is refused to a program that did not get the last input, so this thread joins the input of the one that did.
    bool GiveFocus(IntPtr h)
    {
        if (IsHungAppWindow(h)) return false;          // BringWindowToTop would wait for a stuck window, on the helper's only UI thread
        if (IsIconic(h)) ShowWindowAsync(h, SW_RESTORE);
        uint pid;
        IntPtr foreground = GetForegroundWindow();
        uint foregroundThread = IsHungAppWindow(foreground) ? 0 : GetWindowThreadProcessId(foreground, out pid);
        uint mine = GetCurrentThreadId();
        bool joined = foregroundThread != 0 && foregroundThread != mine && AttachThreadInput(mine, foregroundThread, true);
        BringWindowToTop(h);
        SetForegroundWindow(h);
        if (joined) AttachThreadInput(mine, foregroundThread, false);
        return GetForegroundWindow() == h;
    }

    // WM_CLOSE, as the title bar's close button sends it. The program may ask to save, and then the cell stays: the answer says the request was sent.
    void CloseWindow(Link link, long n, Dictionary<string, object> r)
    {
        Cell c = CellOf(Str(r, "id"));
        if (c == null) { Answer(link, n, false, "no window has that id"); return; }
        if (PostMessage(c.Src, WM_CLOSE, IntPtr.Zero, IntPtr.Zero)) Answer(link, n, true, null);
        else Answer(link, n, false, "the window did not take the close message");
    }

    // Starts a program the way Explorer would, from a thread of its own, as that can take a moment.
    void Launch(Link link, long n, Dictionary<string, object> r)
    {
        string path = Str(r, "path"), args = Str(r, "args"), app = Str(r, "app");
        if (path.Length == 0 && app.Length > 0)
        {
            path = ShortcutOf(app);
            if (path == null) { Answer(link, n, false, "no program in the Start menu has that id"); return; }
        }
        if (path.Length == 0) { Answer(link, n, false, "launch needs a path or an app"); return; }
        MethodInvoker go = delegate
        {
            ThreadPool.QueueUserWorkItem(delegate
            {
                try
                {
                    ProcessStartInfo start = new ProcessStartInfo(path, args);
                    start.UseShellExecute = true;
                    string folder = Path.GetDirectoryName(path);
                    if (!string.IsNullOrEmpty(folder) && Directory.Exists(folder)) start.WorkingDirectory = folder;
                    using (Process started = Process.Start(start)) { }   // the shell starts a packaged app (shell:AppsFolder\ID) and gives no process back
                    Answer(link, n, true, null);
                }
                catch (Exception ex) { Answer(link, n, false, ex.Message); }
            });
        };
        // The first program of a helper's life waits for the host's scale (Held), which the host that shows it sets as its
        // link comes up: a program that Windows starts at one scale and that does not follow a change of it is drawn at that
        // one, and blurred, for as long as it runs. With no host in LaunchWaitMs the scale Windows has is the one.
        if (!link.Side || scaleSettled) { go(); return; }
        waitingLaunches.Add(go);
        if (launchBy == 0) launchBy = Now() + LaunchWaitMs;
        Kick();
    }
}

}
