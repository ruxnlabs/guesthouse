# Takes Guesthouse's own part out of this Windows: what Apps & features runs for "Guesthouse guest
# tools". The agent's service, the tasks and firewall rules Guesthouse made, its folders and its entry
# there go. Drivers stay, as Windows' own devices use them: the serial port's, the display's and
# NVIDIA's, and so do Remote Desktop and SSH as the machine was set up. The app can't reach a Windows
# without its agent, so a VM of it then only starts as a plain one. Runs as an administrator, and asks
# Windows for one when it isn't. A test names other folders and keys.
param(
    [switch]$Quiet,
    [string]$Program = (Join-Path $env:ProgramFiles 'Guesthouse'),
    [string[]]$Data = @((Join-Path $env:ProgramData 'Guesthouse'), 'C:\gpupv'),
    [string]$UninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools'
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

# What runs from Guesthouse's folders: the agent, and the helpers in people's sessions. Not this,
# which runs from there too, nor what started it.
function Stop-FromFolders {
    $processes = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue)
    $ours = @()
    for ($id = $PID; $id -and $ours -notcontains $id; $id = ($processes | Where-Object ProcessId -eq $id).ParentProcessId) {
        $ours += $id
    }
    $processes |
        Where-Object { $line = $_.CommandLine; $line -and $ours -notcontains $_.ProcessId -and ($folders | Where-Object { $line.Contains($_) }) } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

$service = Get-Service -Name 'GuesthouseAgent' -ErrorAction SilentlyContinue
if ($service) {
    Stop-Service -Name 'GuesthouseAgent' -Force -ErrorAction SilentlyContinue
    & sc.exe delete GuesthouseAgent | Out-Null
    'removed the service'
}

# Guesthouse's tasks have its names, or run something in its folders. What they run is stopped with
# the rest below, as stopping a task could stop this.
foreach ($task in @(Get-ScheduledTask -ErrorAction SilentlyContinue)) {
    $runs = ($task.Actions | ForEach-Object { "$($_.Execute) $($_.Arguments)" }) -join ' '
    $ours = $task.TaskName -like 'gpupv-*' -or $task.TaskName -like 'guesthouse-*' -or
        ($folders | Where-Object { $runs.Contains($_) })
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
    Remove-Item -LiteralPath $folder -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $folder) { $left += $folder } else { "removed $folder" }
}
if ($left) {
    # What is still in use goes as Windows next starts, files first, then their folders.
    Add-Type -Namespace Guesthouse -Name Later -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
public static extern bool MoveFileExW(string from, string to, int flags);
'@
    $atRestart = 4
    foreach ($folder in $left) {
        $items = @(Get-ChildItem -LiteralPath $folder -Recurse -Force -ErrorAction SilentlyContinue) + @(Get-Item -LiteralPath $folder -Force)
        $items | Sort-Object { $_.FullName.Length } -Descending |
            ForEach-Object { [void][Guesthouse.Later]::MoveFileExW($_.FullName, $null, $atRestart) }
        "$folder goes when Windows restarts"
    }
}
Remove-Item -LiteralPath $UninstallKey -Recurse -Force -ErrorAction SilentlyContinue
'Guesthouse guest tools are uninstalled'
if (-not $Quiet) { Start-Sleep -Seconds 5 }
