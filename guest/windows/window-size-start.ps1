# Sent by the host through the agent, with $helper, the helper in Base64, first, as with the
# clipboard's. It runs with the user's ordinary rights: what needs an administrator, the driver's
# modes, the agent does for it (window-size-ask.ps1). It compiles its calls to Windows before it
# listens, which took a second or two in a guest.
. 'C:\Program Files\Guesthouse\session.ps1'
[IO.File]::WriteAllBytes('C:\Program Files\Guesthouse\window-size.ps1', [Convert]::FromBase64String($helper))
Start-ViewerHelper -Name window-size -Port 8768 -Deadline $helperDeadline
