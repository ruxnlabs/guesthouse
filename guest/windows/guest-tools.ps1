# Guesthouse's own part of the guest: the agent, the service that runs it, the script that hands the
# agent over to that service, the helper Windows starts in each user's session, and the uninstaller,
# in Program Files, where only SYSTEM and administrators can change them, with an entry in Apps &
# features. Setup runs it from the disc where the disc has no Guesthouse Tools setup to run, that
# setup runs it from its install folder, and the host sends it at every start, through the agent.
# The agent is Guesthouse's own program, guesthouse-guest.exe, where the host has it to send, and
# agent.ps1 where it hasn't: the service, a copy of the same program, runs it when it is there.
# What comes first: $files, each file's name and its bytes, and $version, the app's, which setup
# doesn't have; from a start also $refresh, scripts that the console's work runs (console.ps1), which
# are written only where the guest has a copy. Setup starts the service it makes at its own end. What Guesthouse keeps, the token, logs and results, is in
# ProgramData.
#
# A guest made before this runs the agent from the gpupv-agent task. The agent can't hand itself
# over while it runs, so the service is set up here and left stopped, and a task of its own runs
# handover.ps1 once this request has its answer. Until that has the service's agent up, the task's
# agent serves, and it keeps getting the new agent too. The same hand-over has the service run a
# program made from new source once that has worked under a service of its own. A new agent alone
# needs neither: the service's agent ends itself to take it. Says what is to come and the agent's process, or why not.
#
# Such a guest also has everything in C:\gpupv, which goes to the new folders first: the token, for
# SYSTEM and administrators alone before anything is in it, and in its place only once it is all
# there, then the rest, file by file, each where it now belongs, unless it is there already. The
# tasks that run something there run it from its new place, but for the agent's own, which stays
# until the hand-over. The hand-over takes C:\gpupv away once the service runs the agent, and a
# later start what was left in it. Until then everything from before is where it was, so a guest
# whose move failed goes on as before, and the next start tries again.
#
# The helper in each session, another copy of the program, does what tasks registered for one account did
# before: the sign-in tasks gpupv-setmode and guesthouse-display, the tasks the viewer's helpers ran
# in, and the ones a start ran its scripts on the desktop with. Those go, and the viewer's helpers
# they started with them. Windows starts the helper at each sign-in from the Run key; a new program
# for it has the old helpers end, and the service starts the new one in a session that has none when
# a request needs it there. The helper has only the service to reach, so it takes the tasks' place
# once the service runs the program made from these sources: at once where it does, and otherwise
# when the host sends this again after the hand-over has the service run it. Until then the tasks do
# what they did, so an update that fails or is cut short leaves the guest working as it was.
$ErrorActionPreference = 'Stop'
$program = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'
$old = 'C:\gpupv'
$serviceName = 'GuesthouseAgent'
$trialName = 'GuesthouseAgentTrial'
$oldTask = 'gpupv-agent'
$handoverTask = 'guesthouse-handover'
$uninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools'
$runKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
$sessionValue = 'GuesthouseSession'
$windowAppValue = 'GuesthouseApp'
# The service and the session's helper are both Guesthouse's own program, each a copy of its own.
$guestProgram = 'guesthouse-guest.exe'
# What ran as one account before, and the session's helper does now.
$replacedTasks = 'gpupv-setmode', 'guesthouse-display', 'gpupv-clipboard', 'gpupv-files', 'gpupv-window-size',
    'gpupv-app-windows', 'gpupv-idle-input', 'gpupv-share', 'ghdisplay', 'ghsetmode', 'ghapply-display'
# The viewer's helpers, which those tasks ran and which go on listening once their task has gone.
$viewerHelpers = 'clipboard', 'files', 'window-size', 'app-windows'

# Writes the file when its bytes differ, by way of a new file, as one the disc left is read-only.
function Set-FileBytes([string]$Path, [byte[]]$Bytes) {
    if ((Test-Path -LiteralPath $Path) -and
        [Convert]::ToBase64String([IO.File]::ReadAllBytes($Path)) -eq [Convert]::ToBase64String($Bytes)) { return $false }
    [IO.File]::WriteAllBytes("$Path.new", $Bytes)
    # A copy from the install disc keeps the disc's read-only mark.
    if (Test-Path -LiteralPath $Path) { (Get-Item -LiteralPath $Path).IsReadOnly = $false }
    # A program that runs, as the agent's does, can't be written over but can be renamed: it goes
    # aside, and Remove-SetAside takes it away once nothing runs it.
    if ($Path -like '*.exe' -and (Test-Path -LiteralPath $Path)) {
        Move-Item -LiteralPath $Path -Destination ('{0}.old-{1}' -f $Path, [DateTime]::UtcNow.Ticks) -Force
    }
    Move-Item -LiteralPath "$Path.new" -Destination $Path -Force
    $true
}

