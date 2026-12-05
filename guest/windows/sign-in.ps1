# What runs when someone signs in to Windows in its VM: the helper Windows starts in the session runs
# it, as that user, once the agent's service has it do so, which the service doesn't on a PC. First the
# display driver's take-over, where the driver is in, at the size its install left in take-over.txt;
# then the basic display's mode. Each says what it did, which the service keeps in cap\sign-in.log.
$program = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'
$takeOver = Join-Path $program 'idd\take-over-display.ps1'
$size = @("$(Get-Content -LiteralPath (Join-Path $data 'take-over.txt') -ErrorAction SilentlyContinue)".Trim() -split ' ' |
        Where-Object { $_ -match '^\d+$' })
if ($size.Count -eq 3 -and (Test-Path -LiteralPath $takeOver)) { & $takeOver $size[0] $size[1] $size[2] }
$setMode = Join-Path $program 'setmode.ps1'
if (Test-Path -LiteralPath $setMode) { "setmode: $((& $setMode) -join '; ')" }
