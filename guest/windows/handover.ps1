# Hands the agent over to the service: from the gpupv-agent task of a guest made before the service,
# or from the service's program to the one guest-tools.ps1 made beside it from new source. The
# guesthouse-handover task runs it, which guest-tools.ps1 starts, so it goes on once it has stopped
# the agent that started it. The service is taken to work once the agent it started listens on the
# network, as an agent does once it is up, and only then starts with Windows. Until then the agent
# from before is the one a boot starts, and a hand-over that fails gives it back, and says why in
# handover.log. Once the service has it, C:\gpupv goes, as guest-tools.ps1 moved what the service
# needs out of it first. A test sets the folders, the port and how long each wait is.
param(
    [string]$Data = (Join-Path $env:ProgramData 'Guesthouse'),
    [string]$Old = 'C:\gpupv',
    [int]$AgentPort = 8765,
    [int]$AnswerSeconds = 3,
    [int]$UpSeconds = 90
)
$ErrorActionPreference = 'Stop'
$program = Join-Path $env:ProgramFiles 'Guesthouse'
$serviceName = 'GuesthouseAgent'
$serviceProgram = Join-Path $program 'guesthouse-agent.exe'
$oldTask = 'gpupv-agent'
$handoverTask = 'guesthouse-handover'
$log = Join-Path $Data 'handover.log'

function Write-Line([string]$Text) {
    Add-Content -LiteralPath $log -Value "$((Get-Date).ToString('s')) $Text"
}

# The agent the task runs: by -File as setup made it, or by the guard below.
function Get-TaskAgent($Task) {
    foreach ($action in @($Task.Actions)) {
        $arguments = "$($action.Arguments)"
        if ($arguments -match "& '([^']+)'") { return $Matches[1] }
        if ($arguments -match '-File\s+(?:"([^"]+)"|(\S+))') {
            if ($Matches[1]) { return $Matches[1] }
            return $Matches[2]
        }
    }
}

# Whether the agent the service started listens on its port.
function Test-ServiceAgent([int]$Port) {
    $service = Get-CimInstance Win32_Service -Filter "Name = '$serviceName'" -ErrorAction SilentlyContinue
    if (-not $service -or -not $service.ProcessId) { return $false }
    foreach ($listening in @(Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue)) {
        $owner = Get-CimInstance Win32_Process -Filter "ProcessId = $($listening.OwningProcess)" -ErrorAction SilentlyContinue
        if ($owner -and $owner.ParentProcessId -eq $service.ProcessId) { return $true }
    }
    $false
}

# The agent the task started, and anything still running its file.
function Stop-TaskAgent([string]$Agent) {
    Stop-ScheduledTask -TaskName $oldTask -ErrorAction SilentlyContinue
    Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -and $_.CommandLine.Contains($Agent) } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

# The request that started this answers first.
Start-Sleep -Seconds $AnswerSeconds
$task = Get-ScheduledTask -TaskName $oldTask -ErrorAction SilentlyContinue | Select-Object -First 1
$taskAgent = if ($task) { Get-TaskAgent $task }
$swapped = $false
try {
    if ($task) {
        if (-not $taskAgent) { throw "the $oldTask task runs no agent this knows" }
        # From here a boot runs the task's agent only while the service doesn't start with Windows,
        # so wherever this is cut short, one of the two runs.
        $guard = "-NoProfile -ExecutionPolicy Bypass -Command `"if ((Get-Service $serviceName -ea 0).StartType -eq 'Automatic') {{ exit }}; & '{0}'`"" -f $taskAgent
        Set-ScheduledTask -TaskName $oldTask -Action (New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $guard) | Out-Null
        Stop-TaskAgent $taskAgent
    }
    if ((Get-Service -Name $serviceName).Status -ne 'Stopped') { Stop-Service -Name $serviceName -Force }
    if (Test-Path -LiteralPath "$serviceProgram.new") {
        Move-Item -LiteralPath $serviceProgram -Destination "$serviceProgram.old" -Force
        Move-Item -LiteralPath "$serviceProgram.new" -Destination $serviceProgram -Force
        $swapped = $true
    }
    Set-Service -Name $serviceName -StartupType Manual
    Start-Service -Name $serviceName
    $up = $false
    for ($waited = 0; $waited -lt $UpSeconds -and -not ($up = Test-ServiceAgent $AgentPort); $waited++) { Start-Sleep -Seconds 1 }
    if (-not $up) { throw "the service's agent did not listen within $UpSeconds s" }
    Set-Service -Name $serviceName -StartupType Automatic
    if ($task) { Unregister-ScheduledTask -TaskName $oldTask -Confirm:$false }
    if ($swapped) { Move-Item -LiteralPath "$serviceProgram.source.new" -Destination "$serviceProgram.source" -Force -ErrorAction SilentlyContinue }
    Remove-Item -LiteralPath "$serviceProgram.old" -Force -ErrorAction SilentlyContinue
    Write-Line 'handed over'
    # A file still in use keeps it, and a later start takes it away.
    if (Test-Path -LiteralPath $Old) { Remove-Item -LiteralPath $Old -Recurse -Force -ErrorAction SilentlyContinue }
} catch {
    $why = $_.Exception.Message
    try { Stop-Service -Name $serviceName -Force -ErrorAction SilentlyContinue } catch { }
    if ($swapped) { Move-Item -LiteralPath "$serviceProgram.old" -Destination $serviceProgram -Force -ErrorAction SilentlyContinue }
    Remove-Item -LiteralPath "$serviceProgram.source.new" -Force -ErrorAction SilentlyContinue
    if ($task) {
        try {
            Set-Service -Name $serviceName -StartupType Disabled -ErrorAction SilentlyContinue
            Start-ScheduledTask -TaskName $oldTask
        } catch { $why += "; the task did not start: $($_.Exception.Message)" }
        Write-Line "FAILED: $why; the task runs the agent"
    } else {
        try {
            Set-Service -Name $serviceName -StartupType Automatic
            Start-Service -Name $serviceName
        } catch { $why += "; the service did not start: $($_.Exception.Message)" }
        Write-Line "FAILED: $why; the service runs the program it had"
    }
}
Unregister-ScheduledTask -TaskName $handoverTask -Confirm:$false -ErrorAction SilentlyContinue
