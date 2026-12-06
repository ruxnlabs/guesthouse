// What the session broker (session-broker.cs) asks Windows: pipes made with their rules and who is at
// the other end of one, and the sessions, who is signed in to each, which is at the console, and
// starting a program in one as its user. C# 5, as the compiler that ships with Windows speaks no more.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

namespace Guesthouse
{
    static class PipeNative
    {
        const uint AccessDuplex = 0x3;
        const uint FirstInstance = 0x80000;
        const uint Overlapped = 0x40000000;
        const uint RejectRemote = 0x8;
        const uint Unlimited = 255;
        const int Buffer = 64 * 1024;
        const uint TokenQuery = 0x8;
        const int TokenUser = 1;
        const int TokenStatistics = 10;
        // TOKEN_STATISTICS is two LUIDs, the token's and its logon's, then more.
        const int StatisticsSize = 64;
        const int LogonAt = 8;

        [StructLayout(LayoutKind.Sequential)]
        struct SecurityAttributes
        {
            public int Length;
            public IntPtr Descriptor;
            public bool Inherit;
        }

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern SafePipeHandle CreateNamedPipeW(string name, uint openMode, uint pipeMode, uint instances, int outBuffer, int inBuffer, uint timeout, ref SecurityAttributes security);

        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string sddl, int revision, out IntPtr descriptor, IntPtr size);

        [DllImport("kernel32.dll")]
        static extern IntPtr LocalFree(IntPtr memory);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool GetNamedPipeClientSessionId(SafePipeHandle pipe, out uint session);

        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool ImpersonateNamedPipeClient(SafePipeHandle pipe);

        [DllImport("advapi32.dll")]
        static extern bool RevertToSelf();

        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool OpenThreadToken(IntPtr thread, uint access, bool asSelf, out IntPtr token);

        [DllImport("kernel32.dll")]
        static extern IntPtr GetCurrentThread();

        [DllImport("kernel32.dll")]
        public static extern bool CloseHandle(IntPtr handle);

        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool GetTokenInformation(IntPtr token, int kind, IntPtr information, int size, out int needed);

