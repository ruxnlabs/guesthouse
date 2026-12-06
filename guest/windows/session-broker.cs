// The agent's way into the users' sessions, in the agent's service. Each session has a helper of its
// own, session-helper.cs, which Windows starts at sign-in for whoever signs in, or the service starts
// when the agent asks for a session that has none, and which runs as that user. Helpers connect to
// the session pipe; the agent, which runs as SYSTEM, asks on the control pipe for something to run in
// a session, and the service passes that on to the session's helper and its answer back. guest-tools.ps1
// compiles this with agent-service.cs, which keeps the pipes only while the VM's serial controller is
// there, so on a PC there are none.
//
// The session pipe is open to anyone signed in, so whom it serves is settled by Windows and not by
// what a helper says: the session Windows records for the connection, and the account of the
// connecting process, which has to be the one signed in to that session. A helper is only ever sent
// work; nothing a helper says makes the service do anything but pass its answer on. The control pipe
// is SYSTEM's alone. Each start of the pipes gives them new names no one can guess, which the service
// makes with SYSTEM as their owner, first, and then tells in a key of the registry only SYSTEM and
// administrators may change, which is gone at the next restart; a helper and the agent each check the
// owner before they say anything. Nothing a user does keeps the pipes from being made, and nothing
// a user makes under another name is taken for them.
//
// The service's pipes and its links to the helpers are in session-pipes.cs, and what it asks
// Windows in session-windows.cs; guest-tools.ps1 compiles the three together.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using Microsoft.Win32;
using Microsoft.Win32.SafeHandles;

namespace Guesthouse
{
    public sealed class SessionBroker
    {
        // SYSTEM owns both and may do anything with them. Interactive users may read and write the
        // session pipe (FILE_GENERIC_READ | FILE_WRITE_DATA) and not make an instance of it, which for
        // a pipe is appending to it. The protection keeps rules from above out.
        public const string SessionSecurity = "O:SYG:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;IU)";
        public const string ControlSecurity = "O:SYG:SYD:P(A;;GA;;;SY)";
        public const string SystemSid = "S-1-5-18";
        // The script the service has a helper run in the session at Windows' console, as that session
        // comes there (ConsoleTurns).
        public const string ConsoleScript = "console.ps1";
        // How long a helper or the agent has to send its whole first line, and the most it may be.
        const int FirstLineMs = 10000;
        const int MostHello = 256;
        const int MostLine = 4 << 20;
        // How many connections from one session may be waiting to say who they are, and from all.
        const int MostWaitingFromOne = 2;
        const int MostWaiting = 32;
        // How many of the agent's requests are served at once.
        const int MostControl = 16;
        const int ConsoleWorkMs = 120000;
        // How long a request waits for the console's work in its session before it goes ahead.
        const int ReadyMs = 45000;
        // How long a request waits for the helper the service started in a session to connect.
        const int LaunchMs = 15000;
        const string RunKey = @"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
        const string RunValue = "GuesthouseSession";

        readonly string program;
        readonly string data;
        readonly Action<string> log;
        readonly object gate = new object();
        readonly object lifecycle = new object();
        readonly Dictionary<int, HelperLink> helpers = new Dictionary<int, HelperLink>();
        // Which session the console's work is due in, under gate.
        readonly ConsoleTurns turns = new ConsoleTurns();
        // The console's work runs one at a time.
        readonly object consoleWork = new object();
        // When the service last started a helper in a session, so one start is waited for.
        readonly Dictionary<int, DateTime> launched = new Dictionary<int, DateTime>();
        readonly Dictionary<int, int> waitingFrom = new Dictionary<int, int>();
        Endpoint sessionEnd;
        Endpoint controlEnd;

        public SessionBroker(string programFolder, string dataFolder, Action<string> log)
        {
            program = programFolder;
            data = dataFolder;
            this.log = log;
        }

