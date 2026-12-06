// The session broker's pipes (session-broker.cs): the endpoints it listens on and where it tells their
// names, what the agent may ask on the control pipe, a link to a session's helper, how lines are read
// and written with deadlines, and the service's logs. C# 5, as the compiler that ships with Windows
// speaks no more.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Text;
using System.Threading;
using Microsoft.Win32;

namespace Guesthouse
{
    // A pipe the service listens on: the first instance, made when this is, then one more before each
    // that connects is served, so the name is never without one. Each connection is served by a thread
    // of its own, up to the most at once; one past that is let go at once.
    sealed class Endpoint
    {
        const int AgainMs = 2000;
        public readonly string Name;
        readonly string security;
        readonly int most;
        readonly Action<NamedPipeServerStream, Action> serve;
        readonly Action<string> log;
        volatile bool stopping;
        int busy;

        public Endpoint(string name, string security, int most, Action<NamedPipeServerStream, Action> serve, Action<string> log)
        {
            Name = name;
            this.security = security;
            this.most = most;
            this.serve = serve;
            this.log = log;
            NamedPipeServerStream first = PipeNative.Make(name, security, true);
            var thread = new Thread(delegate () { Listen(first); });
            thread.IsBackground = true;
            thread.Start();
        }

        public void Stop()
        {
            stopping = true;
            // The listener waits in ConnectNamedPipe; a connection of our own lets it see it should end.
            try
            {
                using (var poke = new NamedPipeClientStream(".", Name, PipeDirection.InOut))
                {
                    poke.Connect(500);
                }
            }
            catch (Exception)
            {
            }
        }

        void Listen(NamedPipeServerStream waiting)
        {
            bool said = false;
            while (!stopping)
            {
                try
                {
                    if (waiting == null) waiting = PipeNative.Make(Name, security, false);
                    said = false;
                    waiting.WaitForConnection();
                }
                catch (Exception e)
                {
                    if (waiting != null) waiting.Dispose();
                    waiting = null;
                    if (!said && !stopping) log("a pipe could not be made: " + e.Message);
                    said = true;
                    Thread.Sleep(AgainMs);
                    continue;
                }
                NamedPipeServerStream connected = waiting;
                // The next one is there before this one is served, so the name is never without one.
                try
                {
                    waiting = PipeNative.Make(Name, security, false);
                }
                catch (Exception)
                {
                    waiting = null;
                }
                if (stopping || Interlocked.Increment(ref busy) > most)
                {
                    if (!stopping) Interlocked.Decrement(ref busy);
                    connected.Dispose();
                    continue;
                }
                var worker = new Thread(delegate () { Serve(connected); });
                worker.IsBackground = true;
                worker.Start();
            }
            if (waiting != null) waiting.Dispose();
        }

        void Serve(NamedPipeServerStream pipe)
        {
            int released = 0;
            Action admitted = delegate ()
            {
                if (Interlocked.Exchange(ref released, 1) == 0) Interlocked.Decrement(ref busy);
            };
            try
            {
                serve(pipe, admitted);
            }
            catch (Exception e)
            {
                log("a connection ended: " + e.Message);
                pipe.Dispose();
            }
            finally
            {
                admitted();
            }
        }
    }

    // Where the pipes are: a key of the registry that is gone at the next restart, which only SYSTEM
    // and administrators may change and everyone may read, with the session pipe's name, and in it a
    // key only SYSTEM and administrators may read, with the control pipe's.
    public static class Rendezvous
    {
        public const string Parent = @"SOFTWARE\Guesthouse";
        public const string Name = "Session";
        public const string AgentName = "Agent";

