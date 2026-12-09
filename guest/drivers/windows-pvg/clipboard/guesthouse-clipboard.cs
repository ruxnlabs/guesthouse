// SPDX-License-Identifier: GPL-2.0-or-later
// Guesthouse: this Windows machine's clipboard, shared with the Mac while the machine's window is open.
//
// The Mac app gives the machine a serial port of virtio's named com.ruxn.guesthouse.clipboard, which
// virtio-win's serial driver (vioser) makes \\.\Global\<name>; this is its end in the guest, one in
// each signed-in person's session, as the clipboard is the session's. Each way a line is one JSON
// object: {"text":"..."} is what was just copied, and this end says {"hello":1} each time the Mac's
// end is there, which the Mac answers with what its clipboard holds. Text only (CF_UNICODETEXT), of
// at most 1 MiB in UTF-8, with no NUL: the rules of the Mac's core and of the Linux guest's helper
// (guest/drivers/linux-pvg/package/desktop/clipboard), which this mirrors.
//
// Changes are heard with AddClipboardFormatListener, never looked for. Without the port (a machine
// started by an app from before it, or no serial driver) it waits quietly and tries again.
//
// Built by guesthouse-clipboard-install.ps1 with the compiler that comes with Windows, so C# 5 only,
// and nothing but the .NET Framework.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Forms;
using Microsoft.Win32.SafeHandles;

namespace Guesthouse
{

// What may cross, and how its lines end, in one place.
static class ClipboardText
{
    public const int MostTextBytes = 1 << 20;
    // JSON writes some characters as six.
    public const int MostLineBytes = 6 * MostTextBytes + 64;
    static readonly UTF8Encoding StrictUtf8 = new UTF8Encoding(false, true);

    // Some text, not too much of it, and no NUL, which the Mac's end refuses.
    public static bool Passes(string text)
    {
        if (string.IsNullOrEmpty(text) || text.IndexOf('\0') >= 0) return false;
        try { return StrictUtf8.GetByteCount(text) <= MostTextBytes; }
        catch (EncoderFallbackException) { return false; } // half of a surrogate pair is not text
    }

    // The Mac's clipboard and the port end lines with LF, Windows' clipboard with CRLF.
    public static string ForMac(string windowsText) { return windowsText.Replace("\r\n", "\n"); }

    public static string ForWindows(string macText) { return ForMac(macText).Replace("\n", "\r\n"); }
}

// The lines that go over the port.
static class Protocol
{
    public static readonly byte[] Hello = Encoding.ASCII.GetBytes("{\"hello\":1}\n");
    static readonly UTF8Encoding StrictUtf8 = new UTF8Encoding(false, true);

    public static byte[] TextLine(string text)
    {
        var message = new Dictionary<string, object> { { "text", text } };
        return Encoding.UTF8.GetBytes(Json().Serialize(message) + "\n");
    }

    // The text a line from the Mac carries, or null when it is not a text line.
    public static string TextOf(byte[] line)
    {
        try
        {
            var message = Json().DeserializeObject(StrictUtf8.GetString(line)) as IDictionary<string, object>;
            object text;
            return message != null && message.TryGetValue("text", out text) ? text as string : null;
        }
        catch (ArgumentException) { return null; }     // not JSON, or not UTF-8
        catch (InvalidOperationException) { return null; }
    }

    static JavaScriptSerializer Json()
    {
        return new JavaScriptSerializer { MaxJsonLength = int.MaxValue };
    }
}

// Cuts what the port gives into lines.
sealed class LineSplitter
{
    readonly MemoryStream partial = new MemoryStream();

    public List<byte[]> Add(byte[] data, int count)
    {
        var lines = new List<byte[]>();
        int start = 0;
        for (int i = 0; i < count; i++)
        {
            if (data[i] != (byte)'\n') continue;
            partial.Write(data, start, i - start);
            lines.Add(partial.ToArray());
            partial.SetLength(0);
            start = i + 1;
        }
        partial.Write(data, start, count - start);
        // A line longer than any the Mac sends ends the conversation, as on Linux.
        if (partial.Length > ClipboardText.MostLineBytes) throw new IOException("a line too long");
        return lines;
    }
}

// The port to the Mac, on a thread of its own. Text from the Mac goes to `fromMac`, on this thread.
sealed class MacPort
{
    const string PortPath = @"\\.\Global\com.ruxn.guesthouse.clipboard";
    // How long to wait for a port that is not there, as the Linux helper does.
    const int OpenRetryMs = 30000;
    // How often to try the hello while nobody is at the Mac's end.
    const int HelloRetryMs = 250;
    // vioser does not end a pending read when the Mac's end goes away, so a read that has waited
    // this long is called off and made again: also probes the write side so a fast reconnect is noticed.
    const int ProbeMs = 500;
    const int ReadBufferBytes = 64 * 1024;
    // A long text goes in pieces small enough for the driver's queue to the host.
    const int WritePieceBytes = 32 * 1024;
    const int WriteRetryMs = 100;
    // How long a full queue is waited on, as the Linux helper waits, before the Mac counts as gone.
    const int WritePatienceMs = 10000;
    // What vioser's refusals come to: a write while nobody is at the Mac's end or the queue is full
    // (STATUS_CANT_WAIT), and our own calling off of a read.
    const int ErrorCantWait = 554;
    const int ErrorOperationAborted = 995;

