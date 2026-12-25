using System;
using System.Diagnostics;
using System.Runtime.InteropServices;

public static class GhMemTrim {
    const uint TOKEN_ADJUST_PRIVILEGES = 0x0020;
    const uint TOKEN_QUERY = 0x0008;
    const uint SE_PRIVILEGE_ENABLED = 0x0002;
    const uint PROCESS_SET_QUOTA = 0x0100;
    const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
    const int SystemMemoryListInformation = 80;
    const int MemoryEmptyWorkingSets = 2;
    const int MemoryFlushModifiedList = 3;
    const int MemoryPurgeStandbyList = 4;
    const int MemoryPurgeLowPriorityStandbyList = 5;
    const long WarnCooldownMs = 20000;
    const long CriticalCooldownMs = 4000;

    static readonly object Gate = new object();
    static readonly Stopwatch Clock = Stopwatch.StartNew();
    static long lastAnyMs = -100000;
    static long lastCriticalMs = -100000;
    static bool privsAttempted = false;

    [StructLayout(LayoutKind.Sequential)]
    struct MEMORYSTATUSEX {
        public uint dwLength;
        public uint dwMemoryLoad;
        public ulong ullTotalPhys;
        public ulong ullAvailPhys;
        public ulong ullTotalPageFile;
        public ulong ullAvailPageFile;
        public ulong ullTotalVirtual;
        public ulong ullAvailVirtual;
        public ulong ullAvailExtendedVirtual;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct PERFORMANCE_INFORMATION {
        public uint cb;
        public IntPtr CommitTotal;
        public IntPtr CommitLimit;
        public IntPtr CommitPeak;
        public IntPtr PhysicalTotal;
        public IntPtr PhysicalAvailable;
        public IntPtr SystemCache;
        public IntPtr KernelTotal;
        public IntPtr KernelPaged;
        public IntPtr KernelNonpaged;
        public IntPtr PageSize;
        public uint HandleCount;
        public uint ProcessCount;
        public uint ThreadCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct LUID {
        public uint LowPart;
        public int HighPart;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct TOKEN_PRIVILEGES {
        public uint PrivilegeCount;
        public LUID Luid;
        public uint Attributes;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GlobalMemoryStatusEx(ref MEMORYSTATUSEX buffer);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")]
    static extern IntPtr GetCurrentProcess();
    [DllImport("psapi.dll", SetLastError = true)]
    static extern bool GetPerformanceInfo(ref PERFORMANCE_INFORMATION info, uint size);
    [DllImport("psapi.dll", SetLastError = true)]
    static extern bool EmptyWorkingSet(IntPtr hProcess);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool LookupPrivilegeValueW(string system, string name, out LUID luid);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool AdjustTokenPrivileges(IntPtr token, bool disableAll, ref TOKEN_PRIVILEGES state, uint len, IntPtr prev, IntPtr retLen);
    [DllImport("ntdll.dll")]
    static extern int NtSetSystemInformation(int infoClass, ref int info, int infoLength);

    static void EnablePrivilege(string name) {
        IntPtr token = IntPtr.Zero;
        try {
            if (!OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, out token)) return;
            LUID luid;
            if (!LookupPrivilegeValueW(null, name, out luid)) return;
            TOKEN_PRIVILEGES tp = new TOKEN_PRIVILEGES {
                PrivilegeCount = 1,
                Luid = luid,
                Attributes = SE_PRIVILEGE_ENABLED
            };
            AdjustTokenPrivileges(token, false, ref tp, (uint)Marshal.SizeOf(typeof(TOKEN_PRIVILEGES)), IntPtr.Zero, IntPtr.Zero);
        } finally {
            if (token != IntPtr.Zero) CloseHandle(token);
        }
    }

    static void ReadMemory(out long availKib, out long cachedKib) {
        availKib = 0;
        cachedKib = 0;
        MEMORYSTATUSEX ms = new MEMORYSTATUSEX { dwLength = (uint)Marshal.SizeOf(typeof(MEMORYSTATUSEX)) };
        if (GlobalMemoryStatusEx(ref ms)) {
            availKib = (long)(ms.ullAvailPhys / 1024UL);
        }
        PERFORMANCE_INFORMATION pi = new PERFORMANCE_INFORMATION { cb = (uint)Marshal.SizeOf(typeof(PERFORMANCE_INFORMATION)) };
        if (GetPerformanceInfo(ref pi, pi.cb)) {
            long pageSize = pi.PageSize.ToInt64();
            if (pageSize > 0) {
                cachedKib = (pi.SystemCache.ToInt64() * pageSize) / 1024L;
                if (availKib == 0) availKib = (pi.PhysicalAvailable.ToInt64() * pageSize) / 1024L;
            }
        }
    }

    static void IssueMemoryListCommand(int cmd) {
        int val = cmd;
        try { NtSetSystemInformation(SystemMemoryListInformation, ref val, sizeof(int)); } catch {}
    }

    // Returns [throttled(0|1), freedKib, memAvailableKib, cachedKib, trimmedProcesses].
    public static long[] Trim(string level, bool force) {
        bool critical = string.Equals(level, "critical", StringComparison.OrdinalIgnoreCase);
        lock (Gate) {
            long nowMs = Clock.ElapsedMilliseconds;
            bool blocked = !force && (critical
                ? (nowMs - lastCriticalMs) < CriticalCooldownMs
                : (nowMs - lastAnyMs) < WarnCooldownMs);
            long beforeAvail, beforeCached;
            ReadMemory(out beforeAvail, out beforeCached);
            if (blocked) {
                return new long[] { 1, 0, beforeAvail, beforeCached, 0 };
            }
            if (!privsAttempted) {
                privsAttempted = true;
                EnablePrivilege("SeProfileSingleProcessPrivilege");
                EnablePrivilege("SeIncreaseQuotaPrivilege");
            }
            int selfPid = Process.GetCurrentProcess().Id;
            long trimmed = 0;
            Process[] procs = Process.GetProcesses();
            foreach (Process p in procs) {
                try {
                    int pid = p.Id;
                    if (pid <= 4 || pid == selfPid) continue;
                    IntPtr h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA, false, pid);
                    if (h != IntPtr.Zero) {
                        try {
                            if (EmptyWorkingSet(h)) trimmed++;
                        } finally {
                            CloseHandle(h);
                        }
                    }
                } catch {} finally {
                    p.Dispose();
                }
            }
            IssueMemoryListCommand(MemoryEmptyWorkingSets);
            IssueMemoryListCommand(MemoryFlushModifiedList);
            if (critical) {
                IssueMemoryListCommand(MemoryPurgeLowPriorityStandbyList);
                IssueMemoryListCommand(MemoryPurgeStandbyList);
            }
            lastAnyMs = Clock.ElapsedMilliseconds;
            if (critical) lastCriticalMs = lastAnyMs;
            long afterAvail, afterCached;
            ReadMemory(out afterAvail, out afterCached);
            long freed = afterAvail > beforeAvail ? (afterAvail - beforeAvail) : 0;
            return new long[] { 0, freed, afterAvail, afterCached, trimmed };
        }
    }
}