        // Makes both pipes, if they aren't there, under new names, and says where they are.
        public void Start()
        {
            lock (lifecycle)
            {
                if (sessionEnd != null) return;
                try
                {
                    var session = new Endpoint(PipeName(), SessionSecurity, MostWaiting, ServeHelper, log);
                    Endpoint control;
                    try
                    {
                        control = new Endpoint(PipeName(), ControlSecurity, MostControl, ServeControl, log);
                    }
                    catch (Exception)
                    {
                        session.Stop();
                        throw;
                    }
                    try
                    {
                        Rendezvous.Publish(session.Name, control.Name);
                    }
                    catch (Exception)
                    {
                        // Unpublished pipes would only wait for clients that can't find them; the
                        // next look makes both anew.
                        session.Stop();
                        control.Stop();
                        throw;
                    }
                    sessionEnd = session;
                    controlEnd = control;
                    log("the sessions' pipes are made");
                }
                catch (Exception e)
                {
                    log("the sessions' pipes could not be made: " + e.Message);
                }
            }
        }

        public void Stop()
        {
            lock (lifecycle)
            {
                if (sessionEnd == null) return;
                Rendezvous.Withdraw();
                sessionEnd.Stop();
                controlEnd.Stop();
                sessionEnd = null;
                controlEnd = null;
                lock (gate)
                {
                    foreach (HelperLink link in helpers.Values) link.Close();
                    helpers.Clear();
                    turns.Clear();
                    launched.Clear();
                }
                log("the sessions' pipes are gone");
            }
        }

        static string PipeName()
        {
            var bytes = new byte[16];
            using (var random = RandomNumberGenerator.Create()) random.GetBytes(bytes);
            return "Guesthouse-" + BitConverter.ToString(bytes).Replace("-", "").ToLowerInvariant();
        }

        // A helper: its first line, then whom it is, by Windows' word, and from then on its answers.
        void ServeHelper(NamedPipeServerStream pipe, Action admitted)
        {
            uint found;
            if (!PipeNative.GetNamedPipeClientSessionId(pipe.SafePipeHandle, out found))
            {
                pipe.Dispose();
                return;
            }
            int session = (int)found;
            if (!CountWaiting(session, 1))
            {
                pipe.Dispose();
                return;
            }
            var reader = new LineReader(pipe);
            string hello, sid, why;
            try
            {
                hello = reader.ReadLine(FirstLineMs, MostHello);
                why = Identify(pipe, hello, out sid);
            }
            finally
            {
                CountWaiting(session, -1);
                admitted();
            }
            string user = null;
            long logon = 0;
            if (why == null && !(SessionNative.User(session, out user, out logon) && string.Equals(user, sid, StringComparison.OrdinalIgnoreCase)))
            {
                why = "its account isn't the one signed in to session " + session;
            }
            string word = Protocol.Word(hello, 1);
            if (why == null && (Protocol.Word(hello, 0) != "hello" || (word != "first" && word != "again"))) why = "it didn't say hello";
            if (why != null)
            {
                log("a helper was turned away: " + why);
                pipe.Dispose();
                return;
            }
            var link = new HelperLink(session, sid, logon, pipe, reader);
            HelperLink before;
            int turn;
            lock (gate)
            {
                helpers.TryGetValue(session, out before);
                helpers[session] = link;
                turn = turns.Hello(session, logon, word == "first", SessionNative.ConsoleSession()) ? BeginConsoleWork(link) : 0;
                Monitor.PulseAll(gate);
            }
            if (before != null) before.Close();
            log(string.Format("the helper of session {0} connected ({1})", session, word));
            if (turn != 0) RunConsoleWork(link, "signed in at the console", turn);
            link.Pump();
            lock (gate)
            {
                HelperLink now;
                if (helpers.TryGetValue(session, out now) && now == link) helpers.Remove(session);
            }
            log(string.Format("the helper of session {0} went", session));
        }

