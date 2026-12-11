// SPDX-License-Identifier: GPL-2.0-or-later
//! Guest-side PowerShell scripts for a Windows 11 ARM install: writing status markers back to
//! the `RUXN` stick, installing the graphics driver, virtio-win's drivers and the clipboard's helper
//! at first logon, and saving the single paravirtualized display topology on the first start
//! under the driver.

use super::{STICK_LABEL, driver, marker};
use crate::driver_update::clipboard_parts::Part;
use crate::install::virtio_win;

/// The first logon's script, on the stick beside the driver's files. Windows takes at most 1024
/// characters in a first logon command, and the script is longer: put in the command whole, it
/// made Setup 26300 stop with "Windows could not complete the installation".
pub const FIRST_LOGON_FILE: &str = "guesthouse-first-logon.ps1";

/// The first start's script, run after the driver install reboots Windows: saves our display
/// alone at (0,0) so Windows' basic display adapter does not remain as a second monitor, then
/// reports that the guest came up.
pub const FIRST_START_FILE: &str = "guesthouse-first-start.ps1";

/// Pre-allocated 8.3 status file on the `RUXN` FAT16 stick. Client Windows 11 ARM64 ships no
/// inbox COM1 driver for QEMU's PL011 UART, so the guest writes its marker lines here with
/// write-through I/O and the host reads them directly from the stick image.
pub const STATUS_FILE: &str = "GHSTAT.TXT";

/// Size of the pre-allocated status file in bytes. Fixed at stick creation so the guest only
/// overwrites existing sectors without modifying FAT allocation tables.
pub const STATUS_BYTES: usize = 4096;

/// The clipboard's helper, from `guest/drivers/windows-pvg/clipboard/`: its source, which the guest
/// compiles, and the script that compiles it and has it start at every sign-in. Both go on the stick
/// beside the first logon's script, which runs the install from there.
pub const CLIPBOARD_SOURCE_FILE: &str = "guesthouse-clipboard.cs";
pub const CLIPBOARD_INSTALL_FILE: &str = "guesthouse-clipboard-install.ps1";
const CLIPBOARD_SOURCE: &str =
    include_str!("../../../../../guest/drivers/windows-pvg/clipboard/guesthouse-clipboard.cs");
const CLIPBOARD_INSTALL: &str =
    include_str!("../../../../../guest/drivers/windows-pvg/clipboard/guesthouse-clipboard-install.ps1");

/// The clipboard helper's files as they go on the stick: each one's name there and its text.
pub fn clipboard_helper_files() -> [(&'static str, &'static str); 2] {
    [(CLIPBOARD_SOURCE_FILE, CLIPBOARD_SOURCE), (CLIPBOARD_INSTALL_FILE, CLIPBOARD_INSTALL)]
}

