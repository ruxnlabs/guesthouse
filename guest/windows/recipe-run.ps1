# Runs a recipe's steps in the guest, as the account that is logged in, with the rights of its
# administrator. It says how each went in status.txt, a line at a time with a word first, for the host
# to read: begin, waiting winget, start N, alive N B, ok N, fail N and why, and end. Everything the
# recipe gave is in data.json and is only read as data here: a package id is one argument to winget,
# and a script is a file of its own that PowerShell runs.
param(
    # This run's own folder, in the account's profile. Everything written here goes in it.
    [string]$Work,
    # The recipe. SYSTEM wrote it, and the account can read it and no more.
    [string]$Data = 'C:\ProgramData\Guesthouse\recipe\data.json'
)
New-Item -ItemType Directory -Force -Path $Work | Out-Null
# Earlier runs' folders are this account's own, and go.
Get-ChildItem -LiteralPath (Split-Path -Parent $Work) -Directory -Force -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -ne (Get-Item -LiteralPath $Work).FullName } |
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
$folder = $Work
$status = Join-Path $folder 'status.txt'
$wordsLongest = 300
$idShape = '\A[A-Za-z0-9][A-Za-z0-9._+-]{1,127}\z'
# winget is registered for a user when App Installer first runs for them, which a new Windows 11 can
# be slow to do.
$appInstaller = 'Microsoft.DesktopAppInstaller_8wekyb3d8bbwe'
$heartbeatSeconds = 60
# How often a step's processes are looked for. One whose parent is gone before it was ever seen is lost.
$pollLongest = 5000
$pollMilliseconds = $pollLongest

function Say([string]$line) { Add-Content -LiteralPath $status -Value $line -Encoding ASCII }

# The end of what a program said, on one line and in plain characters, as that is what the host shows.
function Tail([string]$text) {
    $one = ($text -replace '[^\x20-\x7e]+', ' ' -replace '\s+', ' ').Trim()
    if ($one.Length -gt $wordsLongest) { $one = $one.Substring($one.Length - $wordsLongest) }
    $one
}

# Reads the tail of a redirected log file without pulling huge installer output into memory.
function Read-LogTail([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return '' }
    try {
        $stream = [IO.File]::OpenRead($path)
        try {
            $take = [Math]::Min($stream.Length, 8192L)
            if ($take -le 0) { return '' }
            $stream.Seek(-$take, [IO.SeekOrigin]::End) | Out-Null
            $buffer = New-Object byte[] $take
            $read = $stream.Read($buffer, 0, [int]$take)
            return [Text.Encoding]::UTF8.GetString($buffer, 0, $read)
        } finally {
            $stream.Dispose()
        }
    } catch {
        return ''
    }
}

# When a process began, the same for every program that asks, whatever the clock's zone is by then.
function Get-Began($one) { $one.CreationDate.ToUniversalTime().Ticks }

# Keeps a process open, as Windows gives its number to no other one while it is. So what names it as its
# parent is known to be of the step, even once it has ended. One that can't be opened, or that has another
# program's number by now, is not kept.
function Hold-Process($tracker, $one) {
    $began = Get-Began $one
    try {
        $process = Get-Process -Id $one.ProcessId -ErrorAction Stop
        $null = $process.Handle
        # Windows' list has the same time cut short, by less than a millisecond, which is 10000.
        if ([Math]::Abs($process.StartTime.ToUniversalTime().Ticks - $began) -ge 10000) { return }
        $tracker.Held[[long]$one.ProcessId] = $began
        [void]$tracker.Open.Add($process)
    } catch { }
}

# Finds the step's processes that are there now: its first, what those started, and any of them seen
# before, whether or not what started it is still there. Each new one is noted for the host's
# recipe-stop.ps1, by its number and when it began, as a number can be another program's later.
function Get-StepProcess($tracker, $all) {
    $live = @{}
    foreach ($one in $all) { $live[[long]$one.ProcessId] = Get-Began $one }
    # Before any other is looked at, whatever the order: one that names the first process as its parent and is
    # older than it was started by another program that had the number before.
    if ($live.ContainsKey($tracker.Root)) { $tracker.Held[$tracker.Root] = $live[$tracker.Root] }
    do {
        $more = $false
        foreach ($one in $all) {
            $id = [long]$one.ProcessId
            $parent = [long]$one.ParentProcessId
            $began = $live[$id]
            if ($tracker.Seen.ContainsKey("$id $began")) { continue }
            $ours = ($id -eq $tracker.Root) -or
                ($tracker.Held.ContainsKey($parent) -and $began -ge $tracker.Held[$parent]) -or
                ($live.ContainsKey($parent) -and $tracker.Seen.ContainsKey("$parent $($live[$parent])") -and $began -ge $live[$parent])
            if (-not $ours) { continue }
            $tracker.Seen["$id $began"] = $true
            [void]$tracker.Unwritten.Add("$id $began")
            Hold-Process $tracker $one
            $more = $true
        }
    } while ($more)
    if ($tracker.Unwritten.Count -gt 0) {
        # What can't be written now is tried again at the next look.
        try {
            Add-Content -LiteralPath $seenFile -Value $tracker.Unwritten.ToArray() -Encoding ASCII -ErrorAction Stop
            $tracker.Unwritten.Clear()
        } catch { }
    }
    $all | Where-Object { $tracker.Seen.ContainsKey("$($_.ProcessId) $($live[[long]$_.ProcessId])") }
}

