# How each end of a connection to one of the viewer's helpers shows the other it has the key of the
# helper's start, which neither sends. The helper says a nonce first; the caller answers with a nonce
# of its own and its proof; the helper checks that and answers with its proof; and only once the
# caller has checked that does it say what it wants. So a program that took the helper's port while
# the helper wasn't there learns nothing and can't answer for it, and a caller without the key gets
# nothing. A proof is HMAC-SHA256, under the key, of words with both nonces in, so none counts twice:
#   caller: "caller HELPER-NONCE CALLER-NONCE"    helper: "helper CALLER-NONCE HELPER-NONCE"
# Nonces are 16 random bytes and proofs 32, both in lowercase hex. The agent's asks of the clipboard's
# and the window size's helpers dot-source this; the helpers' end is Guesthouse's program's
# (guest/windows/app, viewer.rs), and the host's is in the app (helper_key.rs). Confirm-HelperCaller is
# the helpers' end as the scripts had it, which the tests hold the caller's end to.

function New-HelperNonce {
    $bytes = [byte[]]::new(16)
    $random = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $random.GetBytes($bytes) } finally { $random.Dispose() }
    [BitConverter]::ToString($bytes).Replace('-', '').ToLowerInvariant()
}

function Get-HelperProof([string]$Key, [string]$Text) {
    $mac = [Security.Cryptography.HMACSHA256]::new([Text.Encoding]::UTF8.GetBytes($Key))
    try {
        [BitConverter]::ToString($mac.ComputeHash([Text.Encoding]::UTF8.GetBytes($Text))).Replace('-', '').ToLowerInvariant()
    } finally {
        $mac.Dispose()
    }
}

# Whether a proof is the one for the text, compared in a time that doesn't tell how much of it was.
function Test-HelperProof([string]$Key, [string]$Text, [string]$Proof) {
    $wanted = Get-HelperProof $Key $Text
    if ("$Proof".Length -ne $wanted.Length) { return $false }
    $differ = 0
    for ($i = 0; $i -lt $wanted.Length; $i++) { $differ = $differ -bor ([int]$wanted[$i] -bxor [int]$Proof[$i]) }
    $differ -eq 0
}

# A connection to or from a helper, whose reads and writes all end within one deadline for the
# whole of it, and whose reads take no more than they are allowed: neither the helper nor a program
# that took its port can hold up or fill up whoever is at this end, which may be the agent.
function New-HelperLink([Net.Sockets.TcpClient]$Client, [int]$Milliseconds) {
    [pscustomobject]@{
        Client = $Client; Stream = $Client.GetStream(); Milliseconds = $Milliseconds
        Clock = [Diagnostics.Stopwatch]::StartNew(); Pending = [Collections.Generic.List[byte]]::new(); Looked = 0; Ended = $false
    }
}

# Reads more into the link's pending bytes: false at the end of the connection, which marks it ended,
# or at the deadline or an error, which close it.
function Read-HelperMore($Link) {
    $left = $Link.Milliseconds - $Link.Clock.ElapsedMilliseconds
    $buffer = [byte[]]::new(65536)
    try {
        if ($left -le 0) { throw 'late' }
        $read = $Link.Stream.ReadAsync($buffer, 0, $buffer.Length)
        if (-not $read.Wait([int]$left)) { throw 'late' }
        if ($read.Result -le 0) { $Link.Ended = $true; return $false }
        $Link.Pending.AddRange([ArraySegment[byte]]::new($buffer, 0, $read.Result))
        $true
    } catch {
        $Link.Client.Dispose()
        $false
    }
}

# One line, without its line end, of at most $Most bytes; nothing otherwise, with the connection
# closed for a longer one, however much of it came at once.
function Read-HelperLine($Link, [int]$Most = 256) {
    while ($true) {
        $end = $Link.Pending.IndexOf([byte]10, $Link.Looked)
        if ($end -gt $Most) { $Link.Client.Dispose(); return }
        if ($end -ge 0) {
            $line = [Text.Encoding]::UTF8.GetString($Link.Pending.GetRange(0, $end).ToArray()).TrimEnd("`r")
            $Link.Pending.RemoveRange(0, $end + 1)
            $Link.Looked = 0
            return $line
        }
        $Link.Looked = $Link.Pending.Count
        if ($Link.Pending.Count -gt $Most) { $Link.Client.Dispose(); return }
        if (-not (Read-HelperMore $Link)) { return }
    }
}

# Everything until the other end closes, of at most $Most bytes; nothing otherwise.
function Read-HelperRest($Link, [int]$Most) {
    while ($Link.Pending.Count -le $Most -and (Read-HelperMore $Link)) { }
    if ($Link.Pending.Count -gt $Most) { $Link.Client.Dispose(); return }
    if ($Link.Ended) { [Text.Encoding]::UTF8.GetString($Link.Pending.ToArray()) }
}

# Writes the text whole before the deadline: false otherwise, with the connection closed.
function Send-HelperText($Link, [string]$Text) {
    $bytes = [Text.Encoding]::UTF8.GetBytes($Text)
    $left = $Link.Milliseconds - $Link.Clock.ElapsedMilliseconds
    try {
        if ($left -le 0 -or -not $Link.Stream.WriteAsync($bytes, 0, $bytes.Length).Wait([int]$left)) { throw 'late' }
        $true
    } catch {
        $Link.Client.Dispose()
        $false
    }
}

# The helper's end, on a connection it took: true once the caller has shown it has the key, and has
# been shown this end has it too.
function Confirm-HelperCaller($Link, [string]$Key) {
    $mine = New-HelperNonce
    if (-not (Send-HelperText $Link "$mine`n")) { return $false }
    $words = "$(Read-HelperLine $Link)".Split(' ')
    if ($words.Count -ne 2 -or $words[0] -notmatch '^[0-9a-f]{32}$') { return $false }
    if (-not (Test-HelperProof $Key "caller $mine $($words[0])" $words[1])) { return $false }
    Send-HelperText $Link "$(Get-HelperProof $Key "helper $($words[0]) $mine")`n"
}

# The caller's end: a link to the helper on the guest's loopback, once each end has shown the other
# it has the key, for the rest of the ask within the same $Milliseconds; nothing otherwise.
function Connect-ViewerHelper([int]$Port, [string]$Key, [int]$Milliseconds = 5000) {
    $client = [Net.Sockets.TcpClient]::new()
    $clock = [Diagnostics.Stopwatch]::StartNew()
    try {
        if (-not $client.ConnectAsync('127.0.0.1', $Port).Wait($Milliseconds)) { throw 'late' }
        $link = New-HelperLink $client ($Milliseconds - $clock.ElapsedMilliseconds)
        $theirs = "$(Read-HelperLine $link)"
        if ($theirs -notmatch '^[0-9a-f]{32}$') { throw 'not a helper' }
        $mine = New-HelperNonce
        if (-not (Send-HelperText $link "$mine $(Get-HelperProof $Key "caller $theirs $mine")`n")) { throw 'gone' }
        if (-not (Test-HelperProof $Key "helper $mine $theirs" "$(Read-HelperLine $link)")) { throw 'not ours' }
        $link
    } catch {
        $client.Dispose()
    }
}
