# Sent by the host through the agent, with $helper, the helper in Base64, and $key first, as with the
# clipboard's. It runs with the user's ordinary rights: what needs an administrator, the driver's
# modes, the agent does for it (window-size-ask.ps1).
. 'C:\Program Files\Guesthouse\session.ps1'
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\window-size.ps1', [Convert]::FromBase64String($helper))
$run = Start-SessionScript -Name window-size -File 'C:\Program Files\Guesthouse\window-size.ps1' -Text $key
if (-not $run) { 'nobody is logged in'; return }
if ($run.Code -le 0) { "not started: $($run.Output)"; return }
# It compiles its calls to Windows before it listens, which took a second or two in a guest.
# Wait by elapsed time so refused loopback connects cannot block the agent past the host's timeout.
$clock = [Diagnostics.Stopwatch]::StartNew()
while ($clock.ElapsedMilliseconds -lt 10000) {
    try { [System.Net.Sockets.TcpClient]::new('127.0.0.1', 8768).Close(); 'started'; return } catch { Start-Sleep -Milliseconds 250 }
}
'not listening'
