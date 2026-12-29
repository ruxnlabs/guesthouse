// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
// A Windows guest probe for AF_HYPERV. Echo a length-prefixed request,
// send its SHA-256 and wait for the host to acknowledge receipt with FIN.
using System;
using System.Runtime.InteropServices;
using System.Security.Cryptography;

class Echo
{
    const int AF_HYPERV = 34, SOCK_STREAM = 1, HV_PROTOCOL_RAW = 1, SD_SEND = 1;
    const string Winsock = "ws2_32.dll";
    static readonly IntPtr Invalid = new IntPtr(-1);

    [StructLayout(LayoutKind.Sequential)]
    struct Address {
        public ushort Family, Reserved;
        public Guid Partition, Service;
    }

    [DllImport(Winsock)] static extern int WSAStartup(ushort version, byte[] info);
    [DllImport(Winsock)] static extern int WSAGetLastError();
    [DllImport(Winsock)] static extern IntPtr socket(int family, int type, int protocol);
    [DllImport(Winsock)] static extern int bind(IntPtr s, ref Address addr, int size);
    [DllImport(Winsock)] static extern int listen(IntPtr s, int backlog);
    [DllImport(Winsock)] static extern IntPtr accept(IntPtr s, IntPtr addr, IntPtr size);
    [DllImport(Winsock)] static extern int connect(IntPtr s, ref Address addr, int size);
    [DllImport(Winsock)] static extern int send(IntPtr s, byte[] data, int length, int flags);
    [DllImport(Winsock)] static extern int recv(IntPtr s, [Out] byte[] data, int length, int flags);
    [DllImport(Winsock)] static extern int shutdown(IntPtr s, int how);
    [DllImport(Winsock)] static extern int closesocket(IntPtr s);

    static int Check(int result, string call)
    {
        if (result < 0) throw new Exception(call + " WSA " + WSAGetLastError());
        return result;
    }

    static IntPtr Open()
    {
        IntPtr s = socket(AF_HYPERV, SOCK_STREAM, HV_PROTOCOL_RAW);
        if (s == Invalid) Check(-1, "socket");
        return s;
    }

    static void Write(IntPtr s, byte[] data, int count)
    {
        while (count != 0) {
            int n = Check(send(s, data, count, 0), "send");
            if (n == 0) throw new Exception("peer closed");
            count -= n;
            if (count != 0) Buffer.BlockCopy(data, n, data, 0, count);
        }
    }

    static void Run(IntPtr s)
    {
        byte[] data = new byte[65536];
        uint count = 0;
        for (int shift = 0; shift < 32; shift += 8) {
            if (Check(recv(s, data, 1, 0), "recv") == 0) throw new Exception("short length");
            count |= (uint)data[0] << shift;
        }
        if (count == 0 || count > (100U << 20)) throw new Exception("invalid request size");
        int remaining = (int)count;
        using (var hash = SHA256.Create()) {
            while (remaining > 0) {
                int n = Check(recv(s, data, Math.Min(data.Length, remaining), 0), "recv");
                if (n == 0) throw new Exception("short request");
                hash.TransformBlock(data, 0, n, data, 0);
                Write(s, data, n);
                remaining -= n;
            }
            hash.TransformFinalBlock(data, 0, 0);
            Write(s, hash.Hash, hash.Hash.Length);
            if (Check(recv(s, data, 1, 0), "recv") != 0) throw new Exception("extra request data");
            Check(shutdown(s, SD_SEND), "shutdown");
            Console.WriteLine("OK {0} {1}", count, BitConverter.ToString(hash.Hash).Replace("-", ""));
        }
    }

    static int Main(string[] args)
    {
        try {
            int connections;
            if (args.Length != 3 || (args[0] != "listen" && args[0] != "connect") ||
                !int.TryParse(args[2], out connections) || connections < 1 || connections > 128)
                throw new Exception("usage: Echo (listen|connect) PORT COUNT (1..128)");
            if (WSAStartup(0x0202, new byte[512]) != 0) throw new Exception("WSAStartup failed");
            bool serve = args[0] == "listen";
            var addr = new Address {
                Family = AF_HYPERV,
                Partition = serve ? Guid.Empty : new Guid("a42e7cda-d03f-480c-9cc2-a4de20abb878"),
                Service = new Guid(uint.Parse(args[1]).ToString("x8") + "-facb-11e6-bd58-64006a7986d3")
            };
            IntPtr listener = Invalid;
            if (serve) {
                listener = Open();
                Check(bind(listener, ref addr, Marshal.SizeOf(addr)), "bind");
                Check(listen(listener, 8), "listen");
                Console.WriteLine("listening");
            }
            for (int i = 0; i < connections; ++i) {
                IntPtr s = serve ? accept(listener, IntPtr.Zero, IntPtr.Zero) : Open();
                if (s == Invalid) Check(-1, "accept");
                try {
                    if (!serve) Check(connect(s, ref addr, Marshal.SizeOf(addr)), "connect");
                    Run(s);
                } finally {
                    closesocket(s);
                }
            }
            if (serve) closesocket(listener);
            return 0;
        } catch (Exception e) {
            Console.WriteLine("ERROR " + e.Message);
            return 1;
        }
    }
}
