# Takes Guesthouse's own part out of this Windows: what Apps & features runs for "Guesthouse guest
# tools", and what Guesthouse Tools' uninstaller runs (guest/windows-tools/setup.ps1). The agent's
# service, the helper Windows starts in each session and its Run value, the tasks and firewall rules
# Guesthouse made, its folders and its entry there go, but for what the Mac host puts in the same
# folders, which is its own. Guesthouse's display driver goes too, once what made its display the only
# one is gone: its device, so Windows goes back to the basic display, its package, and the publisher or
# certificate its install trusted for it. Windows may need a restart to finish that, which this says.
# The other drivers stay, as Windows' own devices use them: the serial port's and NVIDIA's, and so do
# Remote Desktop and SSH as the machine was set up. The app can't reach a Windows without its agent,
# so a VM of it then only starts as a plain one. Runs as an administrator, and asks Windows for one
# when it isn't. A test names other folders and keys.
param(
    [switch]$Quiet,
    [string]$Program = (Join-Path $env:ProgramFiles 'Guesthouse'),
    [string[]]$Data = @((Join-Path $env:ProgramData 'Guesthouse'), 'C:\gpupv'),
    [string]$UninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools',
    [string]$RunKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run',
    [string]$SessionKey = 'HKLM:\SOFTWARE\Guesthouse\Session',
    # What the window app keeps for each person: its log and timeline, and that it showed its welcome
    # and moved its icon out of the overflow.
    [string[]]$PersonFolders = @(Get-ChildItem -Path (Join-Path $env:SystemDrive 'Users\*\AppData\Local\Guesthouse') -Directory -Force -ErrorAction SilentlyContinue | ForEach-Object FullName),
    [string[]]$PersonKeys = @(Get-ChildItem -Path 'Registry::HKEY_USERS' -ErrorAction SilentlyContinue | ForEach-Object { "Registry::$($_.Name)\Software\Guesthouse\GuestApp" }),
    # Where Windows keeps the drivers' INFs it published, as oemN.inf.
    [string]$InfFolder = (Join-Path $env:windir 'INF')
)
$principal = New-Object Security.Principal.WindowsPrincipal ([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $again = '-NoProfile -ExecutionPolicy Bypass -File "{0}"' -f $PSCommandPath
    if ($Quiet) { $again += ' -Quiet' }
    Start-Process -FilePath 'powershell.exe' -ArgumentList $again -Verb RunAs
    return
}
# A folder this goes on to take away can't be the one it runs in.
Set-Location -LiteralPath $env:SystemRoot
$folders = @($Program) + $Data
# The Mac host's clipboard helper, which its Run value names, and its start-time task's script
# (guest/drivers/windows-pvg/clipboard, mac/host/src/driver_update/windows_task.rs).
$theMacs = 'guesthouse-clipboard.exe', 'guesthouse-start.ps1'

# What this says last when Windows has to restart to finish taking the display driver out, which
# Guesthouse Tools' uninstaller turns into its exit code for a restart.
$restartLine = 'Windows has to restart to finish taking the display driver out'

# Takes Guesthouse's display driver out of Windows, after its take-over: the take-over's task and the
# helpers that run it at the console are gone by then, and its size goes here. The device goes first,
# so Windows goes back to the basic display by itself, then the packages Windows published, found by
# the catalog each names, which reads the same in every language, then the publisher Guesthouse Tools'
# setup trusted for a signed build (publisher.txt) and the certificate a host made for a build it signed
# on this machine. Says what it did; what Windows won't do is said, and the rest goes on.
function Remove-DisplayDriver([string]$Published) {
    foreach ($folder in $Data) { Remove-Item -LiteralPath (Join-Path $folder 'take-over.txt') -Force -ErrorAction SilentlyContinue }
    $restart = $false
    $devices = @(Get-PnpDevice -Class Display -ErrorAction SilentlyContinue | Where-Object {
            (Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName DEVPKEY_Device_HardwareIds -ErrorAction SilentlyContinue).Data -contains 'Root\GuesthouseDisplay'
        })
    foreach ($device in $devices) {
        $said = (pnputil /remove-device $device.InstanceId) -join ' '
        if ($LASTEXITCODE -eq 3010) { $restart = $true }
        if ($LASTEXITCODE -in 0, 3010) { "removed the display device $($device.InstanceId)" }
        else { "Windows would not remove the display device $($device.InstanceId) ($LASTEXITCODE): $said" }
    }
    $published = @(Get-ChildItem -Path $Published -Filter 'oem*.inf' -ErrorAction SilentlyContinue |
            Where-Object { Select-String -LiteralPath $_.FullName -Pattern '^\s*CatalogFile\s*=\s*GuesthouseDisplay\.cat\s*$' -Quiet })
    foreach ($inf in $published) {
        $said = (pnputil /delete-driver $inf.Name /uninstall /force) -join ' '
        if ($LASTEXITCODE -eq 3010) { $restart = $true }
        if ($LASTEXITCODE -in 0, 3010) { "removed the display driver ($($inf.Name))" }
        else { "Windows would not remove the display driver $($inf.Name) ($LASTEXITCODE): $said" }
    }
    $publisher = "$(Get-Content -LiteralPath (Join-Path $Program 'publisher.txt') -TotalCount 1 -ErrorAction SilentlyContinue)".Trim()
    if ($publisher -match '^[0-9A-Fa-f]{40}$' -and (Test-Path -LiteralPath "Cert:\LocalMachine\TrustedPublisher\$publisher")) {
        Remove-Item -LiteralPath "Cert:\LocalMachine\TrustedPublisher\$publisher" -ErrorAction SilentlyContinue
        "the display driver's publisher ($publisher) is no longer trusted"
    }
    foreach ($store in 'Root', 'TrustedPublisher', 'My') {
        foreach ($made in @(Get-ChildItem -Path "Cert:\LocalMachine\$store" -ErrorAction SilentlyContinue | Where-Object Subject -like '*Guesthouse display driver, this machine only*')) {
            # Only a signing run that died part way leaves one in My, and that one still has its key.
            $at = "Cert:\LocalMachine\$store\$($made.Thumbprint)"
            if ($store -eq 'My') { Remove-Item -LiteralPath $at -DeleteKey -ErrorAction SilentlyContinue }
            else { Remove-Item -LiteralPath $at -ErrorAction SilentlyContinue }
        }
    }
    if ($restart) { $restartLine }
    elseif ($devices -or $published) { 'Windows shows the basic display now, or after a restart' }
}

# Whether a command line or a program is in Guesthouse's folders, and not the Mac host's.
function Test-Ours([string]$Text) {
    foreach ($folder in $folders) {
        $inside = $folder.TrimEnd('\') + '\'
        $at = $Text.IndexOf($inside, [StringComparison]::OrdinalIgnoreCase)
        if ($at -lt 0) { continue }
        $name = ($Text.Substring($at + $inside.Length) -split '[\\"'' ]')[0]
        if ($theMacs -notcontains $name) { return $true }
    }
    $false
}

# What runs Guesthouse's programs, or its scripts as PowerShell's own, the first -File or &: the
# agent, and the helpers in people's sessions. Not this, which runs from there too, nor what started
# it.
function Stop-FromFolders {
    $processes = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue)
    $ours = @()
    for ($id = $PID; $id -and $ours -notcontains $id; $id = ($processes | Where-Object ProcessId -eq $id).ParentProcessId) {
        $ours += $id
    }
    $processes |
        Where-Object {
            $script = if ("$($_.CommandLine)" -match '(?i)(?:-File\s+"?|& '')([^"'']+)') { $Matches[1] } else { '' }
            $ours -notcontains $_.ProcessId -and ((Test-Ours "$($_.ExecutablePath)") -or ($script -and (Test-Ours $script)))
        } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

foreach ($name in 'GuesthouseAgent', 'GuesthouseAgentTrial') {
    if (-not (Get-Service -Name $name -ErrorAction SilentlyContinue)) { continue }
    Stop-Service -Name $name -Force -ErrorAction SilentlyContinue
    & sc.exe delete $name | Out-Null
    if ($name -eq 'GuesthouseAgent') { 'removed the service' }
}

# Where the service named its pipes, which it takes away as it stops, and Windows at a restart, but
# not if the service was ended.
Remove-Item -LiteralPath $SessionKey -Recurse -Force -ErrorAction SilentlyContinue

# The session helper's, so no new session starts one. The Mac host's own value stays.
if ($null -ne (Get-ItemProperty -LiteralPath $RunKey -Name 'GuesthouseSession' -ErrorAction SilentlyContinue)) {
    Remove-ItemProperty -LiteralPath $RunKey -Name 'GuesthouseSession' -Force -ErrorAction SilentlyContinue
    'removed the session helper from sign-in'
}

# The window app's, likewise; it is stopped with the rest below.
if ($null -ne (Get-ItemProperty -LiteralPath $RunKey -Name 'GuesthouseApp' -ErrorAction SilentlyContinue)) {
    Remove-ItemProperty -LiteralPath $RunKey -Name 'GuesthouseApp' -Force -ErrorAction SilentlyContinue
    'removed the window app from sign-in'
}

# Guesthouse's tasks have its names, or run something in its folders. What they run is stopped with
# the rest below, as stopping a task could stop this.
foreach ($task in @(Get-ScheduledTask -ErrorAction SilentlyContinue)) {
    $runs = ($task.Actions | ForEach-Object { "$($_.Execute) $($_.Arguments)" }) -join ' '
    $ours = $task.TaskName -like 'gpupv-*' -or $task.TaskName -like 'guesthouse-*' -or (Test-Ours $runs)
    if (-not $ours) { continue }
    Unregister-ScheduledTask -TaskName $task.TaskName -TaskPath $task.TaskPath -Confirm:$false -ErrorAction SilentlyContinue
    "removed the task $($task.TaskName)"
}
Stop-FromFolders
$driverSaid = @(Remove-DisplayDriver $InfFolder)

foreach ($rule in 'gpupv-agent', 'gpupv-files', 'gpupv-app-windows') {
    if (Get-NetFirewallRule -DisplayName $rule -ErrorAction SilentlyContinue) {
        Remove-NetFirewallRule -DisplayName $rule -ErrorAction SilentlyContinue
        "removed the firewall rule $rule"
    }
}

$left = @()
foreach ($folder in $folders) {
    if (-not (Test-Path -LiteralPath $folder)) { continue }
    $items = @(Get-ChildItem -LiteralPath $folder -Force -ErrorAction SilentlyContinue | Where-Object { $theMacs -notcontains $_.Name })
    $items | ForEach-Object { Remove-Item -LiteralPath $_.FullName -Recurse -Force -ErrorAction SilentlyContinue }
    if (@(Get-ChildItem -LiteralPath $folder -Force -ErrorAction SilentlyContinue | Where-Object { $theMacs -notcontains $_.Name })) {
        $left += $folder
    } elseif (@(Get-ChildItem -LiteralPath $folder -Force -ErrorAction SilentlyContinue)) {
        "removed Guesthouse's part of $folder, and left the Mac host's"
    } else {
        Remove-Item -LiteralPath $folder -Force -ErrorAction SilentlyContinue
        "removed $folder"
    }
}
if ($left) {
    # What is still in use goes as Windows next starts, files first, then their folders.
    Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
namespace Guesthouse {
    public static class Later {
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        public static extern bool MoveFileExW(string from, string to, int flags);
    }
}
'@
    $atRestart = 4
    foreach ($folder in $left) {
        $items = @(Get-ChildItem -LiteralPath $folder -Recurse -Force -ErrorAction SilentlyContinue | Where-Object { $theMacs -notcontains $_.Name })
        if (-not (Get-ChildItem -LiteralPath $folder -Force | Where-Object { $theMacs -contains $_.Name })) { $items += Get-Item -LiteralPath $folder -Force }
        $items | Sort-Object { $_.FullName.Length } -Descending |
            ForEach-Object { [void][Guesthouse.Later]::MoveFileExW($_.FullName, $null, $atRestart) }
        "$folder goes when Windows restarts"
    }
}
foreach ($key in $PersonKeys) {
    if (Test-Path -LiteralPath $key) { Remove-Item -LiteralPath $key -Recurse -Force -ErrorAction SilentlyContinue }
}
foreach ($folder in $PersonFolders) {
    if (Test-Path -LiteralPath $folder) { Remove-Item -LiteralPath $folder -Recurse -Force -ErrorAction SilentlyContinue }
}
if ($PersonFolders) { "removed the window app's folders of $($PersonFolders.Count) people" }
Remove-Item -LiteralPath $UninstallKey -Recurse -Force -ErrorAction SilentlyContinue
'Guesthouse guest tools are uninstalled'
# Last, so a restart is the last word.
$driverSaid
if (-not $Quiet) { Start-Sleep -Seconds 5 }
