# Takes Guesthouse's own part out of this Windows: what Apps & features runs for "Guesthouse guest
# tools". The agent's service, the helper Windows starts in each session and its Run value, the
# tasks and firewall rules Guesthouse made, its folders and its entry there go, but for what the Mac host puts in the same folders, which is its own. Drivers stay, as Windows' own devices use them: the serial port's, the display's and
# NVIDIA's, and so do Remote Desktop and SSH as the machine was set up. The app can't reach a Windows
# without its agent, so a VM of it then only starts as a plain one. Runs as an administrator, and asks
# Windows for one when it isn't. A test names other folders and keys.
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
    [string[]]$PersonKeys = @(Get-ChildItem -Path 'Registry::HKEY_USERS' -ErrorAction SilentlyContinue | ForEach-Object { "Registry::$($_.Name)\Software\Guesthouse\GuestApp" })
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
if (-not $Quiet) { Start-Sleep -Seconds 5 }