# Programs Set-FileBytes set aside, which go once nothing runs them.
function Remove-SetAside {
    foreach ($aside in @(Get-ChildItem -LiteralPath $program -Filter '*.exe.old-*' -ErrorAction SilentlyContinue)) {
        Remove-Item -LiteralPath $aside.FullName -Force -ErrorAction SilentlyContinue
    }
}

# What else this did, after what it says.
function Get-Notes { if ($notes) { '; ' + ($notes -join '; ') } }

# A copy of Guesthouse's program for one part of it, named for the part and the program's bytes,
# unless it is there already: a new program makes copies of its own, beside the ones that run, and
# the copy goes by its name (guesthouse-guest.exe's main). The C# programs had the same names, made
# from their source.
function Get-Program([string]$Name) {
    $bytes = $files[$guestProgram]
    if (-not $bytes) { throw "no $guestProgram to run the service with" }
    $made = Join-Path $program ('{0}-{1}.exe' -f $Name, (Get-Hash $bytes).Substring(0, 12).ToLowerInvariant())
    if (-not (Test-Path -LiteralPath $made)) {
        $making = Join-Path $program "$Name-new.exe"
        Remove-Item -LiteralPath $making -Force -ErrorAction SilentlyContinue
        [IO.File]::WriteAllBytes($making, $bytes)
        Move-Item -LiteralPath $making -Destination $made -Force
    }
    $made
}

function Get-Hash([byte[]]$Bytes) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { [BitConverter]::ToString($sha.ComputeHash($Bytes)).Replace('-', '') } finally { $sha.Dispose() }
}

# Where something from C:\gpupv belongs now, by its path in there: a program in Program Files, with
# the display driver's folder, and anything else in ProgramData.
function Get-NewPlace([string]$Inside) {
    $first = ($Inside -split '[\\/]')[0]
    $isProgram = $first -eq 'idd' -or ($first -eq $Inside -and [IO.Path]::GetExtension($first) -in '.ps1', '.cs', '.dll', '.exe')
    Join-Path $(if ($isProgram) { $program } else { $data }) $Inside
}

# A task's arguments with each path in C:\gpupv put where it belongs now. A path in quotes keeps
# them. One with none gets double quotes, as the new place may have a space, but not inside double
# quotes, as a -Command's, where quotes of either kind would change what the command does: there a
# place with a space can't go, which it throws for, and the task is left as it was.
function Get-MovedArguments([string]$Arguments) {
    $pattern = '(["'']?)' + [regex]::Escape($old) + '\\([^"''\s]+)\1'
    $now = $Arguments
    $found = [regex]::Matches($Arguments, $pattern, 'IgnoreCase')
    for ($i = $found.Count - 1; $i -ge 0; $i--) {
        $path = $found[$i]
        $quote = $path.Groups[1].Value
        $place = Get-NewPlace $path.Groups[2].Value
        $inQuotes = ($Arguments.Substring(0, $path.Index).Split('"').Count - 1) % 2 -eq 1
        if ($quote) { $with = $quote + $place + $quote }
        elseif (-not $inQuotes) { $with = '"' + $place + '"' }
        elseif ($place -notmatch '\s') { $with = $place }
        else { throw "$place has a space" }
        $now = $now.Substring(0, $path.Index) + $with + $now.Substring($path.Index + $path.Length)
    }
    $now
}

