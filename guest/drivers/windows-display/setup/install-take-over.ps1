# Has take-over-display.ps1 run in the session at the console, for the installer to call once. Runs
# as SYSTEM. The helper in the session at Windows' console runs it there (console.ps1), as that
# session comes to the console, with the size this
# writes, readable by everyone and changed only by SYSTEM and administrators. A task did this before,
# which goes.
# Usage: install-take-over.ps1 WIDTH HEIGHT HZ
param([int]$Width, [int]$Height, [int]$Hz)
$data = Join-Path $env:ProgramData 'Guesthouse'
New-Item -ItemType Directory -Force -Path $data | Out-Null
Set-Content -LiteralPath (Join-Path $data 'take-over.txt') -Value "$Width $Height $Hz" -Encoding ascii
Unregister-ScheduledTask -TaskName 'guesthouse-display' -Confirm:$false -ErrorAction SilentlyContinue
"the take-over runs at the console at ${Width}x$Height $Hz Hz"