        public static void Publish(string session, string control)
        {
            using (RegistryKey parent = Registry.LocalMachine.CreateSubKey(Parent))
            {
                parent.DeleteSubKeyTree(Name, false);
                var rules = new RegistrySecurity();
                rules.SetAccessRuleProtection(true, false);
                rules.AddAccessRule(Rule("S-1-5-18", RegistryRights.FullControl));
                rules.AddAccessRule(Rule("S-1-5-32-544", RegistryRights.FullControl));
                rules.AddAccessRule(Rule("S-1-5-32-545", RegistryRights.ReadKey));
                using (RegistryKey key = parent.CreateSubKey(Name, RegistryKeyPermissionCheck.ReadWriteSubTree, RegistryOptions.Volatile, rules))
                {
                    key.SetValue("Pipe", session);
                    // The control pipe's name only for those who may use it: nothing a user runs
                    // has any business with it. A service from before, in the same boot, put it here.
                    key.DeleteValue("Control", false);
                    var agentRules = new RegistrySecurity();
                    agentRules.SetAccessRuleProtection(true, false);
                    agentRules.AddAccessRule(Rule("S-1-5-18", RegistryRights.FullControl));
                    agentRules.AddAccessRule(Rule("S-1-5-32-544", RegistryRights.FullControl));
                    using (RegistryKey agent = key.CreateSubKey(AgentName, RegistryKeyPermissionCheck.ReadWriteSubTree, RegistryOptions.Volatile, agentRules))
                    {
                        agent.SetValue("Control", control);
                    }
                }
            }
        }

        public static void Withdraw()
        {
            try
            {
                using (RegistryKey parent = Registry.LocalMachine.OpenSubKey(Parent, true))
                {
                    if (parent != null) parent.DeleteSubKeyTree(Name, false);
                }
            }
            catch (Exception)
            {
            }
        }

        static RegistryAccessRule Rule(string sid, RegistryRights rights)
        {
            return new RegistryAccessRule(new SecurityIdentifier(sid), rights, InheritanceFlags.ContainerInherit,
                PropagationFlags.None, AccessControlType.Allow);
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
        // How long the agent waits for the answer to a run or a start, from when it is taken.
        public int Within;
    }

    // What travels on both pipes: a line of words, with anything that may have spaces or any bytes in
    // it in Base64.
    public static class Protocol
    {
        // How long a helper has to start something.
        const int StartMs = 25000;

        // The agent's request, or null for one this doesn't take:
        //   sessions | quit
        //   run TARGET MS ARGUMENTS INPUT WITHIN    a script in a session, for up to MS
        //   start TARGET NAME ARGUMENTS INPUT WITHIN    one that goes on running, by a name
        //   stop NAME MS    those of that name in every session, each after MS of grace
        // where WITHIN is how long the agent waits for the answer, in all, which the service keeps to.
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
            if (words.Length != 6 || !IsWord(words[3]) || !IsWord(words[4])) return null;
            if (!int.TryParse(words[5], out request.Within) || request.Within <= 0) return null;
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