        // Counts a connection from a session waiting to say who it is, or that it no longer waits.
        // False when that session has too many waiting already.
        bool CountWaiting(int session, int change)
        {
            lock (gate)
            {
                int now;
                waitingFrom.TryGetValue(session, out now);
                if (change > 0 && now >= MostWaitingFromOne) return false;
                now += change;
                if (now > 0) waitingFrom[session] = now;
                else waitingFrom.Remove(session);
                return true;
            }
        }

        // Says why a connection can't be served, or null: no line, or no account to be had.
        static string Identify(NamedPipeServerStream pipe, string first, out string sid)
        {
            sid = null;
            if (first == null) return "it said nothing";
            sid = PipeNative.ClientSid(pipe.SafePipeHandle);
            if (sid == null) return "Windows didn't say its account";
            return null;
        }

        // Windows says a session came to its console, by a switch of user or moved there, as by tscon
        // or a Remote Desktop session taken up again at the console. The service's own event.
        // A helper whose link has closed, and which is about to go from the helpers, counts as none.
        public void ConsoleConnected(int session)
        {
            HelperLink link;
            int turn;
            lock (gate)
            {
                helpers.TryGetValue(session, out link);
                if (link != null && link.Closed) link = null;
                turn = turns.Connected(session, link != null, link == null ? 0 : link.Logon) ? BeginConsoleWork(link) : 0;
            }
            if (turn != 0) RunConsoleWork(link, "came to the console", turn);
        }

        // Windows says a session left the console.
        public void ConsoleDisconnected(int session)
        {
            lock (gate) turns.Disconnected(session);
        }

        // Under gate: the turn just given, with the console's work begun in the helper, so requests
        // to its session wait for it; or 0, with the turn left for the session's next helper, when
        // that helper's link has closed.
        int BeginConsoleWork(HelperLink link)
        {
            if (link.BeginWork()) return turns.Given;
            turns.Missed(turns.Given);
            return 0;
        }

        // The console's work in the session at it, which requests to that session wait for. Begun by
        // BeginConsoleWork, under gate, so no request slips in before it. When the helper goes before
        // it answers, the turn goes to the session's next helper, at once if one is there already.
        void RunConsoleWork(HelperLink link, string why, int turn)
        {
            string script = Path.Combine(program, ConsoleScript);
            if (!File.Exists(script))
            {
                link.EndWork();
                return;
            }
            var thread = new Thread(delegate ()
            {
                Reply reply;
                lock (consoleWork) reply = link.Ask("run " + ConsoleWorkMs + " " + Protocol.FileArguments(script) + " -", ConsoleWorkMs + 5000);
                link.EndWork();
                string said = reply == null ? (link.Closed ? "its helper went first" : "no answer") : reply.Output.Trim();
                string line = string.Format("{0} session {1}, {2}: {3}", DateTime.Now.ToString("s"), link.Session, why, said);
                Logs.Append(Path.Combine(Path.Combine(data, "cap"), "console.log"), line);
                if (reply == null && link.Closed) GiveLostTurn(link, why, turn);
            });
            thread.IsBackground = true;
            thread.Start();
        }

        void GiveLostTurn(HelperLink lost, string why, int turn)
        {
            HelperLink now;
            int next = 0;
            lock (gate)
            {
                turns.Missed(turn);
                if (helpers.TryGetValue(lost.Session, out now) && now != lost && !now.Closed &&
                    turns.Hello(now.Session, now.Logon, false, SessionNative.ConsoleSession()))
                {
                    next = BeginConsoleWork(now);
                }
            }
            if (next != 0) RunConsoleWork(now, why, next);
        }

