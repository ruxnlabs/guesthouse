// The helper's constants, the cell, probe, pending and link types, and its fields.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Net.Sockets;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Forms;

public partial class AppWindows
{
    // ================================================================ Wire, files and timings
    const int Port = 8769;
    // The host's end of QEMU's private network. Only it is let in, as with the agent's and the files helper's ports: a program in the guest is not.
    const string HostAddress = "10.0.2.2";
    const int UnauthenticatedMax = 8;           // connections still sending their token line; a new one over this is closed
    const int TokenWaitMs = 5000, TokenMaxBytes = 256, LineMaxBytes = 1 << 20, WriteTimeoutMs = 5000;
    const string Dir = @"C:\ProgramData\Guesthouse\";
    const string QuitFile = Dir + "app-windows.quit";    // written by the stop script, so the layered style is undone first
    const int ProtocolVersion = 1;

    const int HeartbeatMs = 250;                // quit file, input desktop, dormant expiry; not a layout poll
    const int MinCellSide = 8;                  // the smallest window picture that gets a cell
    // Clear pixels to the right of and below every cell. On a monitor whose scale is not a whole number the host's window can be
    // a pixel larger than a cell whose size the guest chose (a menu, a dialog of a fixed size), and shows the pixel beyond it.
    const int CellGap = 2;
    const int AlphaForCure = 254;
    const uint SRCCOPY = 0x00CC0020, CAPTUREBLT = 0x40000000;
    const int ShadowMaxLum = 90, StepLum = 12, InsetMax = 40;
    const int LightMinLum = 110;                // a popup whose picture over the overlay's dark is at least this bright is a light one (Back)
    const int InsetFirstMs = 60, InsetRetryMs = 100, InsetTriesMax = 10;
    // How long the host is not told of the windows after its link came up, a scale was set or a mode came (Held), and how long
    // a program's start waits for the first of those (Launch).
    const int GreetHoldMs = 400, GreetMostMs = 3000, ScaleSettleMs = 500, ScaleWatchMs = 2000, LaunchWaitMs = 3500;
    const int ClearRetryMs = 250, ClearRetryMaxMs = 2000;   // how often a popup with nothing in it is looked at again (MeasureInsets)
    const int GhostWaitMs = 100;                // how long a new connection of the host's is looked at before it takes the old one's place (Listen)
    const int PreviewHoldMs = 150;              // how long a popup's second picture stays once its first has moved over its window (Preview)
    const int DebounceMs = 30, TitleMs = 500, ScanMs = 1000, GraceMs = 2000, PopupGraceMs = 300, SettleMs = 400;
    const int PendingStepMs = 40, RestoreRetryMs = 60, FocusRetryMs = 100;
    const int MinimizeWaitMs = 1500, RestoreWaitMs = 3000, FocusWaitMs = 800, ResizeWaitMs = 1000;
    // A window that is put back more often than this in a row, and keeps leaving, is left alone for a while.
    const int ParkTriesMax = 6, ParkBackoffMs = 3000, ParkSettleMs = 120;

    // Windows that are never app windows. Exact class names.
    static readonly string[] AlwaysSkip = new string[] {
        "Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "SysShadow", "PseudoConsoleWindow",
        "DummyDWMListenerWindow", "MSCTFIME UI", "IME", "Default IME", "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland", "XamlExplorerHostIslandWindow" };

    // Menus, tips and drop-downs. Matched as substrings, since WinForms adds suffixes (WindowsForms10.tooltips_class32.app.0.xxx).
    static readonly string[] PopupClassParts = new string[] {
        "#32768", "tooltips_class32", "ComboLBox", "Xaml_WindowedPopupClass", "PopupWindowSiteBridge", "DropDown" };

