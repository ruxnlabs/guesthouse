// The Windows service that runs the agent, agent.ps1 beside it, as SYSTEM. guest-tools.ps1 compiles
// it in the guest with the C# compiler that comes with Windows, which takes C# 5, so nothing newer
// goes in here.
//
// The agent runs only while the VM's virtio-serial controller is there, the device its own port is
// on, which the app gives every Windows machine. On a PC, as when the same Windows starts from its
// drive without the VM, there's no such device: the service then runs no agent and so listens on
// nothing, and only looks for the device again every few seconds. It goes by the controller and not
// by the port, as a controller whose driver isn't in yet has no port, and the agent then serves the
// network, which is how the app sends that driver. A controller someone disabled counts as gone.
//
// The agent ends itself, between requests, when its file has changed, and is started again at once.
// One that ends any other way is started again after a wait that grows while it keeps ending. The
// agent is in a job of its own, which ends it when the service goes, so no agent is left holding the
// port; what the agent starts leaves the job and runs on, as it did under the task before.
//
// It also keeps the pipes the agent reaches the users' sessions by (session-broker.cs).
using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.ServiceProcess;
using System.Text;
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
        // The log is cut to its newer half once it grows past this.
        const int LogMostBytes = 256 * 1024;

        readonly string agent;
        readonly string log;
        readonly SessionBroker broker;
        readonly ManualResetEvent stopping = new ManualResetEvent(false);
        readonly AutoResetEvent ended = new AutoResetEvent(false);
        readonly object logLock = new object();
        Thread worker;
        Process child;
        IntPtr job = IntPtr.Zero;

        public AgentService(string programFolder, string dataFolder)
        {
            ServiceName = Name;
            CanStop = true;
            CanShutdown = true;
            agent = Path.Combine(programFolder, "agent.ps1");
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
            broker.Start();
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
                int here = Native.SerialControllerHere();
                if (here != known && here >= 0)
                {
                    Log(here == 1 ? "the serial controller is here" : "no serial controller: no agent");
                    known = here;
                }
                if (here == 0 && child != null)
                {
                    StopAgent();
                }
                else if (here == 1 && child == null && DateTime.UtcNow >= notBefore)
                {
                    started = DateTime.UtcNow;
                    StartAgent();
                    if (child == null)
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
            var info = new ProcessStartInfo(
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
                Log("agent started, process " + started.Id);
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
            lock (logLock)
            {
                try
                {
                    var info = new FileInfo(log);
                    if (info.Exists && info.Length > LogMostBytes)
                    {
                        string text = File.ReadAllText(log);
                        File.WriteAllText(log, text.Substring(text.Length / 2));
                    }
                    File.AppendAllText(log, DateTime.Now.ToString("s") + " " + line + "\r\n", Encoding.UTF8);
                }
                catch (Exception)
                {
                }
            }
        }
    }

    static class Native
    {
        // The VM's virtio-serial controller, in its transitional and its modern PCI form.
        static readonly string[] Controllers = { @"PCI\VEN_1AF4&DEV_1003&", @"PCI\VEN_1AF4&DEV_1043&" };
        const int CrSuccess = 0;
        const int CrBufferSmall = 0x1A;
        const int FilterEnumerator = 0x1;
        const int FilterPresent = 0x100;
        const int HasProblem = 0x400;
        const int ProblemDisabled = 22;
        const int JobExtendedLimits = 9;
        const uint KillOnJobClose = 0x2000;
        const uint SilentBreakawayOk = 0x1000;

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Get_Device_ID_List_SizeW(out int size, string filter, int flags);

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Get_Device_ID_ListW(string filter, char[] buffer, int size, int flags);

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Locate_DevNodeW(out int node, string id, int flags);

        [DllImport("cfgmgr32.dll")]
        static extern int CM_Get_DevNode_Status(out int status, out int problem, int node, int flags);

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

        // 1 when the controller is there and not disabled, 0 when it isn't, -1 when Windows didn't say.
        public static int SerialControllerHere()
        {
            for (int attempt = 0; attempt < 2; attempt++)
            {
                int size;
                if (CM_Get_Device_ID_List_SizeW(out size, "PCI", FilterEnumerator | FilterPresent) != CrSuccess) return -1;
                var buffer = new char[size + 1];
                int listed = CM_Get_Device_ID_ListW("PCI", buffer, buffer.Length, FilterEnumerator | FilterPresent);
                if (listed == CrBufferSmall) continue;
                if (listed != CrSuccess) return -1;
                foreach (string id in new string(buffer).Split('\0'))
                {
                    if (IsController(id) && Enabled(id)) return 1;
                }
                return 0;
            }
            return -1;
        }

        static bool IsController(string id)
        {
            foreach (string start in Controllers)
            {
                if (id.StartsWith(start, StringComparison.OrdinalIgnoreCase)) return true;
            }
            return false;
        }

        static bool Enabled(string id)
        {
            int node, status, problem;
            if (CM_Locate_DevNodeW(out node, id, 0) != CrSuccess) return false;
            if (CM_Get_DevNode_Status(out status, out problem, node, 0) != CrSuccess) return true;
            return (status & HasProblem) == 0 || problem != ProblemDisabled;
        }
    }
}