    readonly Action<string> fromMac;
    readonly AutoResetEvent wake = new AutoResetEvent(false);
    readonly object gate = new object();
    // Under `gate`: the text both ends have (in the Mac's form), what was copied here and is not
    // sent yet, and whether the Mac has had this connection's hello.
    string shared;
    string waiting;
    bool talking;

    public MacPort(Action<string> fromMac) { this.fromMac = fromMac; }

    // Something was copied here. It goes when the Mac listens and does not have it already.
    public void Copied(string macText)
    {
        lock (gate)
        {
            if (!talking || !ClipboardText.Passes(macText) || macText == shared) return;
            shared = macText;
            waiting = macText;
        }
        wake.Set();
    }

    public void Run()
    {
        while (true)
        {
            SafeFileHandle handle = Native.CreateFile(PortPath, Native.GenericRead | Native.GenericWrite, 0,
                IntPtr.Zero, Native.OpenExisting, Native.FileFlagOverlapped, IntPtr.Zero);
            if (handle.IsInvalid)
            {
                handle.Dispose();
                Thread.Sleep(OpenRetryMs);
                continue;
            }
            try
            {
                using (var port = new FileStream(handle, FileAccess.ReadWrite, 1, true)) Serve(port);
            }
            catch (Exception)
            {
                // The port went (the driver was updated, the device removed): open it anew.
            }
            Thread.Sleep(HelloRetryMs);
        }
    }

    void Serve(FileStream port)
    {
        while (true)
        {
            WaitForMac(port);
            try { Converse(port); }
            catch (IOException) { } // the Mac's end went: say hello again once it is back
            catch (OperationCanceledException) { }
            lock (gate) { talking = false; waiting = null; }
        }
    }

    // Says hello until the Mac's end takes it. What is on the clipboard here stays here: the Mac
    // answers with its own, the newer.
    void WaitForMac(FileStream port)
    {
        while (true)
        {
            try
            {
                port.Write(Protocol.Hello, 0, Protocol.Hello.Length);
                lock (gate) { talking = true; shared = null; waiting = null; }
                return;
            }
            catch (IOException e)
            {
                if (Win32Error(e) != ErrorCantWait) throw;
            }
            Thread.Sleep(HelloRetryMs);
        }
    }

    void Converse(FileStream port)
    {
        var lines = new LineSplitter();
        var buffer = new byte[ReadBufferBytes];
        IAsyncResult reading = null;
        try
        {
            while (true)
            {
                if (reading == null) reading = port.BeginRead(buffer, 0, buffer.Length, null, null);
                int woke = WaitHandle.WaitAny(new WaitHandle[] { reading.AsyncWaitHandle, wake }, ProbeMs);
                if (woke == 1)
                {
                    SendWaiting(port);
                    continue;
                }
                bool probed = woke == WaitHandle.WaitTimeout;
                if (probed) Native.CancelIoEx(port.SafeFileHandle, IntPtr.Zero);
                int count = FinishRead(port, reading);
                reading = null;
                // A read that ends by itself with nothing is the port saying it has no more.
                if (count == 0 && !probed) throw new IOException("the port ended");
                if (probed && count == 0)
                {
                    // Probe the write side: throws ErrorCantWait (554) if the Mac closed the socket,
                    // or wakes a freshly reconnected Mac viewer that missed our initial hello.
                    port.Write(Protocol.Hello, 0, Protocol.Hello.Length);
                    continue;
                }
                foreach (byte[] line in lines.Add(buffer, count)) Received(line);
            }
        }
        finally
        {
            // vioser takes one read at a time: the next conversation's must not find this one there.
            if (reading != null)
            {
                Native.CancelIoEx(port.SafeFileHandle, IntPtr.Zero);
                try { port.EndRead(reading); }
                catch (IOException) { }
                catch (OperationCanceledException) { }
            }
        }
    }