    // ================================================================ State
    class Cell
    {
        public IntPtr Src, Thumb;
        public bool HasOrig; public int OrigL, OrigT;   // where the window was before the helper first moved it
        public int Order;                       // creation order, never changes; placement order and tie-break
        public int Stamp;                       // starts as Order; a focus raises it, so of two overflow cells the one asked for last is on top
        public uint Pid;
        public string Exe = "?", Cls = "", Title = "";
        public string App = "", Name = "", ExePath = "";   // which program the window is of (see Identify)
        public uint AppPid;                     // the process that is the program: the frame host's CoreWindow's for a Store app
        public int IdTries; public bool IdSettled;
        public long Style, ExStyle;
        public IntPtr Owner;                    // direct owner window (0 = none)
        public bool Popup;
        public bool Stray;                      // an unowned tool window taken as a popup: only a window of its own program takes it
        public IntPtr Parent;                   // for popups: owner root, else window it sits over (0 = none)
        public IntPtr OwnerCell;                // for windows: the nearest owner that is an app window here (a dialog's program window)
        public bool HasRel; public int RelX, RelY;   // popup frame origin minus parent frame origin
        public bool Active;                     // qualifies right now (has a thumbnail)
        public long DormantAt;
        public bool Iconic, Cloaked, Fg;
        public int Z;                           // 1 = top of the z-order
        public int SrcW, SrcH;                  // size of the window's picture (what DWM thumbnails)
        public int WantW, WantH;                // size it should have once it is moved (during settle)
        public int CellW, CellH;                // size of the cell as shown (never more than the source)
        public int X, Y;                        // top-left of the cell inside the overlay
        public bool Placed, Overflow, Hidden;   // Hidden: an overflow cell lies over it
        public bool OnSite;                     // a popup shown where it really is, over its parked window, as no free spot was left
        public int SiteDX, SiteDY;              // for one on site: how far that window's cell lies from the window
        public IntPtr SiteUnder;                // and which window that is
        public long MoveAt;                     // when to move a cell that outgrew its slot (0 = not pending)
        public RECT Frame, Win;                 // last known real rectangles (screen coordinates)
        public bool Cured; public int CureTries;
        public long BornAt; public bool EverPlaced;   // when the helper first saw it, and whether it has had a place since
        public bool Told; public int StillW, StillH; public long StillAt;   // whether the host has heard of it, and the size it is watched at until then (Still)
        public int AwayW, AwayH;                // its outer size before the screen changed, owed back to it (NoteSizes); 0 when none is
        public long AwayUntil;                  // until when it is waited for (PutSizesBack)
        public int AwayPercent;                 // Windows' scale when it had that size
        public int CoverW, CoverH; public long CoverAt; public bool Follows;   // the screen it was seen to cover and when, and whether it grew along with the screen (FollowsScreen)
        public int Maximized;                   // how often it was maximized in the guest and handed to the host for that (Unzoom)
        public bool WasZoomed, HeldZoomed; public int UnzoomTries; public long UnzoomAt;   // HeldZoomed: maximized at a cell's size (HoldZoomed)   // maximized when the helper took it out of that, to be put back at the end
        public bool NameDirty, LocDirty, ThumbDirty, ThumbApplied;
        public long TitleAt;
        public int CaptionH, ButtonsW;          // what Windows says of the title bar; 0 when it cannot be known
        public int ParkTries; public long ParkAfter;
        // A popup's window has an invisible margin around the menu for its shadow, which DWM thumbnails as a dark band.
        // The insets say how much of each side is shadow; the cell and the frame we report are the menu alone.
        public int InL, InT, InR, InB; public bool InDone; public long InAt; public int InTries, ClearWait;
        public bool HaveCand; public int CandL, CandT, CandR, CandB;   // the margins read last time, to be read again before they count
        public IntPtr Pre; public long PreUntil;   // a popup's second picture, over its window, while its margins are measured in a spot of its own, and until when it stays after
        public bool Light; public RECT Backed;  // a popup that reads light, and what the overlay has painted white beneath it (Back)
        public bool Squared;                    // its corners were asked to be square (Square)
    }