        // The session asked for, from those someone is signed in to: a number names itself, if it is
        // one; "console" names the console's, or else the lowest that someone is using, as by Remote
        // Desktop, or else the lowest. -1 when there is none.
        public static int Choose(string which, List<int> signedIn, List<int> active, int console)
        {
            int named;
            if (int.TryParse(which, out named)) return signedIn.Contains(named) ? named : -1;
            if (which != "console" || signedIn.Count == 0) return -1;
            if (signedIn.Contains(console)) return console;
            int lowest = int.MaxValue, lowestActive = int.MaxValue;
            foreach (int session in signedIn)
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
        // How long a command may take to go out before the helper counts as gone: one that stops
        // reading can't hold up the agent.
        const int WriteMs = 10000;
        // Set while no console's work runs in the session.
        public readonly ManualResetEvent Ready = new ManualResetEvent(true);
        public readonly int Session;
        public readonly string Sid;
        // The logon of the session's user.
        public readonly long Logon;
        readonly NamedPipeServerStream pipe;
        readonly LineReader reader;
        readonly object writing = new object();
        readonly Dictionary<int, Waiting> waiting = new Dictionary<int, Waiting>();
        int next;
        int works;
        volatile bool closed;

        sealed class Waiting
        {
            public readonly ManualResetEvent Done = new ManualResetEvent(false);
            public Reply Reply;
        }

        public HelperLink(int session, string sid, long logon, NamedPipeServerStream pipe, LineReader reader)
        {
            Session = session;
            Sid = sid;
            Logon = logon;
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
                if (closed)
                {
                    wait.Done.Close();
                    return null;
                }
                id = ++next;
                waiting[id] = wait;
            }
            try
            {
                int space = command.IndexOf(' ');
                string line = space < 0 ? command + " " + id : command.Substring(0, space) + " " + id + command.Substring(space);
                byte[] bytes = Encoding.UTF8.GetBytes(line + "\n");
                bool sent;
                lock (writing) sent = Streams.Write(pipe, bytes, WriteMs);
                if (!sent)
                {
                    Close();
                    return null;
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
                lock (waiting)
                {
                    waiting.Remove(id);
                    wait.Done.Close();
                }
            }
        }

        // Whether the helper went, or was replaced: nothing sent on the link reaches it.
        public bool Closed
        {
            get { return closed; }
        }

        // The console's work begins in the session, and requests to it wait, or it ends. A link that
        // closed has no work begun: false.
        public bool BeginWork()
        {
            lock (waiting)
            {
                if (closed) return false;
                works++;
                Ready.Reset();
                return true;
            }
        }

        public void EndWork()
        {
            lock (waiting)
            {
                if (--works <= 0 || closed) Ready.Set();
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
                    line = reader.ReadLine(Timeout.Infinite, LineReader.MostAnswer);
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
            Ready.Set();
            try
            {
                pipe.Dispose();
            }
            catch (Exception)
            {
            }
        }
    }

    static class Streams
    {
        // Writes all of it within the time, or gives up on the stream: false, with the stream closed
        // and the write it had going ended.
        public static bool Write(Stream stream, byte[] bytes, int waitMs)
        {
            IAsyncResult write;
            try
            {
                write = stream.BeginWrite(bytes, 0, bytes.Length, null, null);
            }
            catch (Exception)
            {
                return false;
            }
            if (!write.AsyncWaitHandle.WaitOne(waitMs))
            {
                stream.Dispose();
                Finish(delegate { stream.EndWrite(write); });
                return false;
            }
            try
            {
                stream.EndWrite(write);
                return true;
            }
            catch (Exception)
            {
                return false;
            }
        }

        // Ends a read or write that closing its stream cut short, as each one begun has to be.
        public static void Finish(Action end)
        {
            try
            {
                end();
            }
            catch (Exception)
            {
            }
        }
    }

    // Lines from a pipe, each up to a most of its own, within a time for the whole line.
    public sealed class LineReader
    {
        // The most a helper's answer may be: a script's output, up to a mebibyte, in Base64.
        public const int MostAnswer = 4 << 20;
        readonly Stream stream;
        readonly byte[] buffer = new byte[64 * 1024];
        int have;
        int at;

        public LineReader(Stream stream)
        {
            this.stream = stream;
        }

        // The next line, or null once the other end has gone, the line is longer than the most, or it
        // didn't come whole within the wait, which is for the whole line and not each read of it.
        public string ReadLine(int waitMs, int most)
        {
            var clock = Stopwatch.StartNew();
            var line = new MemoryStream();
            while (true)
            {
                if (at == have)
                {
                    at = 0;
                    int left = waitMs == Timeout.Infinite ? Timeout.Infinite : (int)Math.Max(0, waitMs - clock.ElapsedMilliseconds);
                    have = ReadSome(left);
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
            IAsyncResult read = stream.BeginRead(buffer, 0, buffer.Length, null, null);
            if (!read.AsyncWaitHandle.WaitOne(waitMs))
            {
                stream.Dispose();
                Streams.Finish(delegate { stream.EndRead(read); });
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
}