    static int FinishRead(FileStream port, IAsyncResult reading)
    {
        try { return port.EndRead(reading); }
        catch (OperationCanceledException) { return 0; }
        catch (IOException e)
        {
            if (Win32Error(e) == ErrorOperationAborted) return 0;
            throw;
        }
    }

    void Received(byte[] line)
    {
        string text = Protocol.TextOf(line);
        if (!ClipboardText.Passes(text)) return;
        // What the Mac sent is newer than anything copied here and not sent yet.
        lock (gate) { shared = text; waiting = null; }
        fromMac(text);
    }

    void SendWaiting(FileStream port)
    {
        string text;
        lock (gate) { text = waiting; waiting = null; }
        if (text != null) Write(port, Protocol.TextLine(text));
    }

    static void Write(FileStream port, byte[] line)
    {
        var patience = Stopwatch.StartNew();
        int at = 0;
        while (at < line.Length)
        {
            int count = Math.Min(WritePieceBytes, line.Length - at);
            try
            {
                port.Write(line, at, count);
                at += count;
                patience.Restart();
            }
            catch (IOException e)
            {
                if (Win32Error(e) != ErrorCantWait || patience.ElapsedMilliseconds > WritePatienceMs) throw;
                Thread.Sleep(WriteRetryMs);
            }
        }
    }

    static int Win32Error(IOException e) { return e.HResult & 0xFFFF; }
}

// The session's clipboard, on the thread that runs the window messages.
sealed class ClipboardWatcher : NativeWindow
{
    const int WmClipboardUpdate = 0x031D;
    // A window that only gets messages: nothing to see, nothing in the taskbar.
    static readonly IntPtr MessageOnly = new IntPtr(-3);
    // Another program may hold the clipboard for a moment.
    const int SetTries = 10;
    const int SetRetryMs = 100;

    readonly Action<string> copied;
    readonly uint ourProcess = (uint)Process.GetCurrentProcess().Id;

    public ClipboardWatcher(Action<string> copied)
    {
        this.copied = copied;
        CreateHandle(new CreateParams { Parent = MessageOnly });
        if (!Native.AddClipboardFormatListener(Handle)) throw new Win32Exception();
    }

    protected override void WndProc(ref Message m)
    {
        if (m.Msg == WmClipboardUpdate) Changed();
        base.WndProc(ref m);
    }

    void Changed()
    {
        // Putting the Mac's text on the clipboard is heard here too: that is no copy.
        if (SetHere()) return;
        string text;
        try
        {
            if (!Clipboard.ContainsText(TextDataFormat.UnicodeText)) return;
            text = Clipboard.GetText(TextDataFormat.UnicodeText);
        }
        catch (ExternalException) { return; } // another program held it; the next copy is heard
        copied(ClipboardText.ForMac(text));
    }

    bool SetHere()
    {
        IntPtr owner = Native.GetClipboardOwner();
        if (owner == IntPtr.Zero) return false;
        uint process;
        Native.GetWindowThreadProcessId(owner, out process);
        return process == ourProcess;
    }

    public void Put(string macText)
    {
        var data = new DataObject(DataFormats.UnicodeText, ClipboardText.ForWindows(macText));
        // Copied, so the text stays on the clipboard if this program ends.
        try { Clipboard.SetDataObject(data, true, SetTries, SetRetryMs); }
        catch (ExternalException) { }
    }
}

static class Native
{
    public const uint GenericRead = 0x80000000;
    public const uint GenericWrite = 0x40000000;
    public const uint OpenExisting = 3;
    public const uint FileFlagOverlapped = 0x40000000;

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    public static extern SafeFileHandle CreateFile(string name, uint access, uint share, IntPtr security,
        uint disposition, uint flags, IntPtr template);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CancelIoEx(SafeFileHandle file, IntPtr overlapped);

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool AddClipboardFormatListener(IntPtr window);

    [DllImport("user32.dll")]
    public static extern IntPtr GetClipboardOwner();

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
}

static class Program
{
    // One helper a session, however often it is started.
    const string OneASession = @"Local\com.ruxn.guesthouse.clipboard";

    [STAThread]
    static void Main()
    {
        bool first;
        using (var once = new Mutex(true, OneASession, out first))
        {
            if (!first) return;
            var windowThread = new WindowsFormsSynchronizationContext();
            ClipboardWatcher watcher = null;
            var port = new MacPort(text => windowThread.Post(_ => watcher.Put(text), null));
            watcher = new ClipboardWatcher(port.Copied);
            new Thread(port.Run) { IsBackground = true, Name = "Mac port" }.Start();
            Application.Run();
        }
    }
}

}
