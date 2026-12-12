// The Windows service that runs the agent as SYSTEM: Guesthouse's own program, guesthouse-guest.exe
// beside it, where the host sent one, and agent.ps1 otherwise. guest-tools.ps1 compiles
// it in the guest with the C# compiler that comes with Windows, which takes C# 5, so nothing newer
// goes in here.
//
// The agent runs only while the VM's virtio-serial controller is there (serial-controller.cs). On a
// PC, as when the same Windows starts from its drive without the VM, there's no such device: the
// service then runs no agent and keeps no pipes, so nothing listens, and it only looks for the device
// again every few seconds. A controller whose driver isn't in yet still counts, and the agent then
// serves the network, which is how the app sends that driver.
//
// The agent ends itself, between requests, when its file has changed, and is started again at once.
// One that ends any other way is started again after a wait that grows while it keeps ending. The
// agent is in a job of its own, which ends it when the service goes, so no agent is left holding the
// port; what the agent starts leaves the job and runs on, as it did under the task before.
//
// It also keeps, while the controller is there, the pipes the agent reaches the users' sessions by
// (session-broker.cs), and tells it when a session comes to Windows' console.
using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.ServiceProcess;
using System.Threading;

namespace Guesthouse
{
    public sealed class AgentService : ServiceBase
    {
        public const string Name = "GuesthouseAgent";
        // How often the service looks for the controller, and at a stopped agent.
        const int LookMs = 3000;
        // An agent that ran this long before it ended has its wait start again from the shortest.
        const int SteadyMs = 60000;
        const int MostWaitMs = 60000;
        const int StopWaitMs = 5000;
        // A program that ends this many times running, without a steady run between, gives way to
        // agent.ps1, so a guest whose program doesn't run keeps an agent the host can mend it with.
        const int ProgramTries = 3;

        readonly string agent;
        readonly string agentProgram;
        readonly string log;
        readonly SessionBroker broker;
        readonly ManualResetEvent stopping = new ManualResetEvent(false);
        readonly AutoResetEvent ended = new AutoResetEvent(false);
        Thread worker;
        Process child;
        bool childIsProgram;
        int programFailures;
        // The program's file when it gave way, so a new one the host sends is tried again.
        DateTime failedProgram;
        IntPtr job = IntPtr.Zero;

        public AgentService(string programFolder, string dataFolder)
        {
            ServiceName = Name;
            CanStop = true;
            CanShutdown = true;
            CanHandleSessionChangeEvent = true;
            agent = Path.Combine(programFolder, "agent.ps1");
            agentProgram = Path.Combine(programFolder, "guesthouse-guest.exe");
            log = Path.Combine(dataFolder, "agent-service.log");
            broker = new SessionBroker(programFolder, dataFolder, Log);
        }

        // The service's command line names the folder its log goes in; the agent is beside the program.
        public static void Main(string[] args)
        {
            string program = AppDomain.CurrentDomain.BaseDirectory;
            string data = args.Length > 0 ? args[0] : program;
            ServiceBase.Run(new AgentService(program, data));
        }

        protected override void OnStart(string[] args)
        {
            job = Native.MakeJob();
            worker = new Thread(Run);
            worker.IsBackground = true;
            worker.Start();
        }

        protected override void OnStop()
        {
            stopping.Set();
            if (worker != null) worker.Join(StopWaitMs * 2);
            broker.Stop();
        }

        protected override void OnShutdown()
        {
            OnStop();
        }

        // A session that comes to the console has the console's work done there, once until it leaves
        // (session-broker.cs).
        protected override void OnSessionChange(SessionChangeDescription change)
        {
            if (change.Reason == SessionChangeReason.ConsoleConnect) broker.ConsoleConnected(change.SessionId);
            else if (change.Reason == SessionChangeReason.ConsoleDisconnect) broker.ConsoleDisconnected(change.SessionId);
        }

        void Run()
        {
            int failures = 0;
            DateTime notBefore = DateTime.MinValue;
            DateTime started = DateTime.MinValue;
            int known = -1;
            Log("service started");
            do
            {
                if (child != null && child.HasExited)
                {
                    int code = child.ExitCode;
                    double ran = (DateTime.UtcNow - started).TotalMilliseconds;
                    child.Dispose();
                    child = null;
                    if (childIsProgram) programFailures = code == 0 || ran > SteadyMs ? 0 : programFailures + 1;
                    if (code == 0)
                    {
                        failures = 0;
                        notBefore = DateTime.MinValue;
                        Log("the agent ended for its new file");
                    }
                    else
                    {
                        failures = ran > SteadyMs ? 1 : failures + 1;
                        int wait = (int)Math.Min(MostWaitMs, 1000L << Math.Min(failures, 6));
                        notBefore = DateTime.UtcNow.AddMilliseconds(wait);
                        Log(string.Format("the agent ended with {0}; again in {1} s", code, wait / 1000));
                    }
                }
                int here = SerialController.Here();
                if (here != known && here >= 0)
                {
                    Log(here == 1 ? "the serial controller is here" : "no serial controller: no agent");
                    known = here;
                }
                if (here == 1) broker.Start();
                if (here == 0) broker.Stop();
                if (here == 0 && child != null)
                {
                    StopAgent();
                }
                else if (here == 1 && child == null && DateTime.UtcNow >= notBefore)
                {
                    started = DateTime.UtcNow;
                    StartAgent();
                    // A program that can't start at all is tried again at once, until it gives way
                    // to agent.ps1.
                    if (child == null && childIsProgram)
                    {
                        programFailures++;
                    }
                    else if (child == null)
                    {
                        failures++;
                        notBefore = DateTime.UtcNow.AddMilliseconds(MostWaitMs);
                    }
                }
            } while (WaitHandle.WaitAny(new WaitHandle[] { stopping, ended }, LookMs) != 0);
            StopAgent();
            Log("service stopped");
        }

