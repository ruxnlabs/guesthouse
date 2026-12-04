# Guesthouse's own part of the guest: the agent, the service that runs it, the script that hands the
# agent over to that service, and the uninstaller, in Program Files, where only SYSTEM and
# administrators can change them, with an entry in Apps & features. Setup runs it from the disc, and
# the host sends it at every start, through the agent. What comes first: $files, each file's name and
# its bytes, and $version, the app's, which setup doesn't have. Setup starts the service it makes
# at its own end.
#
# A guest made before this runs the agent from the gpupv-agent task. The agent can't hand itself
# over while it runs, so the service is set up here and left stopped, and a task of its own runs
# handover.ps1 once this request has its answer. Until that has the service's agent up, the task's
# agent serves, and it keeps getting the new agent too. The same hand-over puts in a service program
# made from new source, as a running service holds its own. A new agent alone needs neither: the
# service's agent ends itself to take it. Says what is to come and the agent's process, or why not.
$ErrorActionPreference = 'Stop'
$program = Join-Path $env:ProgramFiles 'Guesthouse'
$data = 'C:\gpupv'
$serviceName = 'GuesthouseAgent'
$serviceProgram = Join-Path $program 'guesthouse-agent.exe'
$oldTask = 'gpupv-agent'
$handoverTask = 'guesthouse-handover'
$uninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools'

# Writes the file when its bytes differ, by way of a new file, as one the disc left is read-only.
function Set-FileBytes([string]$Path, [byte[]]$Bytes) {
    if ((Test-Path -LiteralPath $Path) -and
        [Convert]::ToBase64String([IO.File]::ReadAllBytes($Path)) -eq [Convert]::ToBase64String($Bytes)) { return $false }
    [IO.File]::WriteAllBytes("$Path.new", $Bytes)
    Move-Item -LiteralPath "$Path.new" -Destination $Path -Force
    $true
}

function Get-Hash([byte[]]$Bytes) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { [BitConverter]::ToString($sha.ComputeHash($Bytes)).Replace('-', '') } finally { $sha.Dispose() }
}

# The script a task's action runs with -File, or nothing.
function Get-TaskScript($Task) {
    foreach ($action in @($Task.Actions)) {
        if ("$($action.Arguments)" -match '-File\s+(?:"([^"]+)"|(\S+))') {
            if ($Matches[1]) { return $Matches[1] }
            return $Matches[2]
        }
    }
}

try {
    New-Item -ItemType Directory -Force -Path $program, $data | Out-Null
    $changed = @{}
    foreach ($name in $files.Keys) {
        if (Set-FileBytes (Join-Path $program $name) $files[$name]) { $changed[$name] = $true }
    }
    $task = Get-ScheduledTask -TaskName $oldTask -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($task) {
        # The task's agent is the one that serves until the hand-over, and again if it fails.
        $taskAgent = Get-TaskScript $task
        if ($taskAgent -and $taskAgent -ne (Join-Path $program 'agent.ps1') -and (Test-Path -LiteralPath $taskAgent)) {
            [void](Set-FileBytes $taskAgent $files['agent.ps1'])
        }
    }
    $previous = Get-ScheduledTask -TaskName $handoverTask -ErrorAction SilentlyContinue
    if ($previous -and $previous.State -eq 'Running') { "handover running (agent $PID)"; return }
    if ($previous) { Unregister-ScheduledTask -TaskName $handoverTask -Confirm:$false }

    # The service's program is made again only from new source. Made beside the running one, it goes
    # in with the hand-over.
    $source = $files['agent-service.cs']
    $made = "$serviceProgram.source"
    $built = if (Test-Path -LiteralPath $made) { (Get-Content -LiteralPath $made -Raw).Trim() } else { '' }
    $newProgram = $false
    if (-not (Test-Path -LiteralPath $serviceProgram) -or $built -ne (Get-Hash $source)) {
        $target = if (Test-Path -LiteralPath $serviceProgram) { "$serviceProgram.new" } else { $serviceProgram }
        Remove-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
        Add-Type -TypeDefinition ([Text.Encoding]::UTF8.GetString($source)) -ReferencedAssemblies System.ServiceProcess `
            -OutputAssembly $target -OutputType ConsoleApplication -IgnoreWarnings
        [IO.File]::WriteAllText($made, (Get-Hash $source))
        $newProgram = $target -ne $serviceProgram
    }

    $service = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
    $installed = -not $service
    if (-not $service) {
        # Started by hand until the hand-over has seen it work, so a boot before then runs one agent.
        $start = if ($task) { 'Manual' } else { 'Automatic' }
        New-Service -Name $serviceName -BinaryPathName ('"{0}" "{1}"' -f $serviceProgram, $data) -DisplayName 'Guesthouse agent' `
            -Description "Runs the agent of the Guesthouse app while Windows runs in its VM. It does nothing when Windows starts on a PC." `
            -StartupType $start | Out-Null
        & sc.exe failure $serviceName reset= 86400 actions= restart/5000/restart/10000/restart/30000 | Out-Null
    }

    New-Item -Path $uninstallKey -Force | Out-Null
    $uninstall = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "{0}"' -f (Join-Path $program 'uninstall.ps1')
    foreach ($entry in @(
            @('DisplayName', 'Guesthouse guest tools', 'String'),
            @('DisplayVersion', "$version", 'String'),
            @('Publisher', 'Guesthouse', 'String'),
            @('InstallLocation', $program, 'String'),
            @('UninstallString', $uninstall, 'String'),
            @('QuietUninstallString', "$uninstall -Quiet", 'String'),
            @('NoModify', 1, 'DWord'),
            @('NoRepair', 1, 'DWord'))) {
        New-ItemProperty -Path $uninstallKey -Name $entry[0] -Value $entry[1] -PropertyType $entry[2] -Force | Out-Null
    }

    if ($installed -and -not $task) {
        "tools installed (agent $PID)"
    } elseif ($task -or $newProgram) {
        $action = New-ScheduledTaskAction -Execute 'powershell.exe' `
            -Argument ('-NoProfile -ExecutionPolicy Bypass -File "{0}" -Data "{1}"' -f (Join-Path $program 'handover.ps1'), $data)
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 10)
        Register-ScheduledTask -TaskName $handoverTask -Action $action -User 'SYSTEM' -RunLevel Highest -Settings $settings -Force | Out-Null
        Start-ScheduledTask -TaskName $handoverTask
        "handing over (agent $PID)"
    } elseif ($changed['agent.ps1']) {
        "agent updated (agent $PID)"
    } else {
        "tools current (agent $PID)"
    }
} catch {
    "FAILED: $($_.Exception.Message) (agent $PID)"
}
