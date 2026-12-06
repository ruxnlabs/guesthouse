// Guesthouse's helper in a user's session. Windows starts it at each sign-in, for whoever signs in,
// from the GuesthouseSession value of HKLM's Run key, and the agent's service starts it in a session
// that has none when the agent needs one there; it runs as that user, with that user's ordinary
// rights. It connects to the agent's service (session-broker.cs) and runs what the service sends it
// in this session: a PowerShell script whose output goes back, or one that goes on running, as the
// clipboard's helper does, until it is stopped. That is how the agent, which runs as SYSTEM in a
// session of its own, reaches a user's desktop. guest-tools.ps1 compiles it in the guest, with
// serial-controller.cs, with the C# compiler that comes with Windows, which takes C# 5, so nothing
// newer goes in here.
//
// It talks only to the service: it finds the pipe by the name the service gives it in the registry,
// where only SYSTEM and administrators may write, and the pipe's owner has to be SYSTEM, which no other
// program a user starts can be. Everything it starts is in a job that ends it when the helper ends, as
// at sign-out. On a PC, where the VM's serial controller isn't, it ends at once.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using Microsoft.Win32;
using Microsoft.Win32.SafeHandles;

[assembly: System.Reflection.AssemblyTitle("Guesthouse session helper")]

namespace Guesthouse
{
    public static class SessionHelper
    {
        const string RendezvousKey = @"SOFTWARE\Guesthouse\Session";
        const string SystemSid = "S-1-5-18";
        // The most of what a script says that goes back.
        const int MostOutput = 1 << 20;
        // How long it waits between tries for the pipe: briefly at first, as the service may be
        // starting with Windows, then less often, but soon enough that a service back from an update
        // finds it within the few seconds it waits for a session's helper. A try that finds no pipe
        // named is one registry read.
        const int SoonMs = 2000;
        const int SoonTries = 15;
        const int SeldomMs = 5000;

        static readonly object writing = new object();
        static readonly Children children = new Children();

        public static void Main(string[] args)
        {
            if (SerialController.Here() == 0) return;
            string sid = WindowsIdentity.GetCurrent().User.Value;
            bool mine;
            // One a session for this account; another, as from Run and the service both, ends here.
            using (var one = new Mutex(true, @"Local\GuesthouseSession-" + sid, out mine))
            {
                if (!mine) return;
                string hello = "first";
                int tries = 0;
                while (true)
                {
                    Stream pipe = PipeClient.Open(PipeName(), SystemSid);
                    if (pipe == null)
                    {
                        tries++;
                        Thread.Sleep(tries < SoonTries ? SoonMs : SeldomMs);
                        continue;
                    }
                    tries = 0;
                    using (pipe)
                    {
                        Serve(pipe, hello);
                    }
                    // The service went, as when it is updated; whatever runs goes on, and the next
                    // service is told this isn't a sign-in.
                    hello = "again";
                }
            }
        }

        // Where the service said its pipe is, or null while it hasn't.
        static string PipeName()
        {
            try
            {
                using (RegistryKey key = Registry.LocalMachine.OpenSubKey(RendezvousKey))
                {
                    return key == null ? null : key.GetValue("Pipe") as string;
                }
            }
            catch (Exception)
            {
                return null;
            }
        }

        static void Serve(Stream pipe, string hello)
        {
            if (!Send(pipe, "hello " + hello)) return;
            var reader = new StreamReader(pipe, new UTF8Encoding(false));
            while (true)
            {
                string line;
                try
                {
                    line = reader.ReadLine();
                }
                catch (IOException)
                {
                    return;
                }
                if (line == null) return;
                string command = line;
                var worker = new Thread(delegate () { Answer(pipe, command); });
                worker.IsBackground = true;
                worker.Start();
            }
        }

        // run ID MS ARGUMENTS INPUT | start ID NAME ARGUMENTS INPUT | stop ID NAME MS | quit ID,
        // answered by done ID CODE OUTPUT.
        static void Answer(Stream pipe, string line)
        {
            string[] words = line.Split(' ');
            if (words.Length < 2) return;
            string id = words[1];
            int code = -1;
            string output = "not understood";
            int number;
            try
            {
                if (words[0] == "run" && words.Length == 5 && int.TryParse(words[2], out number))
                {
                    output = children.Run(Decode(words[3]), Decode(words[4]), number, MostOutput, out code);
                }
                else if (words[0] == "start" && words.Length == 5)
                {
                    code = children.Start(words[2], Decode(words[3]), Decode(words[4]));
                    output = code > 0 ? "started" : "not started";
                }
                else if (words[0] == "stop" && words.Length == 4 && int.TryParse(words[3], out number))
                {
                    code = 0;
                    output = children.Stop(words[2], number) ? "stopped" : "not running";
                }
                else if (words[0] == "quit")
                {
                    Send(pipe, string.Format("done {0} 0 {1}", id, Encode("quitting")));
                    children.Dispose();
                    Environment.Exit(0);
                }
            }
            catch (Exception e)
            {
                output = e.Message;
            }
            Send(pipe, string.Format("done {0} {1} {2}", id, code, Encode(output)));
        }