        // The agent: one request, its answer, and the connection ends.
        void ServeControl(NamedPipeServerStream pipe, Action admitted)
        {
            using (pipe)
            {
                try
                {
                    string line = new LineReader(pipe).ReadLine(FirstLineMs, MostLine);
                    string sid;
                    string why = Identify(pipe, line, out sid);
                    if (why == null && sid != SystemSid) why = "it isn't SYSTEM";
                    if (why != null)
                    {
                        log("a request was turned away: " + why);
                        return;
                    }
                    byte[] bytes = Encoding.UTF8.GetBytes(Answer(line) + "\n");
                    if (Streams.Write(pipe, bytes, FirstLineMs)) pipe.WaitForPipeDrain();
                }
                finally
                {
                    admitted();
                }
            }
        }

        // For a run or a start: "ok SESSION ACCOUNT CODE OUTPUT"; "none" when nobody is signed in to
        // the session meant; "unreached WHY" when its helper couldn't be started or didn't connect;
        // "late" when the request's time ran out before it went on, so nothing was done; "lost" when
        // it went on and no answer came. "refused" for a request this doesn't take.
        string Answer(string line)
        {
            Request request = Protocol.Parse(line);
            if (request == null) return "refused";
            if (request.Verb == "sessions") return Sessions();
            if (request.Verb == "quit") return "quit " + Everyone("quit", 5000);
            if (request.Verb == "stop") return "stopped " + Everyone(request.Command, request.Wait + 5000);
            var clock = Stopwatch.StartNew();
            int session = Target(request.Target);
            if (session < 0) return "none";
            string trouble;
            HelperLink link = HelperOf(session, request.Within, clock, out trouble);
            if (link == null) return trouble;
            return Relay(link, request, clock);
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

        // Passes the request on once the console's work in the session, if any, has ended, and only
        // while the agent still waits for it: what it no longer waits for, as a start of a helper
        // whose key it would never keep, isn't done.
        string Relay(HelperLink link, Request request, Stopwatch clock)
        {
            link.Ready.WaitOne(Math.Max(0, Math.Min(ReadyMs, request.Within - (int)clock.ElapsedMilliseconds)));
            int left = request.Within - (int)clock.ElapsedMilliseconds;
            if (left <= 0) return "late";
            Reply reply = link.Ask(request.Command, Math.Min(request.Wait + 5000, left));
            if (reply == null) return "lost";
            return string.Format("ok {0} {1} {2} {3}", link.Session, Protocol.Encode(SessionNative.AccountName(link.Sid)), reply.Code,
                Protocol.Encode(reply.Output));
        }

        // The session the host means, by Windows' list of sessions and whether or not it has a helper:
        // a number names one, and "console" the one at Windows' console, or, with nobody there, the
        // lowest-numbered session someone is using, as by Remote Desktop, before one that was left
        // disconnected. -1 for none.
        int Target(string which)
        {
            var signed = new List<int>();
            var active = new List<int>();
            foreach (SessionNative.Entry entry in SessionNative.List())
            {
                if (string.IsNullOrEmpty(entry.User)) continue;
                signed.Add(entry.Id);
                if (entry.State == "active") active.Add(entry.Id);
            }
            return Protocol.Choose(which, signed, active, SessionNative.ConsoleSession());
        }

        // The session's helper, which the service starts as the session's user if it has none, and
        // waits for, up to 15 seconds from its start and only while the request's time lasts. Null,
        // with the answer that says why, when none comes: "late" when the request's time ran out, or
        // "unreached" and the reason when the helper couldn't be started or didn't connect.
        HelperLink HelperOf(int session, int within, Stopwatch clock, out string trouble)
        {
            HelperLink link;
            DateTime at;
            bool start;
            trouble = null;
            lock (gate)
            {
                if (helpers.TryGetValue(session, out link)) return link;
                start = !(launched.TryGetValue(session, out at) && DateTime.UtcNow - at < TimeSpan.FromMilliseconds(LaunchMs));
                if (start) launched[session] = at = DateTime.UtcNow;
            }
            if (start)
            {
                string why = Launch(session);
                if (why != null)
                {
                    lock (gate) launched.Remove(session);
                    log(string.Format("no helper could be started in session {0}: {1}", session, why));
                    trouble = "unreached " + Protocol.Encode("its helper couldn't be started: " + why);
                    return null;
                }
                log(string.Format("started a helper in session {0}", session));
            }
            lock (gate)
            {
                while (!helpers.TryGetValue(session, out link))
                {
                    long forLaunch = LaunchMs - (long)(DateTime.UtcNow - at).TotalMilliseconds;
                    long forRequest = within - clock.ElapsedMilliseconds;
                    if (forRequest <= 0)
                    {
                        trouble = "late";
                        return null;
                    }
                    if (forLaunch <= 0)
                    {
                        trouble = "unreached " + Protocol.Encode("its helper didn't connect");
                        return null;
                    }
                    Monitor.Wait(gate, (int)Math.Min(forLaunch, forRequest));
                }
                return link;
            }
        }

        // Starts the helper Windows starts at sign-in, which the Run value names, in the session.
        string Launch(int session)
        {
            string command;
            using (RegistryKey run = Registry.LocalMachine.OpenSubKey(RunKey))
            {
                command = run == null ? null : run.GetValue(RunValue) as string;
            }
            if (command == null || command.Length < 3 || command[0] != '"' || command[command.Length - 1] != '"') return "no helper at sign-in";
            string helper = command.Substring(1, command.Length - 2);
            string folder = Path.GetDirectoryName(helper) ?? "";
            if (!string.Equals(folder.TrimEnd('\\'), program.TrimEnd('\\'), StringComparison.OrdinalIgnoreCase) || !File.Exists(helper))
            {
                return "the helper at sign-in isn't Guesthouse's";
            }
            return SessionNative.Launch(session, helper);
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

    // When the console's work is due, and in which session: each time a session comes to Windows'
    // console, once, in that session, as soon as its helper is there to run it. A session signed in to
    // at the console comes there with its sign-in, and its helper's first hello is the turn; one that
    // comes later, by a switch of user or moved there, has its turn when Windows says so. A session
    // that isn't at the console never has it, so nothing it is asked waits for it. A session's time at
    // the console ends when Windows says it left: until then, neither a hello nor Windows' word of the
    // same arrival, whichever comes second, gives it another turn.
    public sealed class ConsoleTurns
    {
        // The session that came to the console before its helper was there, or -1.
        int waiting = -1;
        // The session and logon the work was last due in during their time at the console.
        int doneSession = -1;
        long doneLogon;
        // How many turns were given, so a turn lost with its helper is known as the last one.
        public int Given { get; private set; }

        // A session's helper said hello: first from a helper just started, by Windows or the service,
        // and not from one that connects again after the service started again, which was there when
        // its session came to the console. True when the work is due now.
        public bool Hello(int session, long logon, bool first, int console)
        {
            if (session != console || (session == doneSession && logon == doneLogon)) return false;
            bool due = first || waiting == session;
            waiting = -1;
            doneSession = session;
            doneLogon = logon;
            if (due) Given++;
            return due;
        }

        // Windows says the session came to the console. True when the work is due now, in the helper
        // the session has; without one it waits for that helper's hello.
        public bool Connected(int session, bool helper, long logon)
        {
            if (helper && session == doneSession && logon == doneLogon) return false;
            waiting = helper ? -1 : session;
            doneSession = helper ? session : -1;
            doneLogon = logon;
            if (helper) Given++;
            return helper;
        }

        // Windows says the session left the console: its next arrival is a turn again.
        public void Disconnected(int session)
        {
            if (doneSession == session) doneSession = -1;
            if (waiting == session) waiting = -1;
        }

        // The helper of the last turn given went before the work ran: the turn waits for the session's
        // next helper. Of an earlier turn, nothing.
        public void Missed(int turn)
        {
            if (turn != Given || doneSession < 0) return;
            waiting = doneSession;
            doneSession = -1;
        }

        public void Clear()
        {
            waiting = -1;
            doneSession = -1;
        }
    }
}
