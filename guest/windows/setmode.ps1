# Sets the desktop to the largest mode the screen offers.
# Windows keeps the desktop size it last used for a monitor and scales it up when the screen is
# bigger, and a monitor with no EDID always counts as the same monitor. Runs in the user's session.
# This is only for the basic display, QEMU's VGA: the display driver's screen is set by the app, and a
# real monitor, when this Windows is started on a real PC as in a dual boot, keeps its own mode.
$src = @'
using System; using System.Runtime.InteropServices;
public class Mode {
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
}
'@
Add-Type $src
# The display driver's adapter is the one with its monitor (its EDID's GHS0001), whatever it's called.
$ourMonitor = 'MONITOR\GHS0001\*'
# The VGA by its adapter's device ID, as a real GPU with no driver is Basic Display too.
$vgaAdapter = 'PCI\VEN_1234&DEV_1111&*'
$attachedToDesktop = 1
$vga = $null
for ($i = 0; $i -lt 16; $i++) {
  $d = New-Object Mode+DD; $d.cb = [Runtime.InteropServices.Marshal]::SizeOf($d)
  if (-not [Mode]::EnumDisplayDevices([NullString]::Value, $i, [ref]$d, 0)) { break }
  $ours = $false
  for ($j = 0; $j -lt 16 -and -not $ours; $j++) {
    $m = New-Object Mode+DD; $m.cb = [Runtime.InteropServices.Marshal]::SizeOf($m)
    if (-not [Mode]::EnumDisplayDevices($d.Name, $j, [ref]$m, 0)) { break }
    $ours = $m.Id -like $ourMonitor
  }
  if ($ours) { "left alone: $($d.Name) is the display driver's" | Out-File C:\ProgramData\Guesthouse\cap\setmode.txt -Encoding ascii; return }
  if (-not $vga -and ($d.Flags -band $attachedToDesktop) -and $d.Id -like $vgaAdapter) { $vga = $d.Name }
}
if (-not $vga) { 'left alone: no display is on QEMU''s VGA' | Out-File C:\ProgramData\Guesthouse\cap\setmode.txt -Encoding ascii; return }
$modes = @()
for ($i = 0; ; $i++) {
  $m = New-Object Mode+DM; $m.Size = [Runtime.InteropServices.Marshal]::SizeOf($m)
  if (-not [Mode]::EnumDisplaySettings($vga, $i, [ref]$m)) { break }
  $modes += [pscustomobject]@{ W = $m.W; H = $m.H; Bits = $m.Bits; Hz = $m.Freq }
}
$current = New-Object Mode+DM; $current.Size = [Runtime.InteropServices.Marshal]::SizeOf($current)
[void][Mode]::EnumDisplaySettings($vga, -1, [ref]$current)
$out = @("was $($current.W)x$($current.H), $($modes.Count) modes: " + (($modes | % { "$($_.W)x$($_.H)" } | Select -Unique) -join ' '))
$best = $modes | Sort-Object { $_.W * $_.H }, Bits | Select -Last 1
if ($best.W -ne $current.W -or $best.H -ne $current.H) {
  $current.W = $best.W; $current.H = $best.H
  $current.Fields = 0x180000  # DM_PELSWIDTH, DM_PELSHEIGHT
  $result = [Mode]::ChangeDisplaySettingsEx($vga, [ref]$current, [IntPtr]::Zero, 1, [IntPtr]::Zero)
  $out += "set $($best.W)x$($best.H): result $result"
}
$now = New-Object Mode+DM; $now.Size = [Runtime.InteropServices.Marshal]::SizeOf($now)
[void][Mode]::EnumDisplaySettings($vga, -1, [ref]$now)
$out += "now $($now.W)x$($now.H) at $($now.Freq) Hz"
$out | Out-File C:\ProgramData\Guesthouse\cap\setmode.txt -Encoding ascii
