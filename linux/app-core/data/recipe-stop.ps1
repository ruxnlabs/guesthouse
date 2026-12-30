# Ends a recipe's steps that made no progress: their task, the runner and all it started. Says "STOPPED"
# only when none of it is left, "STILL_RUNNING" and the process numbers when some is or may be, and
# "STOP_FAILED" when it can't tell.
#
# Windows gives the number of a process that has ended to another program, and a process goes on naming
# the parent it had. So a process here is always its number and when it began, and only what is known to be
# of this run is ended. What only may be is said.
& {
    # What a program writes to its error stream must not stop this.
    $ErrorActionPreference = 'Continue'
    $task = 'gpupv-recipe'
    $runnerFile = 'C:\Program Files\Guesthouse\recipe-run.ps1'
    $folder = 'C:\ProgramData\Guesthouse\recipe'
    $seconds = 20
    # Two ways to ask when a process began are less than this apart, in 100 ns: Windows' list cuts the time
    # short, by less than a millisecond.
    $clockSlack = 10000
    # What a try before this one knew of, when it left something. Only SYSTEM writes it.
    $leftFile = Join-Path $folder 'stop-left.txt'

    # "number began" of what is known to be the steps', and of what the account's own file says is.
    $mine = @{}
    $told = @{}
    # When the first of the steps' processes with a number began: what names it as its parent may be theirs.
    $numbers = @{}
    # The ones kept open here, by number. Windows gives those numbers to no other process.
    $held = @{}
    $open = @{}

    function Get-Began($one) { $one.CreationDate.ToUniversalTime().Ticks }
    function Add-Number([long]$id, [long]$began) {
        if (-not $numbers.ContainsKey($id) -or $numbers[$id] -gt $began) { $numbers[$id] = $began }
    }
    # What a text says, a number and when it began on each line, after the last line that says "step". Nothing
    # when any line is something else or the last is not whole.
    function ConvertTo-Pairs([string]$text) {
        $lines = @($text -split '\r?\n')
        if ($lines[-1] -ne '') { return $null }
        $pairs = @{}
        foreach ($line in ($lines | Select-Object -SkipLast 1)) {
            if ($line -ceq 'step') { $pairs = @{} }
            elseif ($line -match '\A([1-9][0-9]{0,9}) ([0-9]{1,18})\z') { $pairs[$line] = @([long]$Matches[1], [long]$Matches[2]) }
            else { return $null }
        }
        $pairs
    }
    # The same of a file, and nothing when there is none. One that can't be read or says anything else is
    # never taken as empty.
    function Read-Pairs([string]$path, [string]$starts) {
        for ($try = 1; ; $try++) {
            try {
                $text = "$(Get-Content -LiteralPath $path -Raw -ErrorAction Stop)"
                $pairs = if ($text.StartsWith($starts, [StringComparison]::Ordinal)) { ConvertTo-Pairs $text }
            } catch [Management.Automation.ItemNotFoundException] {
                return $null
            } catch { $pairs = $null }
            if ($null -ne $pairs) { return $pairs }
            # The runner can be writing a line just now.
            if ($try -ge 5) { throw "The note of the steps' processes can't be read: $path" }
            Start-Sleep -Milliseconds 100
        }
    }

    # What there is now, in Sure what is the steps', and in Unsure what may be and can't be told from
    # another program's.
    function Get-StepProcess {
        $all = @(Get-CimInstance Win32_Process -ErrorAction Stop | Where-Object { $_.CreationDate })
        if ($all.Count -eq 0) { throw 'Windows named no processes.' }
        # The runner may have noted more since.
        $pairs = Read-Pairs $seenFile 'step'
        if ($null -eq $pairs) { $notes.Whole = $false; $pairs = @{} }
        foreach ($key in $pairs.Keys) { $told[$key] = $true; Add-Number $pairs[$key][0] $pairs[$key][1] }

        $live = @{}
        $unsure = @{}
        foreach ($one in $all) { $live[[long]$one.ProcessId] = Get-Began $one }
        foreach ($one in $all) {
            $key = "$($one.ProcessId) $($live[[long]$one.ProcessId])"
            if ("$($one.CommandLine)".IndexOf($runnerWords, [StringComparison]::OrdinalIgnoreCase) -ge 0) { $mine[$key] = $true }
            elseif ($told.ContainsKey($key) -and -not $mine.ContainsKey($key)) {
                # The account can write anything in its file, and this runs as SYSTEM: never what was there
                # before the run, and no service.
                if ((Get-Began $one) -ge $runBegan -and $one.SessionId -ne 0) { $mine[$key] = $true } else { $unsure[$key] = $true }
            }
        }
        do {
            $more = $false
            foreach ($one in $all) {
                $began = $live[[long]$one.ProcessId]
                $key = "$($one.ProcessId) $began"
                $parent = [long]$one.ParentProcessId
                if ($mine.ContainsKey($key)) { continue }
                if (($held.ContainsKey($parent) -and $began -ge $held[$parent]) -or
                    ($live.ContainsKey($parent) -and $mine.ContainsKey("$parent $($live[$parent])") -and $began -ge $live[$parent])) {
                    $mine[$key] = $true
                    $more = $true
                }
            }
        } while ($more)
        foreach ($one in $all) {
            $began = $live[[long]$one.ProcessId]
            $key = "$($one.ProcessId) $began"
            $parent = [long]$one.ParentProcessId
            if ($mine.ContainsKey($key)) { Add-Number $one.ProcessId $began; continue }
            # Its parent is gone and had a number of the steps', but maybe not at the time.
            $another = $live.ContainsKey($parent) -and $began -ge $live[$parent]
            if ($numbers.ContainsKey($parent) -and $began -ge $numbers[$parent] -and -not $another) { $unsure[$key] = $true }
        }
        $named = { "$($_.ProcessId) $($live[[long]$_.ProcessId])" }
        @{
            Sure   = @($all | Where-Object { $mine.ContainsKey((& $named)) })
            Unsure = @($all | Where-Object { $key = & $named; $unsure.ContainsKey($key) -and -not $mine.ContainsKey($key) })
        }
    }

    # Whether both of the runner's notes still say what this went by. One that can't be read does not.
    function Test-NotesStay {
        try {
            if ("$(Get-Content -LiteralPath $pidPath -Raw -ErrorAction Stop)" -cne $pidText) { return $false }
            $pairs = Read-Pairs $seenFile 'step'
        } catch { return $false }
        $null -ne $pairs -and @($pairs.Keys | Where-Object { -not $told.ContainsKey($_) }).Count -eq 0
    }

    # Opens a process, and keeps it only if it is the one that was named and not a later one with its number.
    function Hold-Process($one) {
        $id = [long]$one.ProcessId
        if ($held.ContainsKey($id)) { return }
        try {
            $process = Get-Process -Id $id -ErrorAction Stop
            $null = $process.Handle
            $began = Get-Began $one
            if ([Math]::Abs($process.StartTime.ToUniversalTime().Ticks - $began) -ge $clockSlack) { return }
            $open[$id] = $process
            $held[$id] = $began
        } catch { }
    }

    try {
        $workFile = Join-Path $folder 'work.txt'
        $work = Get-Content -LiteralPath $workFile -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not $work) { throw 'There is no note of the run.' }
        # The run's folder has a name of its own, so no other process has these words.
        $runnerWords = "-File `"$runnerFile`" -Work `"$work`""
        $runBegan = (Get-Item -LiteralPath $workFile -ErrorAction Stop).LastWriteTimeUtc.Ticks

        $seenFile = Join-Path $work 'processes.txt'
        $pidPath = Join-Path $work 'run.pid'
        $pidFile = Get-Item -LiteralPath $pidPath -ErrorAction SilentlyContinue
        # Whether both of the runner's notes were there at every look. It writes them before its first step.
        $notes = @{ Whole = $false }
        $pidText = ''
        if ($pidFile) {
            $pidText = "$(Get-Content -LiteralPath $pidPath -Raw -ErrorAction SilentlyContinue)"
            $lines = @($pidText -replace '\r?\n\z' -split '\r?\n')
            if ("$($lines[0])" -match '\A[0-9]{1,10}\z') {
                # What it started began after it wrote this, if it doesn't say when it began itself.
                $began = if ("$($lines[1])" -match '\A[0-9]{1,18}\z') { [long]$lines[1] } else { $pidFile.CreationTimeUtc.Ticks }
                Add-Number ([long]$lines[0]) $began
                $notes.Whole = $lines.Count -le 2 -and "$($lines[1])" -match '\A[0-9]{0,18}\z'
            }
        }
        $left = Read-Pairs $leftFile ''
        if ($null -eq $left) { $left = @{} }
        foreach ($key in $left.Keys) { $mine[$key] = $true; Add-Number $left[$key][0] $left[$key][1] }

        # Before the task ends, as a runner that is gone no longer says what it started.
        $now = Get-StepProcess
        foreach ($one in $now.Sure) { Hold-Process $one }

        $clock = [Diagnostics.Stopwatch]::StartNew()
        while ($true) {
            Stop-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
            # The task's state first: once it has ended it starts nothing that the processes then miss.
            $state = "$((Get-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue).State)"
            $ended = $state -eq 'Ready' -or $state -eq 'Disabled'
            $now = Get-StepProcess
            if (($now.Sure.Count -eq 0 -and $ended) -or $clock.Elapsed.TotalSeconds -ge $seconds) { break }
            # All are open before the first ends, so what one starts at the last moment is known too.
            foreach ($one in $now.Sure) { Hold-Process $one }
            foreach ($one in $now.Sure) {
                $id = [long]$one.ProcessId
                if ($held.ContainsKey($id) -and $held[$id] -eq (Get-Began $one)) { try { $open[$id].Kill() } catch { } }
            }
            Start-Sleep -Milliseconds 500
        }

        $there = @(@($now.Sure) + @($now.Unsure) | ForEach-Object { $_.ProcessId })
        if ($there.Count -gt 0) {
            Set-Content -LiteralPath $leftFile -Value @($mine.Keys) -Encoding ASCII
            "STILL_RUNNING $($there -join ' ')"
        }
        elseif ($state -eq 'Running') { 'STILL_RUNNING the task' }
        elseif (-not $ended) { "STOP_FAILED The task's state is '$state'." }
        # Without them one that lost its parent can be there and is not known, even when the runner was found.
        elseif (-not $notes.Whole) { 'STOP_FAILED The run left no note of its processes.' }
        # What it went by may be another run's by now, or gone.
        elseif (-not (Test-NotesStay)) { "STOP_FAILED The run's notes went or changed while it was being stopped." }
        else {
            Remove-Item -LiteralPath $leftFile -Force -ErrorAction SilentlyContinue
            'STOPPED'
        }
    } catch {
        "STOP_FAILED $($_.Exception.Message)"
    } finally {
        foreach ($process in $open.Values) { try { $process.Dispose() } catch { } }
    }
}
