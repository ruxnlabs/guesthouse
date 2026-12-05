# Sent by the host through the agent, with three things first: $helper, app-windows.ps1, and $source,
# app-windows.cs, both in Base64, and $key, as with the clipboard's. The helper listens for the host on
# a port of its own, which Windows' firewall opens to the host's end of QEMU's private network and to
# nothing else. It runs as the user with the user's ordinary rights, as the files helper does: a
# program the user starts from the app then has no more rights than one started from the Start menu.
# What this loses is a window of an elevated program, which an ordinary program cannot move, so it is
# shown where it is, and its events reach the helper only by the slow look every second.
. 'C:\Program Files\Guesthouse\session.ps1'
if (-not (Get-NetFirewallRule -DisplayName 'gpupv-app-windows' -ea 0)) {
    New-NetFirewallRule -DisplayName 'gpupv-app-windows' -Direction Inbound -Protocol TCP -LocalPort 8769 -RemoteAddress 10.0.2.2 -Action Allow | Out-Null
}
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\app-windows.cs', [Convert]::FromBase64String($source))
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\app-windows.ps1', [Convert]::FromBase64String($helper))
# The helper runs as the user and cannot delete files in C:\ProgramData\Guesthouse once guest-rights.ps1 has locked it down.
Remove-Item -LiteralPath 'C:\ProgramData\Guesthouse\app-windows.quit' -Force -ea 0
$run = Start-SessionScript -Name app-windows -File 'C:\Program Files\Guesthouse\app-windows.ps1' -Text $key -Sta
if (-not $run) { 'nobody is logged in'; return }
if ($run.Code -le 0) { "not started: $($run.Output)"; return }
# It compiles the helper before it listens, which takes a few seconds in a guest.
# Wait by elapsed time: a refused loopback connect on Windows takes ~1-2 s, so a fixed count
# would block the single-threaded agent far past the host's timeout if the helper exits early.
$clock = [Diagnostics.Stopwatch]::StartNew()
while ($clock.ElapsedMilliseconds -lt 20000) {
    try { [System.Net.Sockets.TcpClient]::new('127.0.0.1', 8769).Close(); 'started'; return } catch { Start-Sleep -Milliseconds 250 }
}
'not listening'