/// Everything the clipboard needs on the install stick: the helper's two files and the scripts of
/// the clipboard's two update entries, which the first logon runs so the Mac hears that both went
/// in (`driver_update::clipboard_parts`).
pub fn clipboard_files() -> Vec<(&'static str, String)> {
    let mut files: Vec<(&'static str, String)> =
        clipboard_helper_files().into_iter().map(|(name, text)| (name, text.to_owned())).collect();
    for part in Part::ALL {
        files.push((part.entry().file, part.script()));
    }
    files
}

/// virtio-win's INFs the first logon gives `pnputil` itself, as a PowerShell list: all but the
/// serial ports', which its update entry puts in and checks.
fn virtio_infs() -> String {
    let quoted: Vec<String> = virtio_win::DRIVERS
        .iter()
        .filter(|driver| driver.inf != virtio_win::SERIAL.inf)
        .map(|driver| format!("'{}'", driver.inf))
        .collect();
    quoted.join(", ")
}

/// The clipboard's entries' scripts as a PowerShell list, in the order the first logon runs them.
fn clipboard_entries() -> String {
    let quoted: Vec<String> = Part::ALL.iter().map(|part| format!("'{}'", part.entry().file)).collect();
    quoted.join(", ")
}

/// Keep trying at sign-in until the display is verified. Both the script and its registration
/// belong to the installing account so its ordinary desktop session can remove them.
const FIRST_START_RUN_KEY: &str = r"HKCU:\Software\Microsoft\Windows\CurrentVersion\Run";

/// PowerShell helper function `Say` that appends a marker line to `GHSTAT.TXT` on the stick
/// (flushing straight through to disk) and also tries COM1 in case a serial driver exists.
pub(crate) fn say_helper() -> String {
    format!(
        r#"function Say([string]$Drive, [string]$Line, [switch]$Required) {{
  $sent = $false
  if ($Drive) {{
    try {{
      $path = '{{0}}:\{status}' -f $Drive
      $bytes = [System.Text.Encoding]::UTF8.GetBytes($Line + "`n")
      $fs = New-Object System.IO.FileStream($path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::ReadWrite, {size}, [System.IO.FileOptions]::WriteThrough)
      try {{
        $buf = New-Object byte[] $fs.Length
        $n = $fs.Read($buf, 0, $buf.Length)
        $pos = [Array]::IndexOf($buf, [byte]0)
        if ($pos -lt 0) {{ $pos = $n }}
        if ($pos + $bytes.Length -le $buf.Length) {{
          $fs.Position = $pos
          $fs.Write($bytes, 0, $bytes.Length)
          $fs.Flush($true)
          $sent = $true
        }}
      }} finally {{
        $fs.Close()
      }}
      try {{ Write-VolumeCache -DriveLetter $Drive }} catch {{}}
    }} catch {{}}
  }}
  try {{
    $p = New-Object System.IO.Ports.SerialPort COM1,115200
    $p.Open()
    $p.WriteLine($Line)
    $sent = $true
    $p.Close()
  }} catch {{}}
  if ($Required -and -not $sent) {{ throw 'Could not report first start to Guesthouse' }}
}}
"#,
        status = STATUS_FILE,
        size = STATUS_BYTES,
    )
}

/// The first logon's command in `autounattend.xml`: find the stick and run its script.
/// Uses `-f` formatting because `(Get-Volume).DriveLetter` is `[System.Char]` in PowerShell,
/// where `$d + '...'` throws a type conversion error.
pub(super) fn first_logon_command() -> String {
    format!(
        "$d = (Get-Volume -FileSystemLabel {label}).DriveLetter; \
         if ($d) {{ & ('{{0}}:\\{file}' -f $d) }} else {{ \
         try {{ $p = New-Object System.IO.Ports.SerialPort COM1,115200; $p.Open(); \
         $p.WriteLine('{failed} 0xstick'); $p.Close() }} catch {{}} }}",
        label = STICK_LABEL,
        file = FIRST_LOGON_FILE,
        failed = marker::DRIVER_FAILED,
    )
}

/// Keeps the display from turning off. A virtual machine's display saves nothing by it, and a
/// press of the power button while it is off is spent waking it, so the app's Shut Down did not
/// shut Windows down (measured on Windows 11 ARM). The same as `guest/windows/setup.ps1` sets.
const DISPLAY_STAYS_ON: &str = "\
powercfg /change monitor-timeout-ac 0
powercfg /change monitor-timeout-dc 0
# The answer file signs in by itself for its first 3 logons only; without the count it keeps doing so.
Remove-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon' -Name AutoLogonCount -ErrorAction SilentlyContinue
# Fast startup resumes the last session at the next start, and the start-time task then does not run.
Set-ItemProperty 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Power' -Name HiberbootEnabled -Value 0 -Type DWord";

/// What the first logon runs: report system installed, keep the display on, register the
/// start-time task (`driver_update::windows_task`), trust the driver certificate, run the
/// package's `install.ps1`, check the driver is in Windows' driver store, install virtio-win's
/// drivers and the clipboard's helper that are on the stick, queue `FIRST_START_FILE` in
/// the account’s sign-in key, and reboot. The display and the task come before the driver, so a driver that fails
/// still leaves a machine that shuts down from the app and can take a newer driver at a later
/// start. Test signing is turned on in the answer file's `specialize` pass, one
/// start earlier: it takes effect only at the next start, and without it Windows refuses the
/// driver (0xE0000243). It is turned on here again for a guest that was set up by hand.
/// What the first logon runs with default remote access (both off).
pub fn first_logon_script() -> String {
    first_logon_script_with(crate::install::remote_access::RemoteAccess::default())
}

