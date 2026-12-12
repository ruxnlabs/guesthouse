# Says what a finished install is missing. The host puts first $expected, how many driver files it
# sent, and $store_folder, the host driver store folder they went to, and the account's name in.
$user = '@USER@'
$missing = @()
# What setup.ps1 wrote of Guesthouse Tools' setup, which installs the agent and the rest: a setup that
# failed is said first, as what else is missing follows from it.
$tools = "$(Get-Content -LiteralPath 'C:\ProgramData\Guesthouse\tools-setup.txt' -TotalCount 1 -ea 0)".Trim()
if (-not $tools) { $missing += "Guesthouse Tools' setup: setup.ps1 said nothing of it" }
elseif ($tools.StartsWith('FAILED: ')) { $missing += $tools.Substring(8) }
$store = Join-Path 'C:\Windows\System32\HostDriverStore\FileRepository' $store_folder
$count = @(Get-ChildItem $store -Recurse -File -ea 0).Count
if ($count -ne $expected) { $missing += "driver files: $count of $expected" }
if (-not (bcdedit /enum '{current}' | Select-String 'highestmode\s+Yes')) { $missing += 'highestmode' }
$names = Get-ChildItem 'HKLM:\SYSTEM\CurrentControlSet\Control\Video' -ea 0 |
    ForEach-Object { (Get-ItemProperty (Join-Path $_.PSPath '0000') -ea 0).DriverDesc }
if (-not ($names -match 'RDPUDD Chained DD|Guesthouse Display')) { $missing += 'the display name Vulkan needs' }
# The agent's service, or the task setup gives the agent when the service couldn't be made, which a
# start then hands over.
if ((Get-Service -Name 'GuesthouseAgent' -ea 0).StartType -ne 'Automatic' -and -not (Get-ScheduledTask gpupv-agent -ea 0)) {
    $missing += "the agent's service"
}
# The helper Windows starts in each session at sign-in, which also sets the basic display's mode at
# the console.
$helper = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run' -Name GuesthouseSession -ea 0).GuesthouseSession
if ($helper -notmatch '^"([^"]+)"$' -or -not (Test-Path -LiteralPath $Matches[1])) { $missing += 'the session helper' }
# The group is found by its number, as its name is in Windows' own language: Administratoren,
# Administratorzy. A failed lookup says why, so a report has the cause in it.
$administrators = 'S-1-5-32-544'
try {
    $account = Get-LocalUser -Name $user -ErrorAction Stop
    $members = @(Get-LocalGroupMember -SID $administrators -ErrorAction Stop)
    if (-not ($members | Where-Object { $_.SID -eq $account.SID })) { $missing += "$user as an administrator" }
} catch {
    $missing += "$user as an administrator ($($_.Exception.Message))"
}
foreach ($path in 'C:\ProgramData\Guesthouse\cap', 'C:\Program Files\Guesthouse\setmode.ps1', 'C:\Program Files\Guesthouse\console.ps1') {
    if (-not (Test-Path $path)) { $missing += $path }
}
if ($missing) { $missing -join ', ' } else { 'all there' }
