# The agent's way to the users' sessions, which the agent's scripts dot-source. The agent runs as SYSTEM,
# in a session with no desktop, so what has to run on a user's desktop goes to the agent's service on
# its control pipe, and the service passes it to the helper in that user's session (both are
# guesthouse-guest.exe). A session is named by its number, or as 'console': the one at Windows' console,
# or else the lowest-numbered one that someone is using, as by Remote Desktop, and only then one that
# was left disconnected. A session with no helper yet, as right after a sign-in or after the start
# that installs the helper, gets one started by the service, as its user, before the request.

# The control pipe's name, which only SYSTEM and administrators may read.
$SessionControl = 'HKLM:\SOFTWARE\Guesthouse\Session\Agent'
# The most the service may take before a request reaches its session: starting the session's helper
# there (15 seconds) and the console's work there (45 seconds), with some to spare. A request says how
# long it may take in all, and the service gives up on one whose time is up rather than pass it on.
$SessionWaitMs = 65000
# How much longer than that the agent waits for the service's answer, so the service says first.
$SessionSlackMs = 2000
# Where a viewer's helper's key is kept for the agent, which asks the helpers on loopback with it.
$HelperKeys = 'C:\ProgramData\Guesthouse\keys'

# One request on the control pipe and its answer, all within $Milliseconds, or nothing when the service
# isn't there, or the pipe isn't the service's: its owner has to be SYSTEM, which only the service and
# Windows can be. The service names the pipe in the registry, where only they may write, and only
# SYSTEM and administrators read.
function Send-SessionRequest([string]$Request, [int]$Milliseconds = 15000) {
    $name = (Get-ItemProperty -LiteralPath $SessionControl -Name Control -ErrorAction SilentlyContinue).Control
    if ($name -notmatch '^Guesthouse-[0-9a-f]{32}$') { return }
    # The service may learn who this is, as it has to, and not act as this.
    $pipe = [IO.Pipes.NamedPipeClientStream]::new('.', $name, [IO.Pipes.PipeDirection]::InOut, [IO.Pipes.PipeOptions]::Asynchronous,
        [Security.Principal.TokenImpersonationLevel]::Identification)
    $clock = [Diagnostics.Stopwatch]::StartNew()
    try {
        $pipe.Connect($Milliseconds)
        $owner = $pipe.GetAccessControl().GetOwner([Security.Principal.SecurityIdentifier]).Value
        if ($owner -ne 'S-1-5-18') { return }
        $line = [Text.Encoding]::UTF8.GetBytes("$Request`n")
        if (-not $pipe.WriteAsync($line, 0, $line.Length).Wait([int][Math]::Max(0, $Milliseconds - $clock.ElapsedMilliseconds))) { return }
        $reading = [IO.StreamReader]::new($pipe, [Text.Encoding]::UTF8).ReadToEndAsync()
        if ($reading.Wait([int][Math]::Max(0, $Milliseconds - $clock.ElapsedMilliseconds))) { $reading.Result.TrimEnd("`n") }
    } catch {
    } finally {
        $pipe.Dispose()
    }
}

function ConvertTo-SessionWord([string]$Text) {
    if (-not $Text) { return '-' }
    [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($Text))
}

# The sessions with someone in them: number, state, account, whether at the console, whether helped.
function Get-GuestSession {
    $answer = Send-SessionRequest 'sessions'
    if (-not $answer -or -not $answer.StartsWith('sessions')) { return }
    foreach ($line in @($answer -split "`n" | Select-Object -Skip 1)) {
        $parts = $line.TrimEnd("`r") -split "`t"
        if ($parts.Count -ne 5) { continue }
        [pscustomobject]@{
            Id = [int]$parts[0]; State = $parts[1]; User = $parts[2]
            Console = $parts[3] -eq 'console'; Helper = $parts[4] -eq 'helper'
        }
    }
}

# What the service answered for one session (guesthouse-guest.exe's broker). When it Ran: the session's number and
# account, the script's exit code (its process for a start) and what it wrote. When not: the Trouble,
# whether that was Nobody signed in, and whether it MayHaveRun all the same, as when the request went
# on to the helper and no answer came back.
function ConvertFrom-SessionAnswer([string]$Answer) {
    $words = "$Answer" -split ' '
    if ($words.Count -eq 5 -and $words[0] -eq 'ok') {
        return [pscustomobject]@{
            Ran = $true; Nobody = $false; MayHaveRun = $true; Trouble = ''
            Session = [int]$words[1]
            User = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($words[2]))
            Code = [int]$words[3]
            Output = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($words[4]))
        }
    }
    $trouble = switch ($words[0]) {
        'none' { 'nobody is logged in' }
        'late' { 'its time ran out before it reached the session' }
        'unreached' {
            try { "the session's helper wasn't there: " + [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($words[1])) }
            catch { "the session's helper wasn't there" }
        }
        'lost' { "the session's helper didn't answer" }
        'refused' { 'the service refused it' }
        '' { "the service didn't answer" }
        default { 'the service said something else' }
    }
    [pscustomobject]@{ Ran = $false; Nobody = $words[0] -eq 'none'; MayHaveRun = $words[0] -in '', 'lost'; Trouble = $trouble }
}

