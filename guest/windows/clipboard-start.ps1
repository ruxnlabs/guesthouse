# Sent by the host through the agent. The host puts $helper, the helper in Base64, and $key, the new key
# it will ask the helper with, first. Sending the helper each time means any machine with the agent
# gets it, however old, and always the current version. The helper in the user's session starts it
# there, as that user, and writes it the key, which nothing else in the session is given.
. 'C:\Program Files\Guesthouse\session.ps1'
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\clipboard.ps1', [Convert]::FromBase64String($helper))
$run = Start-SessionScript -Name clipboard -File 'C:\Program Files\Guesthouse\clipboard.ps1' -Text $key -Sta
if (-not $run) { 'nobody is logged in' } elseif ($run.Code -gt 0) { 'started' } else { "not started: $($run.Output)" }
