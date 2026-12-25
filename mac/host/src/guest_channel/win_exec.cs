using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.NetworkInformation;
using System.Text;
using System.Threading;

public sealed class GhExecResult {
    public bool Ok;
    public string Error;
    public int ExitCode;
    public string Stdout;
    public string Stderr;
    public bool TimedOut;
}

public static class GhExec {
    const int MAX_OUTPUT_BYTES = 192 * 1024;
    const int MIN_TIMEOUT_MS = 100;
    const int MAX_TIMEOUT_MS = 300000;
    const int DEFAULT_TIMEOUT_MS = 30000;

    static string QuoteArg(string arg) {
        if (arg == null || arg.Length == 0) return "\"\"";
        bool needsQuotes = false;
        for (int i = 0; i < arg.Length; i++) {
            char c = arg[i];
            if (c == ' ' || c == '\t' || c == '"' || c == '\r' || c == '\n') {
                needsQuotes = true;
                break;
            }
        }
        if (!needsQuotes) return arg;
        var sb = new StringBuilder();
        sb.Append('"');
        int backslashes = 0;
        for (int i = 0; i < arg.Length; i++) {
            char c = arg[i];
            if (c == '\\') {
                backslashes++;
            } else if (c == '"') {
                sb.Append('\\', backslashes * 2 + 1);
                sb.Append('"');
                backslashes = 0;
            } else {
                if (backslashes > 0) {
                    sb.Append('\\', backslashes);
                    backslashes = 0;
                }
                sb.Append(c);
            }
        }
        if (backslashes > 0) sb.Append('\\', backslashes * 2);
        sb.Append('"');
        return sb.ToString();
    }

    static string JoinArgs(string[] argv) {
        if (argv.Length <= 1) return "";
        var sb = new StringBuilder();
        for (int i = 1; i < argv.Length; i++) {
            if (i > 1) sb.Append(' ');
            sb.Append(QuoteArg(argv[i]));
        }
        return sb.ToString();
    }

    static Thread StartDrain(Stream stream, MemoryStream dest) {
        var t = new Thread(delegate() {
            var buf = new byte[8192];
            try {
                while (true) {
                    int n = stream.Read(buf, 0, buf.Length);
                    if (n <= 0) break;
                    int room = MAX_OUTPUT_BYTES - (int)dest.Length;
                    if (room > 0) {
                        dest.Write(buf, 0, Math.Min(n, room));
                    }
                }
            } catch {
            }
        });
        t.IsBackground = true;
        t.Start();
        return t;
    }

    public static GhExecResult Run(string[] argv, string command, string cwd, int timeoutMs) {
        var res = new GhExecResult { Ok = false, Error = "", ExitCode = 0, Stdout = "", Stderr = "", TimedOut = false };
        string fileName;
        string arguments;
        if (argv != null && argv.Length > 0 && !string.IsNullOrEmpty(argv[0])) {
            fileName = argv[0];
            arguments = JoinArgs(argv);
        } else if (!string.IsNullOrWhiteSpace(command)) {
            fileName = "cmd.exe";
            arguments = "/d /c " + command;
        } else {
            res.Error = "exec requires non-empty argv or command.";
            return res;
        }

        if (timeoutMs <= 0) timeoutMs = DEFAULT_TIMEOUT_MS;
        if (timeoutMs < MIN_TIMEOUT_MS) timeoutMs = MIN_TIMEOUT_MS;
        if (timeoutMs > MAX_TIMEOUT_MS) timeoutMs = MAX_TIMEOUT_MS;

        var psi = new ProcessStartInfo();
        psi.FileName = fileName;
        psi.Arguments = arguments;
        psi.UseShellExecute = false;
        psi.CreateNoWindow = true;
        psi.RedirectStandardInput = true;
        psi.RedirectStandardOutput = true;
        psi.RedirectStandardError = true;
        if (!string.IsNullOrEmpty(cwd)) {
            if (!Directory.Exists(cwd)) {
                res.Error = "Working directory does not exist: " + cwd;
                return res;
            }
            psi.WorkingDirectory = cwd;
        }

        var outBuf = new MemoryStream();
        var errBuf = new MemoryStream();
        var utf8 = new UTF8Encoding(false, false);

        try {
            using (var proc = Process.Start(psi)) {
                if (proc == null) {
                    res.Error = "Failed to start process.";
                    return res;
                }
                try { proc.StandardInput.Close(); } catch {}
                var tOut = StartDrain(proc.StandardOutput.BaseStream, outBuf);
                var tErr = StartDrain(proc.StandardError.BaseStream, errBuf);
                bool exited = proc.WaitForExit(timeoutMs);
                if (!exited) {
                    try { proc.Kill(); } catch {}
                    try { proc.WaitForExit(1000); } catch {}
                    tOut.Join(1000);
                    tErr.Join(1000);
                    res.Ok = true;
                    res.ExitCode = 124;
                    res.TimedOut = true;
                    res.Stdout = utf8.GetString(outBuf.ToArray());
                    res.Stderr = utf8.GetString(errBuf.ToArray());
                    return res;
                }
                tOut.Join(2000);
                tErr.Join(2000);
                res.Ok = true;
                res.ExitCode = proc.ExitCode;
                res.TimedOut = false;
                res.Stdout = utf8.GetString(outBuf.ToArray());
                res.Stderr = utf8.GetString(errBuf.ToArray());
                return res;
            }
        } catch (Exception ex) {
            res.Error = ex.Message;
            return res;
        }
    }

    public static int[] ListeningTcpPorts() {
        var ports = new HashSet<int>();
        try {
            var listeners = IPGlobalProperties.GetIPGlobalProperties().GetActiveTcpListeners();
            foreach (var ep in listeners) {
                if (ep == null || ep.Address == null) continue;
                if (IPAddress.IsLoopback(ep.Address)) continue;
                if (ep.Port >= 1 && ep.Port <= 65535) {
                    ports.Add(ep.Port);
                }
            }
        } catch {
        }
        var sorted = new int[ports.Count];
        ports.CopyTo(sorted);
        Array.Sort(sorted);
        return sorted;
    }
}