# A request for work in a session, which may take $Within milliseconds in all, and its answer. The
# service may first start the session's helper, and let the console's work there end.
function Send-SessionWork([string]$Verb, [string]$Target, [string]$Middle, [string]$Arguments, [string]$Text, [int]$Within) {
    $request = "$Verb $Target $Middle $(ConvertTo-SessionWord $Arguments) $(ConvertTo-SessionWord $Text) $Within"
    ConvertFrom-SessionAnswer (Send-SessionRequest $request ($Within + $SessionSlackMs))
}

# PowerShell's arguments for one of Guesthouse's scripts, run with no profile.
function Get-SessionArguments([string]$File, [string]$More, [switch]$Sta) {
    $arguments = '-NoProfile -NonInteractive -ExecutionPolicy Bypass'
    if ($Sta) { $arguments += ' -STA' }
    $arguments += " -File `"$File`""
    if ($More) { $arguments += " $More" }
    $arguments
}

# Runs a script in a user's session, as that user, and waits up to $Seconds for what it writes. Both
# say how it went as ConvertFrom-SessionAnswer does.
function Invoke-SessionScript([string]$File, [string]$More = '', [int]$Seconds = 30, [string]$Target = 'console', [string]$Text = '', [switch]$Sta) {
    Send-SessionWork 'run' $Target ([string]($Seconds * 1000)) (Get-SessionArguments $File $More -Sta:$Sta) $Text ($Seconds * 1000 + $SessionWaitMs)
}

# Runs a line of PowerShell in a user's session, as that user, and waits up to $Seconds for what it writes.
function Invoke-SessionCommand([string]$Command, [int]$Seconds = 30, [string]$Target = 'console') {
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($Command))
    Send-SessionWork 'run' $Target ([string]($Seconds * 1000)) "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand $encoded" '' ($Seconds * 1000 + $SessionWaitMs)
}

# The account of the session the host means, as for 'console' above.
function Get-SessionUser {
    $sessions = @(Get-GuestSession | Where-Object { $_.State -in 'active', 'disconnected' })
    $chosen = @($sessions | Where-Object Console) + @($sessions | Where-Object State -eq 'active' | Sort-Object Id) +
        @($sessions | Sort-Object Id) | Select-Object -First 1
    if ($chosen) { $chosen.User }
}

# Starts a script that goes on running in a user's session, under a name, after ending one of that
# name there. $Text is what it reads first, as a helper's key. The answer as the service gave it.
function Start-SessionScript([string]$Name, [string]$File, [string]$More = '', [string]$Target = 'console', [string]$Text = '', [switch]$Sta, [int]$Within = 25000 + $SessionWaitMs) {
    Send-SessionRequest "start $Target $Name $(ConvertTo-SessionWord (Get-SessionArguments $File $More -Sta:$Sta)) $(ConvertTo-SessionWord $Text) $Within" ($Within + $SessionSlackMs)
}

# Ends the scripts of that name in every session, each after its grace if it doesn't end by itself.
function Stop-SessionScript([string]$Name, [int]$GraceMilliseconds = 0, [int]$Milliseconds = $GraceMilliseconds + 30000) {
    Send-SessionRequest "stop $Name $GraceMilliseconds" $Milliseconds
}

# How long a start or stop of one of the viewer's helpers may take: the host's own wait for it, which
# it sets first as $helperSeconds, less what the way there and back and the agent's own start of the
# script take. Every wait of the guest's is inside it.
function New-HelperDeadline([int]$Seconds) {
    if ($Seconds -le 0) { $Seconds = 30 }
    [pscustomobject]@{ Clock = [Diagnostics.Stopwatch]::StartNew(); Milliseconds = $Seconds * 1000 - 5000 }
}

function Get-HelperLeft($Deadline) {
    [Math]::Max(0, $Deadline.Milliseconds - $Deadline.Clock.ElapsedMilliseconds)
}

# Ends one of the viewer's helpers wherever it runs: its key goes first, so nothing asks a helper that
# is going, or one that took its port after it; then the helpers go, through the sessions' helpers,
# which started them, and then any PowerShell still running its script, as one a scheduled task of a
# guest from before the session helper started, or one whose session helper went. Waits for them to
# end, as the port is free only then, while the deadline lets it.
function Stop-ViewerHelper([string]$Name, [int]$GraceMilliseconds = 0, $Deadline = (New-HelperDeadline 0)) {
    Remove-Item -LiteralPath (Join-Path $HelperKeys "$Name.key") -Force -ErrorAction SilentlyContinue
    Stop-SessionScript $Name $GraceMilliseconds ([Math]::Min($GraceMilliseconds + 30000, (Get-HelperLeft $Deadline))) | Out-Null
    $script = '\\(Guesthouse|gpupv)\\' + [regex]::Escape($Name) + '\.ps1"?(\s|$)'
    $left = @(Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.CommandLine -match $script })
    foreach ($process in $left) { Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $most = [Math]::Min(5000, (Get-HelperLeft $Deadline))
    while (@($left | Where-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue }).Count -and $clock.ElapsedMilliseconds -lt $most) {
        Start-Sleep -Milliseconds 100
    }
}

# Starts one of the viewer's helpers in the session the host means, as its user, once the host's
# start has ended the one before (helper-stop.ps1), within the deadline that set. Its key is new, made
# here: the helper reads it first, the agent keeps it where only SYSTEM and administrators may read
# it, and with -Tell the answer has it, for a helper the host reaches itself. Nothing else carries it,
# so no script, and no log of one, has it written in. Says 'started' once the helper this started
# listens on its port, or why not; a helper that doesn't listen in time, or whose start's answer
# didn't come, is ended, so none runs with a key no one kept. The helper is Guesthouse's program, which
# the session's helper runs where it is asked for the script of the helper's name in this folder,
# though no such file is there (helper-start.ps1).
function Start-ViewerHelper([string]$Name, [int]$Port, $Deadline = (New-HelperDeadline 0), [switch]$Sta, [switch]$Tell) {
    # What is kept back from the deadline: for the service's answer to come first, and to end a start
    # that came too late.
    $keptMs = $SessionSlackMs + 2000
    $within = (Get-HelperLeft $Deadline) - $keptMs
    if ($within -lt 1000) { return 'not started: no time left' }
    $bytes = [byte[]]::new(16)
    $random = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $random.GetBytes($bytes) } finally { $random.Dispose() }
    $key = [BitConverter]::ToString($bytes).Replace('-', '').ToLowerInvariant()
    $file = Join-Path $env:ProgramFiles "Guesthouse\$Name.ps1"
    $run = ConvertFrom-SessionAnswer (Start-SessionScript -Name $Name -File $file -Text $key -Sta:$Sta -Within $within)
    if ($run.Nobody) { return 'nobody is logged in' }
    $why = if (-not $run.Ran) { "not started: $($run.Trouble)" } elseif ($run.Code -le 0) { "not started: $($run.Output)" }
    while (-not $why -and -not (Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction SilentlyContinue | Where-Object OwningProcess -eq $run.Code)) {
        if ((Get-HelperLeft $Deadline) -le $keptMs -or -not (Get-Process -Id $run.Code -ErrorAction SilentlyContinue)) { $why = 'not listening' }
        else { Start-Sleep -Milliseconds 250 }
    }
    if ($why) {
        # Only a start that went on to the session can have left a helper running.
        if (($run.Ran -and $run.Code -gt 0) -or (-not $run.Ran -and $run.MayHaveRun)) {
            Stop-SessionScript $Name 0 ([Math]::Max(1000, (Get-HelperLeft $Deadline))) | Out-Null
        }
        return $why
    }
    New-HelperKeys
    [IO.File]::WriteAllText((Join-Path $HelperKeys "$Name.key"), $key)
    if ($Tell) { "started $key" } else { 'started' }
}

# The keys' folder, made for SYSTEM and administrators alone, whose rules guest-rights.ps1 keeps.
function New-HelperKeys {
    if (Test-Path -LiteralPath $HelperKeys) { return }
    $rules = [Security.AccessControl.DirectorySecurity]::new()
    $rules.SetAccessRuleProtection($true, $false)
    foreach ($sid in 'S-1-5-18', 'S-1-5-32-544') {
        $rules.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
                [Security.Principal.SecurityIdentifier]::new($sid), 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow'))
    }
    [void][IO.Directory]::CreateDirectory($HelperKeys, $rules)
}

# The key of the viewer's helper's last start, for asking it, or nothing.
function Get-ViewerHelperKey([string]$Name) {
    $file = Join-Path $HelperKeys "$Name.key"
    if (Test-Path -LiteralPath $file) { [IO.File]::ReadAllText($file).Trim() }
}
