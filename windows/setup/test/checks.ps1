# What walk.ps1 doesn't see, all with --dry-run (nothing on the PC is changed):
#   powershell -ExecutionPolicy Bypass -File checks.ps1 -Exe ...\guesthouse-setup-0.1.0.exe -Payload target\installer\payload [-Out FOLDER]
# 1. a silent install: exit 0, and every file of the payload arrived in the dry run's install
#    folder with its size and SHA-256, beside uninstall.exe and setup.log, and nothing else;
# 2. a silent install that fails (--fail-at setup): exit 1, the reason in the log;
# 3. the uninstaller in that folder, silent: its elevated part hands over to a copy of itself out
#    of the folder, waits, ends with 0, and the folder is gone (its own file, held while it
#    waits, moved out);
# 4. the uninstaller again, with its pages: the starter ends at once, the pages remove the folder,
#    and the copy they ran from is deleted after it;
# 5. the pages' DLLs: self-contained GPUI exe with zero Microsoft.UI* / WindowsAppRuntime /
#    WindowsApps / SystemApps DLLs loaded.
# The checks are "ok" or "FAIL" lines in OUT\checks.log.
param([Parameter(Mandatory)][string]$Exe, [Parameter(Mandatory)][string]$Payload, [string]$Out = "$env:TEMP\guesthouse-setup-shots")
$here = $PSScriptRoot
New-Item -ItemType Directory -Force $Out | Out-Null
$script:UiLog = "$Out\checks.log"
Remove-Item $script:UiLog -ErrorAction SilentlyContinue
. "$here\ui.ps1"
$dry = Join-Path $env:TEMP 'guesthouse-setup-dry-run\Guesthouse'

function Run([string]$exe, [string]$arguments, [int]$seconds = 120) {
  $p = Start-Process -PassThru $exe -ArgumentList $arguments
  $null = $p.Handle
  if (-not $p.WaitForExit($seconds * 1000)) { Ui-Say "still running after $seconds s: $exe $arguments"; return -1 }
  $p.ExitCode
}

# 1. Silent install, every file checked against the payload.
$log = "$Out\checks-silent-install.log"; Remove-Item $log -ErrorAction SilentlyContinue
$code = Run $Exe "--silent --dry-run --log `"$log`""
Check ($code -eq 0) "silent dry-run install ends with 0 ($code)"
$want = Get-ChildItem -Recurse -File $Payload | ForEach-Object { $_.FullName.Substring($Payload.TrimEnd('\').Length + 1) }
$bad = 0
foreach ($rel in $want) {
  $a = Join-Path $Payload $rel; $b = Join-Path $dry $rel
  if (-not (Test-Path $b)) { Ui-Say "missing: $rel"; $bad++; continue }
  if ((Get-Item $a).Length -ne (Get-Item $b).Length -or (Get-FileHash $a).Hash -ne (Get-FileHash $b).Hash) { Ui-Say "differs: $rel"; $bad++ }
}
Check ($bad -eq 0) "all $($want.Count) payload files arrived with their sizes and SHA-256 ($bad wrong)"
$extra = Get-ChildItem -Recurse -File $dry | ForEach-Object { $_.FullName.Substring($dry.Length + 1) } | Where-Object { $want -notcontains $_ }
Check ((@($extra) -join ',') -eq 'setup.log,uninstall.exe') "beside them only setup.log and uninstall.exe ($(@($extra) -join ', '))"
Check ([bool](Select-String -Path $log -SimpleMatch "each checked" -Quiet)) "the installer checked each file it wrote"
Check (-not (Select-String -Path $log -Pattern "would start " -Quiet)) "a silent install opens nothing"
$would = @(Select-String -Path $log -SimpleMatch "  would ").Count
Check ($would -ge 10) "what would be done is logged ($would lines)"
Ui-Say "the would lines:"; Select-String -Path $log -SimpleMatch "  would " | ForEach-Object { Ui-Say ("   " + $_.Line.Substring($_.Line.IndexOf('would'))) }

# 2. Silent install that fails.
$log = "$Out\checks-silent-fails.log"; Remove-Item $log -ErrorAction SilentlyContinue
$code = Run $Exe "--silent --dry-run --fail-at setup --log `"$log`""
Check ($code -eq 1) "silent dry-run install failing at setup ends with 1 ($code)"
Check ([bool](Select-String -Path $log -SimpleMatch "FAILED: a failure made with --fail-at setup" -Quiet)) "the reason is in the log"

