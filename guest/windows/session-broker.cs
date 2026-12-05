// The agent's way into the users' sessions, in the agent's service. Each session has a helper of its
// own, session-helper.cs, which Windows starts at sign-in for whoever signs in and which runs as that
// user. Helpers connect to the session pipe; the agent, which runs as SYSTEM, asks on the control pipe
// for something to run in a session, and the service passes that on to the session's helper and its
// answer back. guest-tools.ps1 compiles this with agent-service.cs.
//
// The session pipe is open to anyone signed in, so whom it serves is settled by Windows and not by
// what a helper says: the session Windows records for the connection, and the account of the
// connecting process, which has to be the one signed in to that session. A helper is only ever sent
// work; nothing a helper says makes the service do anything but pass its answer on. The control pipe
// is SYSTEM's alone. Both pipes are made by the service with SYSTEM as their owner, the first instance
// with FILE_FLAG_FIRST_PIPE_INSTANCE, and another instance is made before one is served, so the names
// stay the service's; a helper and the agent each check that owner before they say anything.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

namespace Guesthouse
{
    public sealed class SessionBroker
    {
        public const string SessionPipe = "GuesthouseSession";
        public const string ControlPipe = "GuesthouseControl";
        // SYSTEM owns both and may do anything with them. Interactive users may read and write the
        // session pipe (FILE_GENERIC_READ | FILE_WRITE_DATA) and not make an instance of it, which for
        // a pipe is appending to it. The protection keeps rules from above out.
        public const string SessionSecurity = "O:SYG:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;IU)";
        public const string ControlSecurity = "O:SYG:SYD:P(A;;GA;;;SY)";
        public const string SystemSid = "S-1-5-18";
        // The script the service has a helper run when it first connects at a sign-in.
        public const string SignInScript = "sign-in.ps1";
        // How long a helper or the agent has to send its first line, and the most one may be.
        const int FirstLineMs = 10000;
        const int MostLine = 8 << 20;
        // How many of the agent's requests are served at once.
        const int MostControl = 16;
        const int SignInMs = 120000;
        const int AgainMs = 2000;

        readonly string program;
        readonly string data;
        readonly Action<string> log;
        readonly object gate = new object();
        readonly Dictionary<int, HelperLink> helpers = new Dictionary<int, HelperLink>();
        readonly List<Thread> listeners = new List<Thread>();
        volatile bool stopping;
        int controlServed;

        public SessionBroker(string programFolder, string dataFolder, Action<string> log)
        {
            program = programFolder;
            data = dataFolder;
            this.log = log;
        }

        public void Start()
        {
            Listen(SessionPipe, SessionSecurity, ServeHelper);
            Listen(ControlPipe, ControlSecurity, ServeControl);
        }

        public void Stop()
        {
            stopping = true;
            // A listener waits in ConnectNamedPipe; a connection of our own lets it see it should end.
            foreach (string name in new[] { SessionPipe, ControlPipe })
            {
                try
                {
                    using (var poke = new NamedPipeClientStream(".", name, PipeDirection.InOut))
                    {
                        poke.Connect(500);
                    }
                }
                catch (Exception)
                {
                }
            }
            lock (gate)
            {
                foreach (HelperLink link in helpers.Values) link.Close();
                helpers.Clear();
            }
        }

        void Listen(string name, string security, Action<NamedPipeServerStream> serve)
        {
            var thread = new Thread(delegate () { ListenLoop(name, security, serve); });
            thread.IsBackground = true;
            thread.Start();
            listeners.Add(thread);
        }

        void ListenLoop(string name, string security, Action<NamedPipeServerStream> serve)
        {
            NamedPipeServerStream waiting = null;
            bool said = false;
            while (!stopping)
            {
                try
                {
                    if (waiting == null) waiting = PipeNative.Make(name, security, true);
                    said = false;
                    waiting.WaitForConnection();
                    // The next one is there before this one is served, so the name stays ours.
                    NamedPipeServerStream connected = waiting;
                    waiting = PipeNative.Make(name, security, false);
                    if (stopping)
                    {
                        connected.Dispose();
                        break;
                    }
                    var worker = new Thread(delegate () { Serve(connected, serve); });
                    worker.IsBackground = true;
                    worker.Start();
                }
                catch (Exception e)
                {
                    if (waiting != null) waiting.Dispose();
                    waiting = null;
                    // A name someone else took first can't be made ours; the pipe is tried again.
                    if (!said) log("the pipe " + name + " could not be made: " + e.Message);
                    said = true;
                    Thread.Sleep(AgainMs);
                }
            }
            if (waiting != null) waiting.Dispose();
        }

