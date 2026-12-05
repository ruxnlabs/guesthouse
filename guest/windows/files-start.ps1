# Sent by the host through the agent, with $helper, the helper in Base64, and $key first, like the
# clipboard's. The helper listens for the host on a port of its own, which Windows' firewall opens to
# the host's end of QEMU's private network and to nothing else.
. 'C:\Program Files\Guesthouse\session.ps1'
if (-not (Get-NetFirewallRule -DisplayName 'gpupv-files' -ea 0)) {
    New-NetFirewallRule -DisplayName 'gpupv-files' -Direction Inbound -Protocol TCP -LocalPort 8767 -RemoteAddress 10.0.2.2 -Action Allow | Out-Null
}
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\files.ps1', [Convert]::FromBase64String($helper))
$run = Start-SessionScript -Name files -File 'C:\Program Files\Guesthouse\files.ps1' -Text $key -Sta
if (-not $run) { 'nobody is logged in' } elseif ($run.Code -gt 0) { 'started' } else { "not started: $($run.Output)" }