    class Probe
    {
        public IntPtr H, Owner; public uint Pid; public string Cls; public long Style, Ex;
        public bool Popup, Stray, Iconic; public RECT Frame;
    }

    // A request that waits for Windows to do what it was asked.
    class Pending
    {
        public Link Link; public long N; public string Kind; public IntPtr Win;
        public long Deadline, NextTry; public int W, H;
    }

    // The host's connection. The UI thread only puts lines in; the writer thread sends them, so a host that stops reading cannot stop the parking.
    class Link
    {
        readonly TcpClient client;
        readonly NetworkStream stream;
        readonly object gate = new object();
        readonly Queue<string> lines = new Queue<string>();
        string latestLayout;        // only the newest layout matters, the ones it replaced are not sent
        bool closed;
        public bool Side;           // a short look or job beside the host's driving connection: never the current link
        public volatile bool Greeted;   // it has been told hello: nothing is sent on it before (Greet)

        public Link(TcpClient client, NetworkStream stream) { this.client = client; this.stream = stream; }

        public void Send(string line) { lock (gate) { lines.Enqueue(line); Monitor.Pulse(gate); } }
        public void SendLayout(string line) { lock (gate) { latestLayout = line; Monitor.Pulse(gate); } }

        public void Close()
        {
            lock (gate) { closed = true; Monitor.Pulse(gate); }
            try { client.Close(); } catch { }
        }

        public void WriteLoop()
        {
            try
            {
                while (true)
                {
                    string next;
                    lock (gate)
                    {
                        while (!closed && lines.Count == 0 && latestLayout == null) Monitor.Wait(gate);
                        if (closed) return;
                        if (lines.Count > 0) next = lines.Dequeue();
                        else { next = latestLayout; latestLayout = null; }
                    }
                    byte[] bytes = new UTF8Encoding(false).GetBytes(next + "\n");
                    stream.Write(bytes, 0, bytes.Length);
                    stream.Flush();
                }
            }
            catch { Close(); }
        }
    }

    Dictionary<IntPtr, Cell> cells = new Dictionary<IntPtr, Cell>();
    List<IntPtr> enumList = new List<IntPtr>();
    EnumProc enumProc;
    WinEventProc winEventProc;                  // kept in a field so the GC cannot collect the delegate
    List<IntPtr> hooks = new List<IntPtr>();
    System.Windows.Forms.Timer work = new System.Windows.Forms.Timer();
    System.Windows.Forms.Timer heartbeat = new System.Windows.Forms.Timer();
    System.Windows.Forms.Timer pendingTimer = new System.Windows.Forms.Timer();
    static readonly Stopwatch Clock = Stopwatch.StartNew();
    uint myPid = GetCurrentProcessId();
    Dictionary<uint, string> exeNames = new Dictionary<uint, string>();
    long exeNamesAt;
    JavaScriptSerializer json = new JavaScriptSerializer();
    List<Pending> pending = new List<Pending>();

    readonly string token;
    readonly string session = Guid.NewGuid().ToString("N");
    readonly object linkGate = new object();
    int sideLinks; const int SideLinksMax = 4;
    Link current;                               // the host's connection; a newer one replaces it
    int vx, vy, ovW, ovH;                       // virtual screen origin and size = overlay
    int packL, packT, packR, packB;             // where cells are packed, inside the overlay: the screen less the taskbar
    int orderCounter, seq;
    long workDue, lastTop, lastScan;
    bool scanDue = true, shutDown, quitting;
    string lastCore = "", lastLayout = "";
    long holdUntil, greetAt, scaleWatchUntil, launchBy;   // see Held, and Launch
    bool greeting, heldBack, scaleSettled;
    List<MethodInvoker> waitingLaunches = new List<MethodInvoker>();
    string desktopKind = "normal"; bool sessionLocked;
}

}