# Samples CPU time, read/write I/O, the processes and log bytes of a running step. Nothing when Windows
# does not name its processes, as that says nothing of the step.
function Get-StepWork($tracker, [string]$outFile, [string]$errFile) {
    $all = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { $_.CreationDate })
    if ($all.Count -eq 0) { return $null }
    [uint64]$cpu = 0
    [uint64]$io = 0
    $names = New-Object System.Collections.ArrayList
    foreach ($entry in @(Get-StepProcess $tracker $all)) {
        [void]$names.Add("$($entry.ProcessId) $(Get-Began $entry)")
        if ($null -ne $entry.KernelModeTime) { $cpu += [uint64]$entry.KernelModeTime }
        if ($null -ne $entry.UserModeTime) { $cpu += [uint64]$entry.UserModeTime }
        if ($null -ne $entry.ReadTransferCount) { $io += [uint64]$entry.ReadTransferCount }
        if ($null -ne $entry.WriteTransferCount) { $io += [uint64]$entry.WriteTransferCount }
    }
    $names.Sort()
    [int64]$outBytes = 0
    foreach ($log in @($outFile, $errFile)) {
        $item = Get-Item -LiteralPath $log -ErrorAction SilentlyContinue
        if ($item) { $outBytes += $item.Length }
    }
    @{
        Cpu    = $cpu
        Io     = $io
        Pids   = ($names -join ',')
        Output = $outBytes
    }
}

# Notes that no step's processes are there to end. What a step that has ended left running, such as an app
# it installed, is no part of the next one. When that can't be written the steps don't go on, as a stop
# would then end those.
function Clear-StepProcess {
    for ($try = 1; ; $try++) {
        try {
            Add-Content -LiteralPath $seenFile -Value 'step' -Encoding ASCII -ErrorAction Stop
            return
        } catch {
            if ($try -ge 10) { throw }
            Start-Sleep -Milliseconds 200
        }
    }
}