        void StartAgent()
        {
            // The program ends itself when it or agent.ps1 changes, as agent.ps1 does for its own file.
            DateTime written = File.Exists(agentProgram) ? File.GetLastWriteTimeUtc(agentProgram) : DateTime.MinValue;
            if (programFailures >= ProgramTries && failedProgram == DateTime.MinValue) failedProgram = written;
            if (programFailures >= ProgramTries && written != failedProgram)
            {
                programFailures = 0;
                failedProgram = DateTime.MinValue;
            }
            childIsProgram = written != DateTime.MinValue && programFailures < ProgramTries;
            var info = childIsProgram
                ? new ProcessStartInfo(agentProgram, "agent --restart-on-change")
                : new ProcessStartInfo(
                    Path.Combine(Environment.SystemDirectory, @"WindowsPowerShell\v1.0\powershell.exe"),
                    "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"" + agent + "\" -RestartOnChange");
            info.UseShellExecute = false;
            info.CreateNoWindow = true;
            info.WorkingDirectory = Path.GetDirectoryName(agent);
            try
            {
                var started = new Process();
                started.StartInfo = info;
                started.EnableRaisingEvents = true;
                started.Exited += delegate { ended.Set(); };
                started.Start();
                if (job != IntPtr.Zero) Native.AssignProcessToJobObject(job, started.Handle);
                child = started;
                Log((childIsProgram ? "agent program" : "agent") + " started, process " + started.Id);
            }
            catch (Exception e)
            {
                Log("the agent could not start: " + e.Message);
            }
        }

        void StopAgent()
        {
            if (child == null) return;
            try
            {
                if (!child.HasExited)
                {
                    child.Kill();
                    child.WaitForExit(StopWaitMs);
                }
                Log("agent stopped");
            }
            catch (Exception e)
            {
                Log("the agent could not be stopped: " + e.Message);
            }
            child.Dispose();
            child = null;
        }

        void Log(string line)
        {
            Logs.Append(log, DateTime.Now.ToString("s") + " " + line);
        }
    }

    static class Native
    {
        const int JobExtendedLimits = 9;
        const uint KillOnJobClose = 0x2000;
        const uint SilentBreakawayOk = 0x1000;

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        static extern IntPtr CreateJobObjectW(IntPtr security, string name);

        [DllImport("kernel32.dll")]
        static extern bool SetInformationJobObject(IntPtr job, int kind, ref ExtendedLimits limits, int size);

        [DllImport("kernel32.dll")]
        public static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);

        [StructLayout(LayoutKind.Sequential)]
        struct BasicLimits
        {
            public long PerProcessUserTimeLimit;
            public long PerJobUserTimeLimit;
            public uint LimitFlags;
            public UIntPtr MinimumWorkingSetSize;
            public UIntPtr MaximumWorkingSetSize;
            public uint ActiveProcessLimit;
            public UIntPtr Affinity;
            public uint PriorityClass;
            public uint SchedulingClass;
        }

        [StructLayout(LayoutKind.Sequential)]
        struct ExtendedLimits
        {
            public BasicLimits Basic;
            public ulong ReadOperationCount;
            public ulong WriteOperationCount;
            public ulong OtherOperationCount;
            public ulong ReadTransferCount;
            public ulong WriteTransferCount;
            public ulong OtherTransferCount;
            public UIntPtr ProcessMemoryLimit;
            public UIntPtr JobMemoryLimit;
            public UIntPtr PeakProcessMemoryUsed;
            public UIntPtr PeakJobMemoryUsed;
        }

        // A job that ends its process when the service's handle to it closes, as when the service
        // ends, and that what the process starts leaves.
        public static IntPtr MakeJob()
        {
            IntPtr job = CreateJobObjectW(IntPtr.Zero, null);
            if (job == IntPtr.Zero) return job;
            var limits = new ExtendedLimits();
            limits.Basic.LimitFlags = KillOnJobClose | SilentBreakawayOk;
            SetInformationJobObject(job, JobExtendedLimits, ref limits, Marshal.SizeOf(typeof(ExtendedLimits)));
            return job;
        }
    }
}