        static bool Send(Stream pipe, string line)
        {
            byte[] bytes = Encoding.UTF8.GetBytes(line + "\n");
            lock (writing)
            {
                try
                {
                    pipe.Write(bytes, 0, bytes.Length);
                    pipe.Flush();
                    return true;
                }
                catch (IOException)
                {
                    return false;
                }
                catch (ObjectDisposedException)
                {
                    return false;
                }
            }
        }

        static string Encode(string text)
        {
            return Convert.ToBase64String(Encoding.UTF8.GetBytes(text ?? ""));
        }

        static string Decode(string text)
        {
            if (text == "-") return "";
            return Encoding.UTF8.GetString(Convert.FromBase64String(text));
        }
    }

    // What the helper runs: Windows PowerShell, with no window, each in the helper's job.
    sealed class Children : IDisposable
    {
        readonly Dictionary<string, Process> named = new Dictionary<string, Process>();
        readonly Dictionary<string, object> turns = new Dictionary<string, object>();
        readonly IntPtr job = Job.Make();

        static string PowerShell()
        {
            return Path.Combine(Environment.SystemDirectory, @"WindowsPowerShell\v1.0\powershell.exe");
        }

        Process Launch(string arguments, string input, bool capture)
        {
            var info = new ProcessStartInfo(PowerShell(), arguments);
            info.UseShellExecute = false;
            info.CreateNoWindow = true;
            info.RedirectStandardInput = true;
            info.RedirectStandardOutput = capture;
            info.RedirectStandardError = capture;
            if (capture)
            {
                // A console's PowerShell writes in the console's code page.
                Encoding oem = Encoding.GetEncoding(Job.GetOEMCP());
                info.StandardOutputEncoding = oem;
                info.StandardErrorEncoding = oem;
            }
            info.WorkingDirectory = Path.GetDirectoryName(typeof(Children).Assembly.Location);
            var process = Process.Start(info);
            if (job != IntPtr.Zero) Job.AssignProcessToJobObject(job, process.Handle);
            try
            {
                if (!string.IsNullOrEmpty(input)) process.StandardInput.WriteLine(input);
                process.StandardInput.Close();
            }
            catch (IOException)
            {
            }
            return process;
        }

        // Runs a script and returns what it wrote, up to the most, with its exit code; -1 when it
        // didn't end in time and was ended. What it wrote as errors comes after the rest.
        public string Run(string arguments, string input, int waitMs, int most, out int code)
        {
            var output = new StringBuilder();
            var errors = new StringBuilder();
            using (Process process = Launch(arguments, input, true))
            {
                process.OutputDataReceived += delegate (object sender, DataReceivedEventArgs line)
                {
                    if (line.Data == null) return;
                    lock (output)
                    {
                        if (output.Length < most) output.Append(line.Data).Append("\r\n");
                    }
                };
                process.ErrorDataReceived += delegate (object sender, DataReceivedEventArgs line)
                {
                    if (line.Data == null) return;
                    lock (errors)
                    {
                        if (errors.Length < most) errors.Append(line.Data).Append("\r\n");
                    }
                };
                process.BeginOutputReadLine();
                process.BeginErrorReadLine();
                if (process.WaitForExit(waitMs))
                {
                    // The wait with no time ends once all the output has been read.
                    process.WaitForExit();
                    code = process.ExitCode;
                }
                else
                {
                    try
                    {
                        process.Kill();
                    }
                    catch (InvalidOperationException)
                    {
                    }
                    code = -1;
                }
            }
            lock (output)
            {
                lock (errors) output.Append(Clixml.Errors(errors.ToString()));
                return output.Length > most ? output.ToString(0, most) : output.ToString();
            }
        }

        // The commands come each on a thread of its own, and a start and a stop of one name are done
        // one at a time: a stop that comes while a start launches waits for it, and ends what it
        // started, so a start the agent gave up on leaves nothing running.
        object Turn(string name)
        {
            lock (turns)
            {
                object turn;
                if (!turns.TryGetValue(name, out turn)) turns[name] = turn = new object();
                return turn;
            }
        }

        // Starts a script that goes on running, under a name, after ending one of that name. Its
        // input is given and closed. Says its process number, or 0.
        public int Start(string name, string arguments, string input)
        {
            lock (Turn(name))
            {
                StopNow(name, 0);
                Process process = Launch(arguments, input, false);
                lock (named) named[name] = process;
                return process.Id;
            }
        }

        // Gives the one of that name its time to end by itself, and then ends it. Says whether one ran.
        public bool Stop(string name, int graceMs)
        {
            lock (Turn(name)) return StopNow(name, graceMs);
        }