# Runs one step process and appends an `alive` heartbeat while its process tree is actively doing work
# (CPU, I/O, new child processes, or output). An idle or stuck step produces no heartbeat.
function Invoke-Tracked([int]$number, [string]$filePath, [string[]]$argumentList) {
    $outFile = Join-Path $folder "step-$number.out"
    $errFile = Join-Path $folder "step-$number.err"
    Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
    $proc = Start-Process -FilePath $filePath -ArgumentList $argumentList -NoNewWindow -PassThru `
        -RedirectStandardOutput $outFile -RedirectStandardError $errFile
    # Caching the native handle ensures ExitCode stays readable even if the process exits immediately. It
    # also keeps the number from being given to another, so all that names it as its parent is the step's.
    $null = $proc.Handle
    $tracker = @{
        Root = [long]$proc.Id; Held = @{}; Seen = @{}
        Open = New-Object System.Collections.ArrayList; Unwritten = New-Object System.Collections.ArrayList
    }
    # For one that has ended before the first look. With no time for it, nothing is known to be started by it.
    try { $tracker.Held[$tracker.Root] = $proc.StartTime.ToUniversalTime().Ticks } catch { }
    $beat = 0
    $lastBeat = Get-Date
    $prev = Get-StepWork $tracker $outFile $errFile
    while (-not $proc.WaitForExit($pollMilliseconds)) {
        $now = Get-Date
        $cur = Get-StepWork $tracker $outFile $errFile
        if ($null -eq $cur) { continue }
        if ($null -eq $prev) { $prev = $cur; continue }
        $cpuMoved = ($cur.Cpu -gt $prev.Cpu) -and (($cur.Cpu - $prev.Cpu) -ge 1000000)
        $ioMoved = ($cur.Io -gt $prev.Io) -and (($cur.Io - $prev.Io) -ge 4096)
        $outMoved = $cur.Output -gt $prev.Output
        $treeMoved = $cur.Pids -ne $prev.Pids
        if ($cpuMoved -or $ioMoved -or $outMoved -or $treeMoved) {
            $prev = $cur
            if (($now - $lastBeat).TotalSeconds -ge $heartbeatSeconds) {
                $beat++
                Say "alive $number $beat"
                $lastBeat = $now
            }
        }
    }
    $proc.WaitForExit()
    Clear-StepProcess
    $code = [int]$proc.ExitCode
    foreach ($process in $tracker.Open) { try { $process.Dispose() } catch { } }
    $said = ((Read-LogTail $outFile) + ' ' + (Read-LogTail $errFile)).Trim()
    Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
    @{ Code = $code; Said = $said }
}

function Wait-Winget([int]$seconds) {
    $end = (Get-Date).AddSeconds($seconds)
    $registered = $false
    while ($true) {
        $found = Get-Command winget.exe -ErrorAction SilentlyContinue
        if ($found) { return $found.Source }
        if ((Get-Date) -ge $end) { return $null }
        if (-not $registered) {
            $registered = $true
            try { Add-AppxPackage -RegisterByFamilyName -MainPackage $appInstaller -ErrorAction Stop } catch { }
        }
        Start-Sleep -Seconds 10
    }
}

# Says why a package did not install, or nothing when it is there.
function Install-Package([int]$number, [string]$winget, [string]$id) {
    if ($id -notmatch $idShape) { return 'That is not a package id.' }
    & $winget list --id $id --exact --accept-source-agreements --disable-interactivity *> $null
    if ($LASTEXITCODE -eq 0) { return $null }
    $result = Invoke-Tracked $number $winget @(
        'install', '--id', $id, '--exact', '--silent',
        '--accept-package-agreements', '--accept-source-agreements', '--disable-interactivity'
    )
    if ($result.Code -eq 0) { return $null }
    "winget stopped with $($result.Code). " + (Tail $result.Said)
}

function Invoke-Script([int]$number, [string]$text) {
    $file = Join-Path $folder "step-$number.ps1"
    # A byte order mark, as Windows PowerShell reads a file without one in the system's code page.
    [IO.File]::WriteAllText($file, $text, [Text.UTF8Encoding]::new($true))
    $result = Invoke-Tracked $number 'powershell.exe' @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $file + '"')
    )
    if ($result.Code -eq 0) { return $null }
    "The script stopped with $($result.Code). " + (Tail $result.Said)
}

# The processes of the step that runs, a line each, after the last line that says "step". Then which process this
# run is and when it began, so that running the steps again ends this run and what it started.
$seenFile = Join-Path $folder 'processes.txt'
Set-Content -LiteralPath $seenFile -Value 'step' -Encoding ASCII
$self = Get-CimInstance Win32_Process -Filter "ProcessId = $PID" -ErrorAction SilentlyContinue
$selfBegan = if ($self.CreationDate) { "$(Get-Began $self)" } else { '' }
Set-Content -LiteralPath (Join-Path $folder 'run.pid') -Value $PID, $selfBegan -Encoding ASCII

$current = 0
try {
    $job = Get-Content -LiteralPath $Data -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($null -ne $job.heartbeat_seconds -and [int]$job.heartbeat_seconds -ge 1) {
        $heartbeatSeconds = [int]$job.heartbeat_seconds
        $pollMilliseconds = [Math]::Min($pollLongest, [Math]::Max(1000, $heartbeatSeconds * 500))
    }
    Say 'begin'
    $winget = $null
    $needsWinget = @($job.steps | Where-Object { $_.kind -eq 'package' }).Count -gt 0
    if ($needsWinget) {
        Say 'waiting winget'
        $winget = Wait-Winget ([int]$job.winget_seconds)
    }
    foreach ($step in $job.steps) {
        $current = [int]$step.number
        Say "start $current"
        if ($step.kind -eq 'package') {
            if (-not $winget) {
                $why = "winget is not in this Windows yet. App Installer has not registered itself, so there is nothing to install with. Run the recipe again in a few minutes."
            } else {
                $why = Install-Package $current $winget ([string]$step.value)
            }
        } else {
            $why = Invoke-Script $current ([string]$step.value)
        }
        if ($why) { Say "fail $current $why"; break }
        Say "ok $current"
    }
} catch {
    Say ("fail $current " + (Tail "$_"))
}
Say 'end'
