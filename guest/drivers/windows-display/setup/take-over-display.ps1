# Makes our indirect display the only display. Runs in the session at the console, as its user, as Windows only lets a session change this.
# It does nothing once that's so: Windows remembers the arrangement, for this set of monitors, in its own database.
# Nor beside a display on a real GPU: see Is-Real-Gpu.
# Usage: take-over-display.ps1 WIDTH HEIGHT HZ
# It says what it did, with the time, and whatever ran it keeps that: the session's helper in the
# guest's console log, or the host in its own log.
param([int]$Width = 1920, [int]$Height = 1080, [int]$Hz = 60)
# Ours is the adapter whose monitor is the driver's (its EDID's GHS0001). Not the name, as remoteman's
# display is called "RDPUDD Chained DD" too.
$ourMonitor = 'MONITOR\GHS0001\*'
$hardwareId = 'Root\GuesthouseDisplay'
$tries = 30
$pauseSeconds = 1
$attachedToDesktop = 1
$primaryDevice = 4

$source = @'
using System; using System.Runtime.InteropServices;
public class Screens {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] public struct DM {
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=32)] public string Name; public short a, b, Size, Extra;
    public int Fields, x, y, Orient, Fixed; public short c1, c2, c3, c4, c5;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=32)] public string Form; public short LogPix, Bits;
    public int W, H, DFlags, Freq, i1, i2, i3, i4, i5, i6, i7, i8; }
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] public struct DD {
    public int cb; [MarshalAs(UnmanagedType.ByValTStr, SizeConst=32)] public string Name;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string Str; public int Flags;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string Id;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string Key; }
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool EnumDisplayDevices(string d, uint i, ref DD dd, uint f);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool EnumDisplaySettings(string d, int mode, ref DM dm);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int ChangeDisplaySettingsEx(string d, ref DM dm, IntPtr w, uint flags, IntPtr p);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int ChangeDisplaySettingsEx(string d, IntPtr dm, IntPtr w, uint flags, IntPtr p);
}
'@
Add-Type $source
function Say($text) { "$(Get-Date -Format s) $text" }

function All-Displays {
    for ($i = 0; $i -lt 16; $i++) {
        $device = New-Object Screens+DD
        $device.cb = [Runtime.InteropServices.Marshal]::SizeOf($device)
        if (-not [Screens]::EnumDisplayDevices([NullString]::Value, $i, [ref]$device, 0)) { break }
        $device
    }
}

function Has-Our-Monitor($adapter) {
    for ($i = 0; $i -lt 16; $i++) {
        $monitor = New-Object Screens+DD
        $monitor.cb = [Runtime.InteropServices.Marshal]::SizeOf($monitor)
        if (-not [Screens]::EnumDisplayDevices($adapter, $i, [ref]$monitor, 0)) { return $false }
        if ($monitor.Id -like $ourMonitor) { return $true }
    }
    $false
}

# Whether an adapter, by its device ID, is a real GPU: one on PCI other than QEMU's VGA, the VM's own screen.
# Then this Windows was started on a real PC, as in a dual boot, where nothing shows our display. A display
# with no PCI adapter, as remoteman's, is the VM's. Not by name: a real GPU with no driver is Basic Display too.
function Is-Real-Gpu($adapterId) { $adapterId -like 'PCI\*' -and $adapterId -notlike 'PCI\VEN_1234&DEV_1111&*' }

# What Windows has of our display's device: 'none' when the driver isn't in, 'off' when someone
# disabled it, a problem code when Windows couldn't start it, or 'up'. Only then can its monitor come.
function Get-OurDevice {
    $device = @(Get-CimInstance Win32_PnPEntity -Filter "PNPClass = 'Display'" -ErrorAction SilentlyContinue |
            Where-Object { @($_.HardwareID) -contains $hardwareId }) | Select-Object -First 1
    if (-not $device) { return 'none' }
    $disabled = 22
    switch ($device.ConfigManagerErrorCode) {
        0 { 'up' }
        $disabled { 'off' }
        default { "problem $($device.ConfigManagerErrorCode)" }
    }
}

# Waiting for a monitor that can't come would only hold up the rest of the console's work.
$device = Get-OurDevice
if ($device -ne 'up') { Say "our display's device is $device, leaving things as they are"; return }

$ours = $null
for ($try = 0; $try -lt $tries -and -not $ours; $try++) {
    $ours = All-Displays | Where-Object { Has-Our-Monitor $_.Name } | Select-Object -First 1
    if (-not $ours) { Start-Sleep $pauseSeconds }
}
if (-not $ours) { Say 'our display never came up, leaving things as they are'; return }

$others = @(All-Displays | Where-Object { $_.Name -ne $ours.Name -and ($_.Flags -band $attachedToDesktop) })
if (($ours.Flags -band $primaryDevice) -and $others.Count -eq 0) { Say "$($ours.Name) is already the only display"; return }
$real = $others | Where-Object { Is-Real-Gpu $_.Id } | Select-Object -First 1
if ($real) { Say "$($real.Name) is on a real GPU ($($real.Id)), leaving things as they are"; return }

$size = [Runtime.InteropServices.Marshal]::SizeOf([type][Screens+DM])
$mode = New-Object Screens+DM
$mode.Size = $size
[void][Screens]::EnumDisplaySettings($ours.Name, -1, [ref]$mode)
$mode.W = $Width; $mode.H = $Height; $mode.Freq = $Hz; $mode.x = 0; $mode.y = 0
$updateRegistryPrimaryNoReset = 0x10000011
Say "making $($ours.Name) primary: $([Screens]::ChangeDisplaySettingsEx($ours.Name, [ref]$mode, [IntPtr]::Zero, $updateRegistryPrimaryNoReset, [IntPtr]::Zero))"

# Both in one change: done apart, Windows drops ours to 800x600 at 30, where a mode change fails.
$updateRegistryNoReset = 0x10000001
$sizeAndPosition = 0x180020
foreach ($other in $others) {
    $off = New-Object Screens+DM
    $off.Size = $size
    $off.Fields = $sizeAndPosition
    Say "turning off $($other.Name): $([Screens]::ChangeDisplaySettingsEx($other.Name, [ref]$off, [IntPtr]::Zero, $updateRegistryNoReset, [IntPtr]::Zero))"
}
Say "applying: $([Screens]::ChangeDisplaySettingsEx([NullString]::Value, [IntPtr]::Zero, [IntPtr]::Zero, 0, [IntPtr]::Zero))"