        void Serve(NamedPipeServerStream pipe, Action<NamedPipeServerStream> serve)
        {
            try
            {
                serve(pipe);
            }
            catch (Exception e)
            {
                log("a connection ended: " + e.Message);
                pipe.Dispose();
            }
        }

        // A helper: its first line, then whom it is, by Windows' word, and from then on its answers.
        void ServeHelper(NamedPipeServerStream pipe)
        {
            var reader = new LineReader(pipe, MostLine);
            string hello = reader.ReadLine(FirstLineMs);
            int session;
            string sid;
            string why = Identify(pipe, hello, out session, out sid);
            string user = SessionNative.SessionUserSid(session);
            if (why == null && (user == null || !string.Equals(user, sid, StringComparison.OrdinalIgnoreCase)))
            {
                why = "its account isn't the one signed in to session " + session;
            }
            if (why != null)
            {
                log("a helper was turned away: " + why);
                pipe.Dispose();
                return;
            }
            var link = new HelperLink(session, sid, pipe, reader);
            HelperLink before;
            lock (gate)
            {
                helpers.TryGetValue(session, out before);
                helpers[session] = link;
            }
            if (before != null) before.Close();
            log(string.Format("the helper of session {0} connected ({1})", session, Protocol.Word(hello, 1)));
            // On a PC, with no serial controller, nothing is run at a sign-in.
            if (Protocol.Word(hello, 1) == "first" && Native.SerialControllerHere() == 1) RunSignIn(link);
            link.Pump();
            lock (gate)
            {
                HelperLink now;
                if (helpers.TryGetValue(session, out now) && now == link) helpers.Remove(session);
            }
            log(string.Format("the helper of session {0} went", session));
        }

        // Says why a connection can't be served, or null: no line, or no session or account to be had.
        static string Identify(NamedPipeServerStream pipe, string first, out int session, out string sid)
        {
            session = -1;
            sid = null;
            if (first == null) return "it said nothing";
            uint found;
            if (!PipeNative.GetNamedPipeClientSessionId(pipe.SafePipeHandle, out found)) return "Windows didn't say its session";
            session = (int)found;
            sid = PipeNative.ClientSid(pipe.SafePipeHandle);
            if (sid == null) return "Windows didn't say its account";
            return null;
        }

        void RunSignIn(HelperLink link)
        {
            string script = Path.Combine(program, SignInScript);
            if (!File.Exists(script)) return;
            var thread = new Thread(delegate ()
            {
                Reply reply = link.Ask("run " + SignInMs + " " + Protocol.FileArguments(script) + " -", SignInMs + 5000);
                string said = reply == null ? "no answer" : reply.Output.Trim();
                string line = string.Format("{0} session {1}: {2}", DateTime.Now.ToString("s"), link.Session, said);
                Logs.Append(Path.Combine(Path.Combine(data, "cap"), "sign-in.log"), line);
            });
            thread.IsBackground = true;
            thread.Start();
        }

        // The agent: one request, its answer, and the connection ends.
        void ServeControl(NamedPipeServerStream pipe)
        {
            using (pipe)
            {
                if (Interlocked.Increment(ref controlServed) > MostControl)
                {
                    Interlocked.Decrement(ref controlServed);
                    return;
                }
                try
                {
                    var reader = new LineReader(pipe, MostLine);
                    string line = reader.ReadLine(FirstLineMs);
                    int session;
                    string sid;
                    string why = Identify(pipe, line, out session, out sid);
                    if (why == null && sid != SystemSid) why = "it isn't SYSTEM";
                    if (why != null)
                    {
                        log("a request was turned away: " + why);
                        return;
                    }
                    string answer = Answer(line);
                    byte[] bytes = Encoding.UTF8.GetBytes(answer + "\n");
                    pipe.Write(bytes, 0, bytes.Length);
                    pipe.Flush();
                    pipe.WaitForPipeDrain();
                }
                finally
                {
                    Interlocked.Decrement(ref controlServed);
                }
            }
        }

