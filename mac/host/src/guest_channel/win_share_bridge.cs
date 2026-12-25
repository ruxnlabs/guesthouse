using System;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Threading;
using Microsoft.Win32.SafeHandles;

public static class GhShareBridge {
    public const int LoopbackPort = 41980;
    const byte FRAME_OPEN = 1;
    const byte FRAME_DATA = 2;
    const byte FRAME_CLOSE = 3;
    const byte FRAME_RESET = 4;
    const byte FRAME_PING = 5;
    const byte FRAME_PONG = 6;
    const int HEADER_LEN = 9;
    const int MAX_PAYLOAD = 256 * 1024;
    const int MAX_CONNS = 64;
    const uint GENERIC_READ = 0x80000000;
    const uint GENERIC_WRITE = 0x40000000;
    const uint OPEN_EXISTING = 3;
    const uint FILE_FLAG_OVERLAPPED = 0x40000000;

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sec, uint disp, uint flags, IntPtr tmpl);

    static int started = 0;

    public static void StartBackground() {
        if (Interlocked.Exchange(ref started, 1) != 0) return;
        Thread t = new Thread(RunLoop);
        t.IsBackground = true;
        t.Start();
    }

    static FileStream OpenShareDevice() {
        foreach (string path in new string[] { @"\\.\KosmShare", @"\\.\Global\com.ruxn.guesthouse.share" }) {
            SafeFileHandle h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, IntPtr.Zero);
            if (!h.IsInvalid) return new FileStream(h, FileAccess.ReadWrite, 1, true);
            h.Dispose();
        }
        return null;
    }

    static void WriteFrame(FileStream dev, object writeLock, byte kind, uint connId, byte[] data, int count) {
        byte[] hdr = new byte[HEADER_LEN];
        hdr[0] = kind;
        hdr[1] = (byte)(connId & 0xFF);
        hdr[2] = (byte)((connId >> 8) & 0xFF);
        hdr[3] = (byte)((connId >> 16) & 0xFF);
        hdr[4] = (byte)((connId >> 24) & 0xFF);
        hdr[5] = (byte)(count & 0xFF);
        hdr[6] = (byte)((count >> 8) & 0xFF);
        hdr[7] = (byte)((count >> 16) & 0xFF);
        hdr[8] = (byte)((count >> 24) & 0xFF);
        lock (writeLock) {
            dev.Write(hdr, 0, HEADER_LEN);
            if (count > 0) dev.Write(data, 0, count);
            dev.Flush();
        }
    }

    static bool ReadExact(FileStream dev, byte[] buf, int count) {
        int off = 0;
        while (off < count) {
            int n = dev.Read(buf, off, count - off);
            if (n <= 0) {
                if (off == 0) { Thread.Sleep(50); continue; }
                return false;
            }
            off += n;
        }
        return true;
    }

    static void RunLoop() {
        TcpListener listener = null;
        while (true) {
            FileStream dev = null;
            Thread acceptThread = null;
            Dictionary<uint, TcpClient> conns = new Dictionary<uint, TcpClient>();
            object connsLock = new object();
            object writeLock = new object();
            bool alive = true;
            try {
                dev = OpenShareDevice();
                if (dev == null) {
                    Thread.Sleep(2000);
                    continue;
                }
                if (listener == null) {
                    listener = new TcpListener(IPAddress.Loopback, LoopbackPort);
                    listener.Start(64);
                }
                uint nextId = 1;
                FileStream sessionDev = dev;
                acceptThread = new Thread(delegate() {
                    while (alive) {
                        TcpClient client = null;
                        try {
                            if (!listener.Pending()) { Thread.Sleep(10); continue; }
                            client = listener.AcceptTcpClient();
                            client.NoDelay = true;
                            uint id;
                            lock (connsLock) {
                                if (!alive || conns.Count >= MAX_CONNS) { client.Close(); continue; }
                                id = nextId++;
                                if (id == 0) id = nextId++;
                                conns[id] = client;
                            }
                            WriteFrame(sessionDev, writeLock, FRAME_OPEN, id, null, 0);
                            uint cid = id;
                            TcpClient c = client;
                            Thread pump = new Thread(delegate() {
                                byte[] buf = new byte[65536];
                                try {
                                    NetworkStream ns = c.GetStream();
                                    while (alive) {
                                        int n = ns.Read(buf, 0, buf.Length);
                                        if (n <= 0) {
                                            WriteFrame(sessionDev, writeLock, FRAME_CLOSE, cid, null, 0);
                                            break;
                                        }
                                        WriteFrame(sessionDev, writeLock, FRAME_DATA, cid, buf, n);
                                    }
                                } catch {
                                    try { WriteFrame(sessionDev, writeLock, FRAME_RESET, cid, null, 0); } catch {}
                                } finally {
                                    lock (connsLock) { conns.Remove(cid); }
                                    try { c.Close(); } catch {}
                                }
                            });
                            pump.IsBackground = true;
                            pump.Start();
                        } catch {
                            if (client != null) { try { client.Close(); } catch {} }
                            if (!alive) break;
                            Thread.Sleep(50);
                        }
                    }
                });
                acceptThread.IsBackground = true;
                acceptThread.Start();

                byte[] hdr = new byte[HEADER_LEN];
                byte[] payload = new byte[MAX_PAYLOAD];
                while (alive) {
                    if (!ReadExact(dev, hdr, HEADER_LEN)) break;
                    byte kind = hdr[0];
                    uint cid = (uint)(hdr[1] | (hdr[2] << 8) | (hdr[3] << 16) | (hdr[4] << 24));
                    int len = hdr[5] | (hdr[6] << 8) | (hdr[7] << 16) | (hdr[8] << 24);
                    if (len < 0 || len > MAX_PAYLOAD) break;
                    if (len > 0 && !ReadExact(dev, payload, len)) break;
                    if (kind == FRAME_PING) {
                        WriteFrame(dev, writeLock, FRAME_PONG, 0, null, 0);
                        continue;
                    }
                    if (kind == FRAME_PONG) continue;
                    TcpClient target = null;
                    lock (connsLock) { conns.TryGetValue(cid, out target); }
                    if (target == null) continue;
                    if (kind == FRAME_DATA) {
                        try {
                            if (len > 0) target.GetStream().Write(payload, 0, len);
                        } catch {
                            lock (connsLock) { conns.Remove(cid); }
                            try { target.Close(); } catch {}
                        }
                    } else if (kind == FRAME_CLOSE) {
                        try { target.Client.Shutdown(SocketShutdown.Send); } catch {}
                        lock (connsLock) { conns.Remove(cid); }
                    } else if (kind == FRAME_RESET) {
                        lock (connsLock) { conns.Remove(cid); }
                        try { target.Close(); } catch {}
                    }
                }
            } catch {
            } finally {
                alive = false;
                if (acceptThread != null) { try { acceptThread.Join(500); } catch {} }
                lock (connsLock) {
                    foreach (TcpClient c in conns.Values) { try { c.Close(); } catch {} }
                    conns.Clear();
                }
                if (dev != null) { try { dev.Dispose(); } catch {} }
                Thread.Sleep(1000);
            }
        }
    }
}
