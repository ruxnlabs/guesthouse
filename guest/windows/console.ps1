# The console's work: what runs in the session at Windows' console in its VM, as that session comes
# there, at a sign-in at the console, a switch of user or a session moved there. The helper in the
# session runs it, as that user, when the agent's service has it do so, which the service doesn't on a
# PC and never in a session that isn't at the console. First the display driver's take-over, where the
# driver is in, at the size its install left in take-over.txt; then the basic display's mode. Each
# says what it did, which the service keeps in cap\console.log.
$program = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'
$takeOver = Join-Path $program 'idd\take-over-display.ps1'
$size = @("$(Get-Content -LiteralPath (Join-Path $data 'take-over.txt') -ErrorAction SilentlyContinue)".Trim() -split ' ' |
        Where-Object { $_ -match '^\d+$' })
if ($size.Count -eq 3 -and (Test-Path -LiteralPath $takeOver)) { & $takeOver $size[0] $size[1] $size[2] }
$setMode = Join-Path $program 'setmode.ps1'
if (Test-Path -LiteralPath $setMode) { "setmode: $((& $setMode) -join '; ')" }