        string Answer(string line)
        {
            Request request = Protocol.Parse(line);
            if (request == null) return "refused";
            if (request.Verb == "sessions") return Sessions();
            if (request.Verb == "quit") return "quit " + Everyone("quit", 5000);
            if (request.Verb == "stop") return "stopped " + Everyone(request.Command, request.Wait + 5000);
            HelperLink target = Target(request.Target);
            if (target == null) return "none";
            return Relay(target, request.Command, request.Wait + 5000);
        }

        // Sends every helper the same command, and says how many answered.
        int Everyone(string command, int waitMs)
        {
            List<HelperLink> all;
            lock (gate) all = new List<HelperLink>(helpers.Values);
            int answered = 0;
            foreach (HelperLink link in all)
            {
                if (link.Ask(command, waitMs) != null) answered++;
            }
            return answered;
        }

        string Relay(HelperLink link, string command, int waitMs)
        {
            Reply reply = link.Ask(command, waitMs);
            if (reply == null) return "lost";
            return string.Format("ok {0} {1} {2} {3}", link.Session, Protocol.Encode(SessionNative.AccountName(link.Sid)), reply.Code,
                Protocol.Encode(reply.Output));
        }

        // The helper of the session the host means: a number names one, and "console" the one at
        // Windows' console, or, with nobody there, the helper of the lowest-numbered session someone
        // is using, as by Remote Desktop, before one that was left disconnected.
        HelperLink Target(string which)
        {
            lock (gate)
            {
                var sessions = new List<int>(helpers.Keys);
                var active = new List<int>();
                foreach (SessionNative.Entry entry in SessionNative.List())
                {
                    if (entry.State == "active") active.Add(entry.Id);
                }
                int chosen = Protocol.Choose(which, sessions, active, SessionNative.ConsoleSession());
                HelperLink link;
                return chosen >= 0 && helpers.TryGetValue(chosen, out link) ? link : null;
            }
        }

        // One line a session that has someone in it: its number, state, account, whether it is at
        // the console and whether its helper is connected, tab apart.
        string Sessions()
        {
            var lines = new StringBuilder("sessions");
            int console = SessionNative.ConsoleSession();
            foreach (SessionNative.Entry entry in SessionNative.List())
            {
                if (string.IsNullOrEmpty(entry.User)) continue;
                bool helped;
                lock (gate) helped = helpers.ContainsKey(entry.Id);
                lines.Append('\n').Append(string.Join("\t", new[] {
                    entry.Id.ToString(), entry.State, entry.User,
                    entry.Id == console ? "console" : "-", helped ? "helper" : "-" }));
            }
            return lines.ToString();
        }
    }

    // One of the agent's requests: what it asks, of which session, the command for the helper, and how
    // long the helper may take.
    public sealed class Request
    {
        public string Verb;
        public string Target;
        public string Command;
        public int Wait;
    }

    // What travels on both pipes: a line of words, with anything that may have spaces or any bytes in
    // it in Base64.
    public static class Protocol
    {
        // How long a helper has to start something.
        const int StartMs = 25000;

