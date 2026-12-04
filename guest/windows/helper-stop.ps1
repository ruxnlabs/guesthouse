# Sent by the host through the agent, with $helperName first: clipboard, files, window-size or app-windows. It ends
# that helper. The helper's task runs conhost, which gives PowerShell a console with no window, and
# stopping the task ends conhost alone. The PowerShell under it would go on holding the helper's
# port, so the next helper could not listen. Its own PowerShell is ended too, found by its script,
# which a guest from before Program Files ran from C:\gpupv.
# The app windows helper has put a style on every window it shows, and it takes that off again when it ends. It
# ends itself when it finds this file, so it is given a moment before it is stopped like the others.
$scripts = "C:\Program Files\Guesthouse\$helperName.ps1", "C:\gpupv\$helperName.ps1"
function Get-Helper {
    Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" -ea 0 |
        Where-Object { $line = $_.CommandLine; $line -and ($scripts | Where-Object { $line.Contains($_) }) }
}
if ($helperName -eq 'app-windows') {
    [IO.File]::WriteAllText('C:\ProgramData\Guesthouse\app-windows.quit', 'quit')
    for ($i = 0; $i -lt 20 -and (Get-Helper); $i++) { Start-Sleep -Milliseconds 100 }
}
Stop-ScheduledTask -TaskName "gpupv-$helperName" -ea 0
Get-Helper | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ea 0 }
# The helper runs as the user and cannot delete files in C:\ProgramData\Guesthouse once guest-rights.ps1 has locked it down.
if ($helperName -eq 'app-windows') {
    Remove-Item -LiteralPath 'C:\ProgramData\Guesthouse\app-windows.quit' -Force -ea 0
}
