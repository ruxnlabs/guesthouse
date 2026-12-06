# Sent by the host through the agent. The host puts $helper, the helper in Base64, first. Sending the
# helper each time means any machine with the agent gets it, however old, and always the current
# version. The helper in the user's session starts it there, as that user, with a new key, which only
# it and the agent have (session.ps1).
. 'C:\Program Files\Guesthouse\session.ps1'
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\clipboard.ps1', [Convert]::FromBase64String($helper))
Start-ViewerHelper -Name clipboard -Port 8766 -Deadline $helperDeadline -Sta