        // The agent's request, or null for one this doesn't take:
        //   sessions | quit
        //   run TARGET MS ARGUMENTS INPUT    a script in a session, for up to MS
        //   start TARGET NAME ARGUMENTS INPUT    one that goes on running, by a name
        //   stop NAME MS    those of that name in every session, each after MS of grace
        // and the command it makes for a helper, which gets its number when it is sent.
        public static Request Parse(string line)
        {
            string[] words = (line ?? "").Split(' ');
            var request = new Request();
            request.Verb = words[0];
            int wait;
            if ((request.Verb == "sessions" || request.Verb == "quit") && words.Length == 1) return request;
            if (request.Verb == "stop" && words.Length == 3 && IsName(words[1]) && int.TryParse(words[2], out wait) && wait >= 0)
            {
                request.Command = "stop " + words[1] + " " + wait;
                request.Wait = wait;
                return request;
            }
            if (words.Length != 5 || !IsWord(words[3]) || !IsWord(words[4])) return null;
            request.Target = words[1];
            if (request.Verb == "start" && IsName(words[2]))
            {
                request.Command = "start " + words[2] + " " + words[3] + " " + words[4];
                request.Wait = StartMs;
                return request;
            }
            if (request.Verb == "run" && int.TryParse(words[2], out wait) && wait >= 0)
            {
                request.Command = "run " + wait + " " + words[3] + " " + words[4];
                request.Wait = wait;
                return request;
            }
            return null;
        }

        static bool IsName(string word)
        {
            if (word.Length == 0 || word.Length > 64) return false;
            foreach (char letter in word)
            {
                if (!char.IsLetterOrDigit(letter) && letter != '-') return false;
            }
            return true;
        }

        // Base64, or a dash for nothing.
        static bool IsWord(string word)
        {
            return word == "-" || (word.Length > 0 && Decode(word) != null);
        }

        public static string Encode(string text)
        {
            return Convert.ToBase64String(Encoding.UTF8.GetBytes(text ?? ""));
        }

        public static string Decode(string text)
        {
            try
            {
                return Encoding.UTF8.GetString(Convert.FromBase64String(text ?? ""));
            }
            catch (FormatException)
            {
                return null;
            }
        }

        public static string Word(string line, int index)
        {
            if (line == null) return "";
            string[] words = line.Split(' ');
            return index < words.Length ? words[index] : "";
        }

        // PowerShell's arguments to run a file with, in Base64.
        public static string FileArguments(string file)
        {
            return Encode("-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"" + file + "\"");
        }

        // The session asked for, from those with a helper: a number names itself, if it has one;
        // "console" names the console's, or else the lowest that someone is using, as by Remote
        // Desktop, or else the lowest. -1 when there is none.
        public static int Choose(string which, List<int> withHelper, List<int> active, int console)
        {
            int named;
            if (int.TryParse(which, out named)) return withHelper.Contains(named) ? named : -1;
            if (which != "console" || withHelper.Count == 0) return -1;
            if (withHelper.Contains(console)) return console;
            int lowest = int.MaxValue, lowestActive = int.MaxValue;
            foreach (int session in withHelper)
            {
                lowest = Math.Min(lowest, session);
                if (active.Contains(session)) lowestActive = Math.Min(lowestActive, session);
            }
            return lowestActive != int.MaxValue ? lowestActive : lowest;
        }
    }

    public sealed class Reply
    {
        public int Code;
        public string Output;
    }

    // A connected helper: commands go out with a number, and each answer comes back with its own.
    sealed class HelperLink
    {
        public readonly int Session;
        public readonly string Sid;
        readonly NamedPipeServerStream pipe;
        readonly LineReader reader;
        readonly object writing = new object();
        readonly Dictionary<int, Waiting> waiting = new Dictionary<int, Waiting>();
        int next;
        volatile bool closed;

        sealed class Waiting
        {
            public readonly ManualResetEvent Done = new ManualResetEvent(false);
            public Reply Reply;
        }

        public HelperLink(int session, string sid, NamedPipeServerStream pipe, LineReader reader)
        {
            Session = session;
            Sid = sid;
            this.pipe = pipe;
            this.reader = reader;
        }

        // Sends a command, VERB REST as VERB ID REST, and waits for its answer: null when none comes in
        // time or the helper goes.
        public Reply Ask(string command, int waitMs)
        {
            var wait = new Waiting();
            int id;
            lock (waiting)
            {
                if (closed) return null;
                id = ++next;
                waiting[id] = wait;
            }
            try
            {
                int space = command.IndexOf(' ');
                string line = space < 0 ? command + " " + id : command.Substring(0, space) + " " + id + command.Substring(space);
                byte[] bytes = Encoding.UTF8.GetBytes(line + "\n");
                lock (writing)
                {
                    pipe.Write(bytes, 0, bytes.Length);
                    pipe.Flush();
                }
                wait.Done.WaitOne(waitMs);
                return wait.Reply;
            }
            catch (Exception)
            {
                return null;
            }
            finally
            {
                lock (waiting) waiting.Remove(id);
            }
        }

