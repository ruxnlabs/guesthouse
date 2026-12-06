# Sent by the host through the agent, with $helper, the helper in Base64, first, like the clipboard's.
# The helper listens for the host on a port of its own, which Windows' firewall opens to the host's end
# of QEMU's private network and to nothing else, and the host is told its key.
. 'C:\Program Files\Guesthouse\session.ps1'
if (-not (Get-NetFirewallRule -DisplayName 'gpupv-files' -ea 0)) {
    New-NetFirewallRule -DisplayName 'gpupv-files' -Direction Inbound -Protocol TCP -LocalPort 8767 -RemoteAddress 10.0.2.2 -Action Allow | Out-Null
}
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\files.ps1', [Convert]::FromBase64String($helper))
Start-ViewerHelper -Name files -Port 8767 -Deadline $helperDeadline -Sta -Tell