# 3. The uninstaller from the install folder, silent.
$code = Run $Exe "--silent --dry-run --log `"$Out\checks-reinstall.log`""
$log = "$Out\checks-silent-uninstall.log"; Remove-Item $log -ErrorAction SilentlyContinue
$code = Run (Join-Path $dry 'uninstall.exe') "--uninstall --silent --dry-run --log `"$log`""
Check ($code -eq 0) "the silent uninstaller ends with 0 ($code)"
Check ([bool](Select-String -Path $log -SimpleMatch "(from the install folder)" -Quiet)) "it knew it ran from the install folder"
$second = Select-String -Path $log -Pattern "hands over to its copy (.+)$" | Select-Object -First 1
Check ($second -and -not $second.Matches[0].Groups[1].Value.StartsWith($dry, [StringComparison]::OrdinalIgnoreCase)) "the rest ran from a copy outside it ($(if ($second) { $second.Matches[0].Groups[1].Value }))"
Check (-not (Test-Path $dry)) "the install folder is gone"
Select-String -Path $log -Pattern "deleted when Windows restarts|Deleted" | ForEach-Object { Ui-Say ("   " + $_.Line) }

# 4. The uninstaller with its pages.
$code = Run $Exe "--silent --dry-run --log `"$Out\checks-reinstall.log`""
$log = "$Out\checks-uninstall-pages.log"; Remove-Item $log -ErrorAction SilentlyContinue
$p = Start-Process -PassThru (Join-Path $dry 'uninstall.exe') -ArgumentList "--uninstall --dry-run --theme dark --log `"$log`""
$null = $p.Handle
$script:UiPid = Ui-Pid
Check ($p.WaitForExit(10000) -and $p.ExitCode -eq 0) "the uninstaller's starter ended at once, with 0, while the pages are open"
Ui-Invoke "Remove"
$null = Ui-Wait "Guesthouse is removed" 60
Ui-Invoke "Close"
Start-Sleep 8
Check (-not (Test-Path $dry)) "the install folder is gone"
$copy = Select-String -Path $log -Pattern "hands over to its copy (.+)$" | Select-Object -First 1
if ($copy) {
  $copyDir = Split-Path $copy.Matches[0].Groups[1].Value
  Check (-not (Test-Path $copyDir)) "the copy it ran from ($copyDir) was deleted after it ended"
}

# 5. Self-contained GPUI pages (no WinUI / Windows App Runtime DLLs).
$log = "$Out\checks-runtime.log"; Remove-Item $log -ErrorAction SilentlyContinue
$p = Start-Process -PassThru $Exe -ArgumentList "--dry-run --log `"$log`""
$script:UiPid = Ui-Pid
$null = Ui-Wait "Install"
$own = Split-Path (Get-Process -Id $script:UiPid).Path
$modules = Ui-Modules
$winui = $modules | Where-Object { $_.ModuleName -match '^(Microsoft\.UI|Microsoft\.WindowsAppRuntime|WinUI)' -or $_.FileName -match '\\(WindowsApps|SystemApps)\\' }
Ui-Say "the pages ($script:UiPid) run from $own with $($modules.Count) loaded modules"
Check ($winui.Count -eq 0) "no WinUI / WindowsApps / SystemApps DLLs loaded ($($winui.Count))"
Check ((Get-ChildItem $own -Filter *.dll).Count -eq 0) "no bundled runtime DLLs needed beside the pages exe"
Ui-Invoke "Cancel"
$null = $p.WaitForExit(15000)
# Tidy up the dry run's folders.
Get-ChildItem $env:TEMP -Directory -Filter 'guesthouse-setup-*' | Where-Object { $_.FullName -ne (Resolve-Path $Out).Path } | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
Ui-Say "checks done"
