# Has take-over-display.ps1 run at each sign-in, for the installer to call once. Runs as SYSTEM. The
# helper Windows starts in each session at sign-in runs it there (sign-in.ps1), with the size this
# writes, readable by everyone and changed only by SYSTEM and administrators. A task did this before,
# which goes.
# Usage: install-take-over.ps1 WIDTH HEIGHT HZ
param([int]$Width, [int]$Height, [int]$Hz)
$data = Join-Path $env:ProgramData 'Guesthouse'
New-Item -ItemType Directory -Force -Path $data | Out-Null
Set-Content -LiteralPath (Join-Path $data 'take-over.txt') -Value "$Width $Height $Hz" -Encoding ascii
Unregister-ScheduledTask -TaskName 'guesthouse-display' -Confirm:$false -ErrorAction SilentlyContinue
"the take-over runs at each sign-in at ${Width}x$Height $Hz Hz"