pub fn first_logon_script_with(access: crate::install::remote_access::RemoteAccess) -> String {
    let remote = crate::install::remote_access::windows_script(access);
    let remote_block = if remote.is_empty() { String::new() } else { format!("\n{remote}") };
    format!(
        r#"{say}
$d = [string](Get-Volume -FileSystemLabel {label}).DriveLetter
if (-not $d) {{ Say '' '{failed} 0xstick'; exit 1 }}
Say $d '{installed}'
{display_stays_on}{remote_block}
# The start-time task, which later puts newer drivers in from a stick the Mac attaches.
& powershell -NoProfile -ExecutionPolicy Bypass -File ("{{0}}:\{start_task}" -f $d) -Register
certutil -addstore -f Root ("{{0}}:\{cer}" -f $d)
certutil -addstore -f TrustedPublisher ("{{0}}:\{cer}" -f $d)
bcdedit /set testsigning on
& powershell -NoProfile -ExecutionPolicy Bypass -File ("{{0}}:\{script}" -f $d)
$code = $LASTEXITCODE
if ($code -ne 0) {{
  Say $d ('{failed} 0x{{0:x8}}' -f $code)
  exit 1
}}
# The package's word is not taken alone: the driver must be in Windows' driver store.
if (-not (Get-ChildItem "$env:windir\System32\DriverStore\FileRepository" -Directory -Filter '{inf}_*')) {{
  Say $d '{failed} 0xnostore'
  exit 1
}}
# virtio-win's network driver, when the stick carries it.
foreach ($name in {virtio_infs}) {{
  $virtioInf = ('{{0}}:\{{1}}' -f $d, $name)
  if (Test-Path $virtioInf) {{
    pnputil /add-driver $virtioInf /install | Out-Null
  }}
}}
# The serial ports' driver and the clipboard's helper, through the entries a later update runs,
# so their result lines tell the Mac both are in. The machine works without them, so their
# failing stops nothing.
foreach ($name in {clipboard_entries}) {{
  $said = @(& powershell -NoProfile -ExecutionPolicy Bypass -File ('{{0}}:\{{1}}' -f $d, $name) -Drive $d 2>$null |
    ForEach-Object {{ [string]$_ }} | Where-Object {{ $_.StartsWith('{says}') }}) | Select-Object -Last 1
  if ($said) {{ Say $d $said }}
}}
$agentInstaller = ('{{0}}:\{agent_install}' -f $d)
if (Test-Path $agentInstaller) {{
  $said = @(& powershell -NoProfile -ExecutionPolicy Bypass -File $agentInstaller -Drive $d 2>$null |
    ForEach-Object {{ [string]$_ }} | Where-Object {{ $_.StartsWith('{says}') }}) | Select-Object -Last 1
  if ($said) {{ Say $d $said }}
}}
try {{
  $path = Join-Path $env:LOCALAPPDATA '{first_start}'
  Copy-Item -Force ("{{0}}:\{first_start}" -f $d) $path -ErrorAction Stop
  if (-not (Test-Path '{run_key}')) {{ New-Item -Path '{run_key}' -ErrorAction Stop | Out-Null }}
  Set-ItemProperty -Path '{run_key}' -Name GuesthouseFirstStart -Value ('powershell -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "{{0}}"' -f $path) -ErrorAction Stop
}} catch {{
  Say $d '{failed} 0xfirststart'
  exit 1
}}
Say $d '{ok}'
shutdown /r /t 5
"#,
        say = say_helper(),
        display_stays_on = DISPLAY_STAYS_ON,
        label = STICK_LABEL,
        cer = driver::CERTIFICATE,
        script = driver::SCRIPT,
        inf = driver::INF,
        virtio_infs = virtio_infs(),
        clipboard_entries = clipboard_entries(),
        agent_install = crate::guest_channel::scripts::WIN_INSTALL_FILE,
        says = marker::GUEST_SAYS,
        installed = marker::SYSTEM_INSTALLED,
        ok = marker::DRIVER_INSTALLED,
        failed = marker::DRIVER_FAILED,
        first_start = FIRST_START_FILE,
        run_key = FIRST_START_RUN_KEY,
        start_task = crate::driver_update::windows_task::START_TASK_FILE,
    )
}