# Moves what a guest from before kept in C:\gpupv, and says what it did.
function Move-OldFolder {
    $token = Join-Path $data 'token.txt'
    $oldToken = Join-Path $old 'token.txt'
    $have = (Test-Path -LiteralPath $token) -and (Get-Item -LiteralPath $token).Length -gt 0
    if (-not $have -and (Test-Path -LiteralPath $oldToken)) {
        $staged = "$token.new"
        [IO.File]::WriteAllText($staged, '')
        & icacls.exe $staged /inheritance:r /grant:r '*S-1-5-18:(F)' '*S-1-5-32-544:(F)' | Out-Null
        if ($LASTEXITCODE -ne 0) { Remove-Item -LiteralPath $staged -Force; throw "the token's rules were not set ($LASTEXITCODE)" }
        [IO.File]::WriteAllBytes($staged, [IO.File]::ReadAllBytes($oldToken))
        Move-Item -LiteralPath $staged -Destination $token -Force
    }
    $copied = 0
    foreach ($file in @(Get-ChildItem -LiteralPath $old -Recurse -File -Force)) {
        $to = Get-NewPlace $file.FullName.Substring($old.Length).TrimStart('\', '/')
        # One a start made empty first, as guest-rights.ps1 does the session scripts' results, takes
        # what was in the old one, with its own rules.
        $fill = (Test-Path -LiteralPath $to) -and (Get-Item -LiteralPath $to).Length -eq 0 -and $file.Length -gt 0
        if ((Test-Path -LiteralPath $to) -and -not $fill) { continue }
        # By way of a copy renamed into place, so a move cut short leaves no part of a file there.
        $part = "$to.part"
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $to) | Out-Null
        Copy-Item -LiteralPath $file.FullName -Destination $part -Force
        if ($fill) {
            $rules = Get-Acl -LiteralPath $part
            $rules.SetSecurityDescriptorSddlForm((Get-Acl -LiteralPath $to).GetSecurityDescriptorSddlForm('Access'), 'Access')
            Set-Acl -LiteralPath $part -AclObject $rules
        }
        Move-Item -LiteralPath $part -Destination $to -Force
        $copied++
    }
    if ($copied) { "moved $copied from $old" }
    foreach ($task in @(Get-ScheduledTask -ErrorAction SilentlyContinue)) {
        if ($task.TaskName -in $oldTask, $handoverTask) { continue }
        $actions = @($task.Actions)
        try { $now = @(foreach ($action in $actions) { Get-MovedArguments "$($action.Arguments)" }) }
        catch { "the task $($task.TaskName) still runs from $old"; continue }
        $moved = $false
        for ($i = 0; $i -lt $actions.Count; $i++) {
            if ($now[$i] -ne "$($actions[$i].Arguments)") { $actions[$i].Arguments = $now[$i]; $moved = $true }
        }
        if (-not $moved) { continue }
        # Someone else's task, which the files' move doesn't wait for.
        try {
            Set-ScheduledTask -TaskName $task.TaskName -TaskPath $task.TaskPath -Action $task.Actions | Out-Null
            "moved the task $($task.TaskName)"
        } catch {
            "the task $($task.TaskName) still runs from $old"
        }
    }
}

# The agent a task's action runs: with -File as setup made it, by the hand-over's guard, or nothing.
function Get-TaskScript($Task) {
    foreach ($action in @($Task.Actions)) {
        $arguments = "$($action.Arguments)"
        if ($arguments -match "& '([^']+)'") { return $Matches[1] }
        if ($arguments -match '-File\s+(?:"([^"]+)"|(\S+))') {
            if ($Matches[1]) { return $Matches[1] }
            return $Matches[2]
        }
    }
}

# Has Windows start the helper in each session at sign-in. A new program has the helpers that run
# the one before end, and that one goes once nothing runs it; the agent starts the new one where it
# needs one. Says so when the program is new.
function Set-SessionHelper([string]$Made) {
    $command = '"{0}"' -f $Made
    $before = (Get-ItemProperty -LiteralPath $runKey -Name $sessionValue -ErrorAction SilentlyContinue).$sessionValue
    $new = $before -ne $command
    if ($new) {
        New-ItemProperty -Path $runKey -Name $sessionValue -Value $command -PropertyType String -Force | Out-Null
        if ($before) {
            . (Join-Path $program 'session.ps1')
            [void](Send-SessionRequest 'quit')
            # Each ends once it has answered, and its program can only go once it has.
            for ($i = 0; $i -lt 20 -and @(Get-Process -Name 'guesthouse-session-*' -ErrorAction SilentlyContinue | Where-Object Path -ne $Made).Count; $i++) {
                Start-Sleep -Milliseconds 250
            }
        }
    }
    # Also at a later start, for one a helper still held then.
    foreach ($old in @(Get-ChildItem -LiteralPath $program -Filter 'guesthouse-session-*.exe' -ErrorAction SilentlyContinue)) {
        if ($old.FullName -ne $Made) { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction SilentlyContinue }
    }
    if ($new) { 'the session helper is new' }
}

