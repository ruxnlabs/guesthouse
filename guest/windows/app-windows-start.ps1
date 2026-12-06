# Sent by the host through the agent, with two things first: $helper, app-windows.ps1, and $source,
# app-windows.cs, both in Base64. The helper listens for the host on a port of its own, which Windows'
# firewall opens to the host's end of QEMU's private network and to nothing else, and the host is told
# its key. It runs as the user with the user's ordinary rights, as the files helper does: a program
# the user starts from the app then has no more rights than one started from the Start menu. What
# this loses is a window of an elevated program, which an ordinary program cannot move, so it is shown
# where it is, and its events reach the helper only by the slow look every second. It compiles before
# it listens, which takes a few seconds in a guest, inside the host's wait for the start.
. 'C:\Program Files\Guesthouse\session.ps1'
if (-not (Get-NetFirewallRule -DisplayName 'gpupv-app-windows' -ea 0)) {
    New-NetFirewallRule -DisplayName 'gpupv-app-windows' -Direction Inbound -Protocol TCP -LocalPort 8769 -RemoteAddress 10.0.2.2 -Action Allow | Out-Null
}
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\app-windows.cs', [Convert]::FromBase64String($source))
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\app-windows.ps1', [Convert]::FromBase64String($helper))
# The helper runs as the user and cannot delete files in C:\ProgramData\Guesthouse once guest-rights.ps1 has locked it down.
Remove-Item -LiteralPath 'C:\ProgramData\Guesthouse\app-windows.quit' -Force -ea 0
Start-ViewerHelper -Name app-windows -Port 8769 -Deadline $helperDeadline -Sta -Tell
