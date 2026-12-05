# Sent by the host through the agent, with $helperName first: clipboard, files, window-size or
# app-windows. It ends that helper, in whichever user's session it runs, through the helpers in the
# sessions, which started it under that name.
# The app windows helper has put a style on every window it shows, and it takes that off again when it
# ends. It ends itself when it finds this file, so it is given a moment before it is stopped.
. 'C:\Program Files\Guesthouse\session.ps1'
if ($helperName -eq 'app-windows') {
    [IO.File]::WriteAllText('C:\ProgramData\Guesthouse\app-windows.quit', 'quit')
    Stop-SessionScript $helperName 2000 | Out-Null
    # The helper runs as the user and cannot delete files in C:\ProgramData\Guesthouse once guest-rights.ps1 has locked it down.
    Remove-Item -LiteralPath 'C:\ProgramData\Guesthouse\app-windows.quit' -Force -ea 0
} else {
    Stop-SessionScript $helperName | Out-Null
}