        // An instance of the pipe with these rules; the first with FILE_FLAG_FIRST_PIPE_INSTANCE,
        // which fails if any program has the name already.
        public static NamedPipeServerStream Make(string name, string sddl, bool first)
        {
            IntPtr descriptor;
            if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, 1, out descriptor, IntPtr.Zero))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            try
            {
                var security = new SecurityAttributes();
                security.Length = Marshal.SizeOf(typeof(SecurityAttributes));
                security.Descriptor = descriptor;
                uint mode = AccessDuplex | Overlapped | (first ? FirstInstance : 0);
                SafePipeHandle handle = CreateNamedPipeW(@"\\.\pipe\" + name, mode, RejectRemote, Unlimited, Buffer, Buffer, 0, ref security);
                if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error());
                return new NamedPipeServerStream(PipeDirection.InOut, true, false, handle);
            }
            finally
            {
                LocalFree(descriptor);
            }
        }

        // The account of the process at the other end, through its token, which a pipe has after
        // the server has read from it.
        public static string ClientSid(SafePipeHandle pipe)
        {
            if (!ImpersonateNamedPipeClient(pipe)) return null;
            IntPtr token;
            bool opened;
            try
            {
                opened = OpenThreadToken(GetCurrentThread(), TokenQuery, true, out token);
            }
            finally
            {
                RevertToSelf();
            }
            if (!opened) return null;
            try
            {
                return TokenSid(token);
            }
            finally
            {
                CloseHandle(token);
            }
        }

        public static string TokenSid(IntPtr token)
        {
            int size;
            GetTokenInformation(token, TokenUser, IntPtr.Zero, 0, out size);
            if (size <= 0) return null;
            IntPtr information = Marshal.AllocHGlobal(size);
            try
            {
                if (!GetTokenInformation(token, TokenUser, information, size, out size)) return null;
                return new SecurityIdentifier(Marshal.ReadIntPtr(information)).Value;
            }
            finally
            {
                Marshal.FreeHGlobal(information);
            }
        }

        // The logon a token is of, which a sign-in has new.
        public static long TokenLogon(IntPtr token)
        {
            IntPtr information = Marshal.AllocHGlobal(StatisticsSize);
            try
            {
                int size;
                if (!GetTokenInformation(token, TokenStatistics, information, StatisticsSize, out size)) return 0;
                return Marshal.ReadInt64(information, LogonAt);
            }
            finally
            {
                Marshal.FreeHGlobal(information);
            }
        }
    }

    static class SessionNative
    {
        const int UserName = 5;
        const int DomainName = 7;
        const uint UnicodeEnvironment = 0x400;
        static readonly string[] States = { "active", "connected", "connect-query", "shadow", "disconnected", "idle", "listen", "reset", "down", "init" };

        public struct Entry
        {
            public int Id;
            public string State;
            public string User;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        struct SessionInfo
        {
            public int SessionId;
            public string StationName;
            public int State;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        struct StartupInfo
        {
            public int Size;
            public string Reserved;
            public string Desktop;
            public string Title;
            public int X, Y, Width, Height, Columns, Rows, Fill, Flags;
            public short Show, Reserved2Size;
            public IntPtr Reserved2, Input, Output, Error;
        }

        [StructLayout(LayoutKind.Sequential)]
        struct ProcessInformation
        {
            public IntPtr Process, Thread;
            public int ProcessId, ThreadId;
        }

        [DllImport("wtsapi32.dll", SetLastError = true)]
        static extern bool WTSQueryUserToken(int session, out IntPtr token);

        [DllImport("kernel32.dll")]
        static extern int WTSGetActiveConsoleSessionId();

        [DllImport("wtsapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool WTSEnumerateSessionsW(IntPtr server, int reserved, int version, out IntPtr sessions, out int count);

        [DllImport("wtsapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool WTSQuerySessionInformationW(IntPtr server, int session, int kind, out IntPtr buffer, out int size);

        [DllImport("wtsapi32.dll")]
        static extern void WTSFreeMemory(IntPtr memory);

        [DllImport("userenv.dll", SetLastError = true)]
        static extern bool CreateEnvironmentBlock(out IntPtr environment, IntPtr token, bool inherit);

        [DllImport("userenv.dll")]
        static extern bool DestroyEnvironmentBlock(IntPtr environment);

        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool CreateProcessAsUserW(IntPtr token, string application, StringBuilder commandLine, IntPtr processSecurity,
            IntPtr threadSecurity, bool inherit, uint flags, IntPtr environment, string folder, ref StartupInfo startup, out ProcessInformation started);

        public static int ConsoleSession()
        {
            return WTSGetActiveConsoleSessionId();
        }

        // The account signed in to a session and its logon, by Windows' own token for it; false when
        // nobody is.
        public static bool User(int session, out string sid, out long logon)
        {
            sid = null;
            logon = 0;
            if (session < 0) return false;
            IntPtr token;
            if (!WTSQueryUserToken(session, out token)) return false;
            try
            {
                sid = PipeNative.TokenSid(token);
                logon = PipeNative.TokenLogon(token);
                return sid != null;
            }
            finally
            {
                PipeNative.CloseHandle(token);
            }
        }

        // Starts a program in a session, as its user with that user's ordinary rights, on the user's
        // desktop, as Windows starts what the Run key names. Null when it started, or why not.
        public static string Launch(int session, string program)
        {
            IntPtr token;
            if (!WTSQueryUserToken(session, out token)) return "no one is signed in to it, error " + Marshal.GetLastWin32Error();
            IntPtr environment = IntPtr.Zero;
            try
            {
                // Without the user's own environment the helper would have the service's, SYSTEM's.
                if (!CreateEnvironmentBlock(out environment, token, false))
                {
                    environment = IntPtr.Zero;
                    return "no environment of the user's, error " + Marshal.GetLastWin32Error();
                }
                var startup = new StartupInfo();
                startup.Size = Marshal.SizeOf(typeof(StartupInfo));
                startup.Desktop = @"winsta0\default";
                ProcessInformation started;
                var line = new StringBuilder("\"" + program + "\"");
                if (!CreateProcessAsUserW(token, program, line, IntPtr.Zero, IntPtr.Zero, false, UnicodeEnvironment, environment,
                    Path.GetDirectoryName(program), ref startup, out started))
                {
                    return "error " + Marshal.GetLastWin32Error();
                }
                PipeNative.CloseHandle(started.Thread);
                PipeNative.CloseHandle(started.Process);
                return null;
            }
            finally
            {
                if (environment != IntPtr.Zero) DestroyEnvironmentBlock(environment);
                PipeNative.CloseHandle(token);
            }
        }

        public static string AccountName(string sid)
        {
            try
            {
                return new SecurityIdentifier(sid).Translate(typeof(NTAccount)).Value;
            }
            catch (Exception)
            {
                return sid;
            }
        }

        public static List<Entry> List()
        {
            var found = new List<Entry>();
            IntPtr sessions;
            int count;
            if (!WTSEnumerateSessionsW(IntPtr.Zero, 0, 1, out sessions, out count)) return found;
            try
            {
                int size = Marshal.SizeOf(typeof(SessionInfo));
                for (int i = 0; i < count; i++)
                {
                    var info = (SessionInfo)Marshal.PtrToStructure(new IntPtr(sessions.ToInt64() + i * size), typeof(SessionInfo));
                    string user = Query(info.SessionId, UserName);
                    string domain = Query(info.SessionId, DomainName);
                    var entry = new Entry();
                    entry.Id = info.SessionId;
                    entry.State = info.State >= 0 && info.State < States.Length ? States[info.State] : info.State.ToString();
                    entry.User = string.IsNullOrEmpty(user) ? "" : (string.IsNullOrEmpty(domain) ? user : domain + "\\" + user);
                    found.Add(entry);
                }
            }
            finally
            {
                WTSFreeMemory(sessions);
            }
            return found;
        }

        static string Query(int session, int kind)
        {
            IntPtr buffer;
            int size;
            if (!WTSQuerySessionInformationW(IntPtr.Zero, session, kind, out buffer, out size)) return "";
            try
            {
                return Marshal.PtrToStringUni(buffer);
            }
            finally
            {
                WTSFreeMemory(buffer);
            }
        }
    }
}
