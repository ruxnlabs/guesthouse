# Sent by the host through the agent, with $helperName and $helperSeconds first: clipboard, files,
# window-size or app-windows, and how long the host waits for this and anything sent after it, which
# a start is. It ends that helper, in whichever user's session it runs, and its key goes (session.ps1).
# The deadline it sets is the start's too.
# The app windows helper has put a style on every window it shows, and it takes that off again when it
# ends. It ends itself when it finds this file, so it is given a moment before it is stopped.
. 'C:\Program Files\Guesthouse\session.ps1'
$helperDeadline = New-HelperDeadline $helperSeconds
if ($helperName -eq 'app-windows') {
    [IO.File]::WriteAllText('C:\ProgramData\Guesthouse\app-windows.quit', 'quit')
    Stop-ViewerHelper $helperName 2000 $helperDeadline
    # The helper runs as the user and cannot delete files in C:\ProgramData\Guesthouse once guest-rights.ps1 has locked it down.
    Remove-Item -LiteralPath 'C:\ProgramData\Guesthouse\app-windows.quit' -Force -ea 0
} else {
    Stop-ViewerHelper $helperName 0 $helperDeadline
}