# Ends the viewer's helpers that a task of a guest from before started, in either folder: the ones no
# session's helper started. Each takes its port until it ends, which this waits for. A later start
# ends any that is left, as it finds them by their script and not by their task.
function Stop-LegacyHelpers {
    $script = '\\(Guesthouse|gpupv)\\(' + (($viewerHelpers | ForEach-Object { [regex]::Escape($_) }) -join '|') + ')\.ps1"?(\s|$)'
    $sessionHelpers = @(Get-Process -Name 'guesthouse-session-*' -ErrorAction SilentlyContinue | ForEach-Object Id)
    $legacy = @(Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.CommandLine -match $script -and $_.ParentProcessId -notin $sessionHelpers })
    if (-not $legacy) { return }
    foreach ($process in $legacy) { Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (($left = @($legacy | Where-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue })).Count -and $clock.ElapsedMilliseconds -lt 5000) {
        Start-Sleep -Milliseconds 100
    }
    "ended $($legacy.Count - $left.Count) helper$(if ($legacy.Count - $left.Count -ne 1) { 's' }) from before"
    if ($left.Count) { "$($left.Count) from before did not end" }
}

# The size the display driver's take-over task ran at, which console.ps1 now reads, unless the driver's
# install wrote it already. A task something else wrapped doesn't show it, and gets the take-over's own.
function Save-TakeOverSize($Task) {
    $file = Join-Path $data 'take-over.txt'
    if (Test-Path -LiteralPath $file) { return }
    $size = '1920 1080 60'
    foreach ($action in @($Task.Actions)) {
        if ("$($action.Arguments)" -match 'take-over-display\.ps1"?\s+(\d+)\s+(\d+)\s+(\d+)') { $size = "$($Matches[1]) $($Matches[2]) $($Matches[3])" }
    }
    Set-Content -LiteralPath $file -Value $size -Encoding ascii
}

# The program a service runs, from its command line: "PROGRAM" "DATA".
function Get-ServiceProgram([string]$Name) {
    $service = Get-CimInstance Win32_Service -Filter "Name = '$Name'" -ErrorAction SilentlyContinue
    if ($service -and "$($service.PathName)" -match '^"([^"]+)"') { $Matches[1] }
}