/// What runs on the first start after the driver install reboots Windows: makes `ruxnwddm`'s
/// output (hybrid or standalone Kosmodrom) the only active display at (0,0) and saves that topology to
/// Windows' display database so the basic display adapter does not remain as a second monitor,
/// then reports the driver's version as Windows has it and `guesthouse: first start ok`.
pub fn first_start_script() -> String {
    format!(
        r#"{say}
$code = @'
using System;
using System.Runtime.InteropServices;

public static class GhDispCfg {{
    const uint QDC_ALL_PATHS = 1;
    const uint QDC_ONLY_ACTIVE_PATHS = 2;
    const uint PATH_ACTIVE = 1;
    const uint MODE_INVALID = 0xFFFFFFFF;
    const uint SDC_USE_SUPPLIED_DISPLAY_CONFIG = 0x20;
    const uint SDC_APPLY = 0x80;
    const uint SDC_SAVE_TO_DATABASE = 0x200;
    const uint SDC_ALLOW_CHANGES = 0x400;
    const uint GET_ADAPTER_NAME = 4;

    [StructLayout(LayoutKind.Sequential)]
    public struct PathInfo {{
        public uint srcLuidLow;
        public int srcLuidHigh;
        public uint srcId;
        public uint srcModeIdx;
        public uint srcStatus;
        public uint tgtLuidLow;
        public int tgtLuidHigh;
        public uint tgtId;
        public uint tgtModeIdx;
        public uint outputTech;
        public uint rotation;
        public uint scaling;
        public uint refreshNum;
        public uint refreshDen;
        public uint scanLine;
        public int targetAvailable;
        public uint tgtStatus;
        public uint flags;
    }}

    [StructLayout(LayoutKind.Sequential)]
    public struct ModeInfo {{
        public uint infoType;
        public uint id;
        public uint luidLow;
        public int luidHigh;
        // DISPLAYCONFIG_MODE_INFO's union is 48 bytes. Keep the whole target mode when
        // passing it back. A source mode's signed desktop position starts at byte 28.
        public uint width, height, pixelFormat;
        public int x, y;
        public uint w5, w6, w7, w8, w9, w10, w11;
    }}

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct AdapterName {{
        public uint type;
        public uint size;
        public uint luidLow;
        public int luidHigh;
        public uint id;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
        public string path;
    }}

    [DllImport("user32.dll")]
    static extern int GetDisplayConfigBufferSizes(uint flags, out uint numPaths, out uint numModes);

    [DllImport("user32.dll")]
    static extern int QueryDisplayConfig(uint flags, ref uint numPaths, [Out] PathInfo[] paths, ref uint numModes, [Out] ModeInfo[] modes, IntPtr topo);

    [DllImport("user32.dll")]
    static extern int SetDisplayConfig(uint numPaths, [In] PathInfo[] paths, uint numModes, [In] ModeInfo[] modes, uint flags);

    [DllImport("user32.dll")]
    static extern int DisplayConfigGetDeviceInfo(ref AdapterName info);

    static bool IsOurs(uint low, int high) {{
        AdapterName name = new AdapterName();
        name.type = GET_ADAPTER_NAME;
        name.size = (uint)Marshal.SizeOf(typeof(AdapterName));
        name.luidLow = low;
        name.luidHigh = high;
        Check(DisplayConfigGetDeviceInfo(ref name), "get adapter name");
        return name.path != null && (name.path.IndexOf(@"PCI#VEN_106B&DEV_EEEE", StringComparison.OrdinalIgnoreCase) >= 0 ||
            name.path.IndexOf(@"PCI#VEN_1AF4&DEV_10F1", StringComparison.OrdinalIgnoreCase) >= 0);
    }}

    static void Check(int result, string operation) {{
        if (result != 0) throw new InvalidOperationException(operation + " returned " + result);
    }}

    static void Query(uint flags, out PathInfo[] paths, out ModeInfo[] modes) {{
        uint pc, mc;
        Check(GetDisplayConfigBufferSizes(flags, out pc, out mc), "size display buffers");
        paths = new PathInfo[Math.Max(pc, 1)];
        modes = new ModeInfo[Math.Max(mc, 1)];
        Check(QueryDisplayConfig(flags, ref pc, paths, ref mc, modes, IntPtr.Zero), "query display paths");
        // The size call gives upper bounds. Only the counts written by the query are valid.
        Array.Resize(ref paths, (int)pc);
        Array.Resize(ref modes, (int)mc);
    }}

    static bool Ours(PathInfo p) {{
        return IsOurs(p.srcLuidLow, p.srcLuidHigh);
    }}

    public static void SaveSolo() {{
        PathInfo[] paths;
        ModeInfo[] modes;
        Query(QDC_ONLY_ACTIVE_PATHS, out paths, out modes);
        int index = Array.FindIndex(paths, Ours);
        if (index < 0) {{
            Query(QDC_ALL_PATHS, out paths, out modes);
            index = Array.FindIndex(paths, p => p.targetAvailable != 0 && Ours(p));
            if (index < 0) throw new InvalidOperationException("Guesthouse display is not available yet");
            PathInfo available = paths[index];
            available.flags |= PATH_ACTIVE;
            available.srcModeIdx = available.tgtModeIdx = MODE_INVALID;
            Check(SetDisplayConfig(1, new[] {{ available }}, 0, null,
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES), "activate display");
            Query(QDC_ONLY_ACTIVE_PATHS, out paths, out modes);
            index = Array.FindIndex(paths, Ours);
            if (index < 0) throw new InvalidOperationException("Guesthouse display is not active yet");
        }}
        PathInfo only = paths[index];
        if (only.srcModeIdx >= modes.Length || only.tgtModeIdx >= modes.Length ||
            modes[only.srcModeIdx].infoType != 1 || modes[only.tgtModeIdx].infoType != 2)
            throw new InvalidOperationException("Guesthouse display modes are not available yet");
        ModeInfo src = modes[only.srcModeIdx], tgt = modes[only.tgtModeIdx];
        src.x = src.y = 0;
        only.srcModeIdx = 0;
        only.tgtModeIdx = 1;
        Check(SetDisplayConfig(1, new[] {{ only }}, 2, new[] {{ src, tgt }},
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE | SDC_ALLOW_CHANGES),
            "save display topology");

        Query(QDC_ONLY_ACTIVE_PATHS, out paths, out modes);
        if (paths.Length != 1 || !Ours(paths[0]) || paths[0].srcModeIdx >= modes.Length)
            throw new InvalidOperationException("Guesthouse display is not the only active display");
        src = modes[paths[0].srcModeIdx];
        if (src.infoType != 1 || src.x != 0 || src.y != 0)
            throw new InvalidOperationException("Guesthouse display is not at the desktop origin");
    }}
}}
'@
$d = [string](Get-Volume -FileSystemLabel {label} -ErrorAction SilentlyContinue).DriveLetter
try {{
  Add-Type -TypeDefinition $code -Language CSharp -ErrorAction Stop
  for ($i = 1; ; $i++) {{
    try {{ [GhDispCfg]::SaveSolo(); break }}
    catch {{
      if ($i -ge 60) {{ throw }}
      Start-Sleep -Seconds 2
    }}
  }}
}} catch {{
  $reason = $_.Exception.GetBaseException().Message -replace '[\r\n]+', ' '
  Say $d ('{display_failed} ' + $reason)
  exit 1
}}
{version_function}$version = Get-GuesthouseDriverVersion
if ($version) {{ Say $d ('{version_line} ' + $version) }}
Say $d '{first_start}' -Required
Remove-ItemProperty -Path '{run_key}' -Name GuesthouseFirstStart -ErrorAction Stop
Remove-Item -LiteralPath $PSCommandPath -Force
"#,
        say = say_helper(),
        label = STICK_LABEL,
        first_start = marker::FIRST_START,
        display_failed = marker::DISPLAY_FAILED,
        run_key = FIRST_START_RUN_KEY,
        version_function = crate::driver_update::windows_task::driver_version_function(),
        version_line = crate::driver_update::report::version_line_start(),
    )
}
