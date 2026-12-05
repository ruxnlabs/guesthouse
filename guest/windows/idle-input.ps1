# Run once by idle.ps1 in the user's session, as that user, by the session's helper, and only there can
# Windows say when this session last had a key or the mouse. It says the seconds since then.
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class GpupvInput {
    [StructLayout(LayoutKind.Sequential)]
    struct Last { public uint Size; public uint Time; }
    [DllImport("user32.dll")]
    static extern bool GetLastInputInfo(ref Last info);
    [DllImport("kernel32.dll")]
    static extern uint GetTickCount();
    // Both are 32-bit tick counts that wrap, so the difference is taken in 32 bits too.
    public static long Milliseconds() {
        Last info = new Last();
        info.Size = (uint)Marshal.SizeOf(typeof(Last));
        if (!GetLastInputInfo(ref info)) return -1;
        return unchecked(GetTickCount() - info.Time);
    }
}
'@
$milliseconds = [GpupvInput]::Milliseconds()
if ($milliseconds -ge 0) { [math]::Floor($milliseconds / 1000) }