$notes = @()
try {
    New-Item -ItemType Directory -Force -Path $program, $data | Out-Null
    if (Test-Path -LiteralPath $old) { $notes += @(Move-OldFolder) }
    Remove-SetAside
    $changed = @{}
    foreach ($name in $files.Keys) {
        if (Set-FileBytes (Join-Path $program $name) $files[$name]) { $changed[$name] = $true }
    }
    if ($refresh) {
        foreach ($name in $refresh.Keys) {
            $copy = Join-Path $program $name
            if ((Test-Path -LiteralPath $copy) -and (Set-FileBytes $copy $refresh[$name])) { $notes += "refreshed $name" }
        }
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
    if ($previous -and $previous.State -eq 'Running') { "handover running$(Get-Notes) (agent $PID)"; return }
    if ($previous) { Unregister-ScheduledTask -TaskName $handoverTask -Confirm:$false }
    # Left by a hand-over cut short while it tried a new program.
    if (Get-Service -Name $trialName -ErrorAction SilentlyContinue) {
        Stop-Service -Name $trialName -Force -ErrorAction SilentlyContinue
        & sc.exe delete $trialName | Out-Null
    }

    # The service's program is named for its bytes, so a new program makes a copy of its own, beside
    # the one the service runs, which the hand-over then has the service run. Both copies are made
    # before anything else changes, so one that can't be made leaves everything as it was.
    $serviceProgram = Get-Program 'guesthouse-agent'
    $helperProgram = Get-Program 'guesthouse-session'

    $service = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
    $installed = -not $service
    $newProgram = $service -and (Get-ServiceProgram $serviceName) -ne $serviceProgram
    if (-not $service) {
        # Started by hand until the hand-over has seen it work, so a boot before then runs one agent.
        $start = if ($task) { 'Manual' } else { 'Automatic' }
        New-Service -Name $serviceName -BinaryPathName ('"{0}" "{1}"' -f $serviceProgram, $data) -DisplayName 'Guesthouse agent' `
            -Description "Runs the agent of the Guesthouse app while Windows runs in its VM. It does nothing when Windows starts on a PC." `
            -StartupType $start | Out-Null
        & sc.exe failure $serviceName reset= 86400 actions= restart/5000/restart/10000/restart/30000 | Out-Null
    }

    # The service runs the program made from these sources, or will from its first start.
    if (-not $task -and -not $newProgram) {
        $notes += @(Set-SessionHelper $helperProgram)
        foreach ($name in $replacedTasks) {
            $replaced = Get-ScheduledTask -TaskName $name -ErrorAction SilentlyContinue | Select-Object -First 1
            if (-not $replaced) { continue }
            if ($name -eq 'guesthouse-display') { Save-TakeOverSize $replaced }
            if ($replaced.State -eq 'Running') { Stop-ScheduledTask -TaskName $name -ErrorAction SilentlyContinue }
            Unregister-ScheduledTask -TaskName $name -Confirm:$false
            $notes += "took away the task $name"
        }
        $notes += @(Stop-LegacyHelpers)
    }

    # The window and tray icon start at each sign-in, where the host has sent one.
    $windowApp = Join-Path $program 'guesthouse-guest-app.exe'
    if (Test-Path -LiteralPath $windowApp) {
        $command = '"{0}" --tray' -f $windowApp
        if ((Get-ItemProperty -LiteralPath $runKey -Name $windowAppValue -ErrorAction SilentlyContinue).$windowAppValue -ne $command) {
            New-ItemProperty -Path $runKey -Name $windowAppValue -Value $command -PropertyType String -Force | Out-Null
            $notes += 'the window app starts at sign-in'
        }
    }

    # Made once and then only written to, so what the setup put in it stays.
    if (-not (Test-Path -LiteralPath $uninstallKey)) { New-Item -Path $uninstallKey -Force | Out-Null }
    $setupUninstaller = Join-Path $program 'uninstall.exe'
    if (Test-Path -LiteralPath $setupUninstaller) {
        # Guesthouse Tools' setup installed them here: removing them is its uninstaller's, which runs
        # uninstall.ps1 too.
        $entries = @(
            @('DisplayName', 'Guesthouse Tools', 'String'),
            @('Publisher', 'RUXN LLC', 'String'),
            @('DisplayIcon', "$setupUninstaller,0", 'String'),
            @('UninstallString', ('"{0}" --uninstall' -f $setupUninstaller), 'String'),
            @('QuietUninstallString', ('"{0}" --uninstall --silent' -f $setupUninstaller), 'String'))
    } else {
        $uninstall = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "{0}"' -f (Join-Path $program 'uninstall.ps1')
        $entries = @(
            @('DisplayName', 'Guesthouse guest tools', 'String'),
            @('Publisher', 'Guesthouse', 'String'),
            @('UninstallString', $uninstall, 'String'),
            @('QuietUninstallString', "$uninstall -Quiet", 'String'))
    }
    foreach ($entry in $entries + @(
            @('DisplayVersion', "$version", 'String'),
            @('InstallLocation', $program, 'String'),
            @('NoModify', 1, 'DWord'),
            @('NoRepair', 1, 'DWord'))) {
        New-ItemProperty -Path $uninstallKey -Name $entry[0] -Value $entry[1] -PropertyType $entry[2] -Force | Out-Null
    }

    # Left by a hand-over that couldn't take all of it.
    if (-not $task -and (Test-Path -LiteralPath $old)) {
        Remove-Item -LiteralPath $old -Recurse -Force -ErrorAction SilentlyContinue
        $notes += $(if (Test-Path -LiteralPath $old) { "$old is still there" } else { "took away $old" })
    }

    if ($installed -and -not $task) {
        "tools installed$(Get-Notes) (agent $PID)"
    } elseif ($task -or $newProgram) {
        $action = New-ScheduledTaskAction -Execute 'powershell.exe' `
            -Argument ('-NoProfile -ExecutionPolicy Bypass -File "{0}" -Data "{1}" -Old "{2}" -Program "{3}"' -f (Join-Path $program 'handover.ps1'), $data, $old, $serviceProgram)
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 10)
        # What the hand-over says comes after this, so a word it couldn't write isn't taken from one before.
        Add-Content -LiteralPath (Join-Path $data 'handover.log') -Value "$((Get-Date).ToString('s')) handing over"
        Register-ScheduledTask -TaskName $handoverTask -Action $action -User 'SYSTEM' -RunLevel Highest -Settings $settings -Force | Out-Null
        Start-ScheduledTask -TaskName $handoverTask
        "handing over$(Get-Notes) (agent $PID)"
    } elseif ($changed['agent.ps1'] -or $changed['guesthouse-guest.exe']) {
        "agent updated$(Get-Notes) (agent $PID)"
    } else {
        "tools current$(Get-Notes) (agent $PID)"
    }
} catch {
    "FAILED: $($_.Exception.Message)$(Get-Notes) (agent $PID)"
}
