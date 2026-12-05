# The agent's way to the users' sessions, which the agent's scripts dot-source. The agent runs as SYSTEM,
# in a session with no desktop, so what has to run on a user's desktop goes to the agent's service on
# its control pipe, and the service passes it to the helper Windows started in that user's session at
# sign-in (session-broker.cs, session-helper.cs). A session is named by its number, or as 'console':
# the one at Windows' console, or else the lowest-numbered one with a helper that someone is using, as
# by Remote Desktop, and only then one that was left disconnected. A session with someone in it and no
# helper, as a guest has at the start that installs the helper, gets one started for it, as its user,
# before the request.

$SessionRunKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
$SessionRunValue = 'GuesthouseSession'

# One request on the control pipe and its answer, or nothing when the service isn't there, or the
# pipe isn't the service's: its owner has to be SYSTEM, which only the service and Windows can be.
function Send-SessionRequest([string]$Request) {
    $pipe = [IO.Pipes.NamedPipeClientStream]::new('.', 'GuesthouseControl', [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(5000)
        $owner = $pipe.GetAccessControl().GetOwner([Security.Principal.SecurityIdentifier]).Value
        if ($owner -ne 'S-1-5-18') { return }
        $line = [Text.Encoding]::UTF8.GetBytes("$Request`n")
        $pipe.Write($line, 0, $line.Length)
        $pipe.Flush()
        [IO.StreamReader]::new($pipe, [Text.Encoding]::UTF8).ReadToEnd().TrimEnd("`n")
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

# Starts the helper, as its user, in each session that has someone in it and none, and waits a little
# for them to connect. Says how many it started.
function Start-SessionHelper {
    $command = (Get-ItemProperty -LiteralPath $SessionRunKey -Name $SessionRunValue -ErrorAction SilentlyContinue).$SessionRunValue
    if ($command -notmatch '^"([^"]+)"') { return 0 }
    $program = $Matches[1]
    $missing = @(Get-GuestSession | Where-Object { -not $_.Helper -and $_.State -in 'active', 'disconnected' })
    $started = 0
    foreach ($user in @($missing | ForEach-Object User | Select-Object -Unique)) {
        try {
            $action = New-ScheduledTaskAction -Execute $program -Argument '/late'
            $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive
            $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0
            Register-ScheduledTask -TaskName 'guesthouse-session-start' -Action $action -Principal $principal -Settings $settings -Force -ErrorAction Stop | Out-Null
            Start-ScheduledTask -TaskName 'guesthouse-session-start' -ErrorAction Stop
            $started++
            # The task's program is the helper itself, which goes on running after the task is gone.
            for ($i = 0; $i -lt 20 -and -not (Get-GuestSession | Where-Object { $_.User -eq $user -and $_.Helper }); $i++) {
                Start-Sleep -Milliseconds 250
            }
        } catch {
        } finally {
            Unregister-ScheduledTask -TaskName 'guesthouse-session-start' -Confirm:$false -ErrorAction SilentlyContinue
        }
    }
    $started
}

# What the service answered for one session: its number, account, the script's exit code (its process
# for a start) and what it wrote. Nothing when no session has a helper even after trying to start one.
function Send-SessionWork([string]$Verb, [string]$Target, [string]$Middle, [string]$Arguments, [string]$Text) {
    $request = "$Verb $Target $Middle $(ConvertTo-SessionWord $Arguments) $(ConvertTo-SessionWord $Text)"
    $answer = Send-SessionRequest $request
    if ($answer -eq 'none' -and (Start-SessionHelper)) { $answer = Send-SessionRequest $request }
    $words = "$answer" -split ' '
    if ($words.Count -ne 5 -or $words[0] -ne 'ok') { return }
    [pscustomobject]@{
        Session = [int]$words[1]
        User = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($words[2]))
        Code = [int]$words[3]
        Output = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($words[4]))
    }
}

# PowerShell's arguments for one of Guesthouse's scripts, run with no profile.
function Get-SessionArguments([string]$File, [string]$More, [switch]$Sta) {
    $arguments = '-NoProfile -NonInteractive -ExecutionPolicy Bypass'
    if ($Sta) { $arguments += ' -STA' }
    $arguments += " -File `"$File`""
    if ($More) { $arguments += " $More" }
    $arguments
}

# Runs a script in a user's session, as that user, and waits up to $Seconds for what it writes.
function Invoke-SessionScript([string]$File, [string]$More = '', [int]$Seconds = 30, [string]$Target = 'console', [string]$Text = '', [switch]$Sta) {
    Send-SessionWork 'run' $Target ([string]($Seconds * 1000)) (Get-SessionArguments $File $More -Sta:$Sta) $Text
}

# Runs a line of PowerShell in a user's session, as that user, and waits up to $Seconds for what it writes.
function Invoke-SessionCommand([string]$Command, [int]$Seconds = 30, [string]$Target = 'console') {
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($Command))
    Send-SessionWork 'run' $Target ([string]($Seconds * 1000)) "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand $encoded" ''
}

# The account of the session the host means, as for 'console' above, whether it has a helper or not.
function Get-SessionUser {
    $sessions = @(Get-GuestSession | Where-Object { $_.State -in 'active', 'disconnected' })
    $chosen = @($sessions | Where-Object Console) + @($sessions | Where-Object State -eq 'active' | Sort-Object Id) +
        @($sessions | Sort-Object Id) | Select-Object -First 1
    if ($chosen) { $chosen.User }
}

# Starts a script that goes on running in a user's session, under a name, after ending one of that
# name there. $Text is what it reads first, as a helper's key.
function Start-SessionScript([string]$Name, [string]$File, [string]$More = '', [string]$Target = 'console', [string]$Text = '', [switch]$Sta) {
    Send-SessionWork 'start' $Target $Name (Get-SessionArguments $File $More -Sta:$Sta) $Text
}

# Ends the scripts of that name in every session, each after its grace if it doesn't end by itself.
function Stop-SessionScript([string]$Name, [int]$GraceMilliseconds = 0) {
    Send-SessionRequest "stop $Name $GraceMilliseconds"
}

# A key for a helper that listens for the host: random, and new at each start.
function New-SessionKey {
    $bytes = [byte[]]::new(16)
    $random = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $random.GetBytes($bytes) } finally { $random.Dispose() }
    -join ($bytes | ForEach-Object { $_.ToString('x2') })
}