        // Reads answers until the helper goes: "done ID CODE OUTPUT".
        public void Pump()
        {
            while (true)
            {
                string line;
                try
                {
                    line = reader.ReadLine(Timeout.Infinite);
                }
                catch (Exception)
                {
                    line = null;
                }
                if (line == null) break;
                string[] words = line.Split(' ');
                int id, code;
                if (words.Length != 4 || words[0] != "done" || !int.TryParse(words[1], out id) || !int.TryParse(words[2], out code)) continue;
                string output = Protocol.Decode(words[3]);
                lock (waiting)
                {
                    Waiting wait;
                    if (!waiting.TryGetValue(id, out wait)) continue;
                    wait.Reply = new Reply { Code = code, Output = output ?? "" };
                    wait.Done.Set();
                }
            }
            Close();
        }

        public void Close()
        {
            lock (waiting)
            {
                if (closed) return;
                closed = true;
                foreach (Waiting wait in waiting.Values) wait.Done.Set();
            }
            try
            {
                pipe.Dispose();
            }
            catch (Exception)
            {
            }
        }
    }

    // Lines from a pipe, each up to a limit, with a wait for the first one.
    public sealed class LineReader
    {
        readonly Stream stream;
        readonly int most;
        readonly byte[] buffer = new byte[64 * 1024];
        int have;
        int at;

        public LineReader(Stream stream, int most)
        {
            this.stream = stream;
            this.most = most;
        }

        // The next line, or null once the other end has gone, the line is too long, or nothing
        // came within the wait.
        public string ReadLine(int waitMs)
        {
            var line = new MemoryStream();
            while (true)
            {
                if (at == have)
                {
                    at = 0;
                    have = ReadSome(waitMs);
                    if (have <= 0) return null;
                }
                int end = Array.IndexOf(buffer, (byte)'\n', at, have - at);
                int upTo = end < 0 ? have : end;
                line.Write(buffer, at, upTo - at);
                if (line.Length > most) return null;
                at = end < 0 ? have : end + 1;
                if (end >= 0) return Encoding.UTF8.GetString(line.ToArray()).TrimEnd('\r');
            }
        }

        int ReadSome(int waitMs)
        {
            if (waitMs == Timeout.Infinite) return stream.Read(buffer, 0, buffer.Length);
            var read = stream.BeginRead(buffer, 0, buffer.Length, null, null);
            if (!read.AsyncWaitHandle.WaitOne(waitMs))
            {
                stream.Dispose();
                return -1;
            }
            return stream.EndRead(read);
        }
    }

    public static class Logs
    {
        const int MostBytes = 256 * 1024;
        static readonly object gate = new object();

        // Adds a line, after cutting the file to its newer half once it has grown past the most.
        public static void Append(string file, string line)
        {
            lock (gate)
            {
                try
                {
                    Directory.CreateDirectory(Path.GetDirectoryName(file));
                    var info = new FileInfo(file);
                    if (info.Exists && info.Length > MostBytes)
                    {
                        string text = File.ReadAllText(file);
                        File.WriteAllText(file, text.Substring(text.Length / 2));
                    }
                    File.AppendAllText(file, line + "\r\n", Encoding.UTF8);
                }
                catch (Exception)
                {
                }
            }
        }
    }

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
    }

    static class SessionNative
    {
        const int UserName = 5;
        const int DomainName = 7;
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

        public static int ConsoleSession()
        {
            return WTSGetActiveConsoleSessionId();
        }

        // The account signed in to a session, by Windows' own token for it; null when nobody is.
        public static string SessionUserSid(int session)
        {
            if (session < 0) return null;
            IntPtr token;
            if (!WTSQueryUserToken(session, out token)) return null;
            try
            {
                return PipeNative.TokenSid(token);
            }
            finally
            {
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