        bool StopNow(string name, int graceMs)
        {
            Process process;
            lock (named)
            {
                if (!named.TryGetValue(name, out process)) return false;
                named.Remove(name);
            }
            using (process)
            {
                if (process.HasExited) return false;
                if (!process.WaitForExit(graceMs))
                {
                    try
                    {
                        process.Kill();
                    }
                    catch (InvalidOperationException)
                    {
                    }
                }
                return true;
            }
        }

        public void Dispose()
        {
            if (job != IntPtr.Zero) Job.CloseHandle(job);
        }
    }

    // PowerShell with its error stream redirected writes it, and its progress, as CLIXML, which is
    // no one's to read.
    public static class Clixml
    {
        // The errors' text, without the progress.
        public static string Errors(string written)
        {
            const string Marker = "#< CLIXML";
            if (!written.StartsWith(Marker, StringComparison.Ordinal)) return written;
            var text = new StringBuilder();
            foreach (Match error in Regex.Matches(written, "<S S=\"Error\">(.*?)</S>", RegexOptions.Singleline))
            {
                text.Append(Unescape(error.Groups[1].Value));
            }
            return text.ToString();
        }

        // A string of CLIXML's: its own escapes of characters as _xHHHH_, inside XML's.
        static string Unescape(string value)
        {
            string plain = value.Replace("&lt;", "<").Replace("&gt;", ">").Replace("&quot;", "\"").Replace("&apos;", "'");
            plain = Regex.Replace(plain, "_x([0-9A-Fa-f]{4})_", delegate (Match hex)
            {
                return ((char)Convert.ToInt32(hex.Groups[1].Value, 16)).ToString();
            });
            return plain.Replace("&amp;", "&");
        }
    }

    // The pipe to the service, opened with only the rights the service gives users and only for
    // the service to know who this is, not to act as this user.
    static class PipeClient
    {
        // FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE
        const uint Access = 0x120083;
        const uint OpenExisting = 3;
        const uint Overlapped = 0x40000000;
        // SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION
        const uint Identification = 0x100000 | 0x10000;
        const int PipeBusy = 231;
        const int KernelObject = 6;
        const int OwnerSection = 1;

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        static extern bool WaitNamedPipeW(string name, int timeout);

        [DllImport("advapi32.dll")]
        static extern int GetSecurityInfo(SafeFileHandle handle, int kind, int sections, out IntPtr owner, IntPtr group, IntPtr dacl, IntPtr sacl, out IntPtr descriptor);

        [DllImport("kernel32.dll")]
        static extern IntPtr LocalFree(IntPtr memory);

        // The pipe, once its owner is shown to be the account the service runs as; null otherwise.
        public static Stream Open(string name, string ownerSid)
        {
            if (string.IsNullOrEmpty(name) || name.IndexOfAny(new[] { '\\', '/' }) >= 0) return null;
            string path = @"\\.\pipe\" + name;
            SafeFileHandle handle = CreateFileW(path, Access, 0, IntPtr.Zero, OpenExisting, Overlapped | Identification, IntPtr.Zero);
            if (handle.IsInvalid && Marshal.GetLastWin32Error() == PipeBusy && WaitNamedPipeW(path, 2000))
            {
                handle = CreateFileW(path, Access, 0, IntPtr.Zero, OpenExisting, Overlapped | Identification, IntPtr.Zero);
            }
            if (handle.IsInvalid) return null;
            if (Owner(handle) != ownerSid)
            {
                handle.Dispose();
                return null;
            }
            // A stream on the handle as it is, with overlapped reads and writes, as one thread waits to
            // read while others write.
            return new FileStream(handle, FileAccess.ReadWrite, 4096, true);
        }

        static string Owner(SafeFileHandle handle)
        {
            IntPtr owner, descriptor;
            if (GetSecurityInfo(handle, KernelObject, OwnerSection, out owner, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out descriptor) != 0) return null;
            try
            {
                return new SecurityIdentifier(owner).Value;
            }
            finally
            {
                LocalFree(descriptor);
            }
        }
    }

    static class Job
    {
        const int ExtendedLimits = 9;
        const uint KillOnJobClose = 0x2000;

        [StructLayout(LayoutKind.Sequential)]
        struct Limits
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

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        static extern IntPtr CreateJobObjectW(IntPtr security, string name);

        [DllImport("kernel32.dll")]
        static extern bool SetInformationJobObject(IntPtr job, int kind, ref Limits limits, int size);

        [DllImport("kernel32.dll")]
        public static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);

        [DllImport("kernel32.dll")]
        public static extern bool CloseHandle(IntPtr handle);

        [DllImport("kernel32.dll")]
        public static extern int GetOEMCP();

        // A job that ends everything in it when its last handle closes, as when the helper ends.
        public static IntPtr Make()
        {
            IntPtr job = CreateJobObjectW(IntPtr.Zero, null);
            if (job == IntPtr.Zero) return job;
            var limits = new Limits();
            limits.LimitFlags = KillOnJobClose;
            SetInformationJobObject(job, ExtendedLimits, ref limits, Marshal.SizeOf(typeof(Limits)));
            return job;
        }
    }
}
