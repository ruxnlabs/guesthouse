# Runs as SYSTEM at the end of Windows setup. It installs the agent, stops the machine going to sleep,
# and puts the driver where the guest looks for it. finish.ps1 does the part that needs the account.
$ErrorActionPreference = 'Continue'
$program = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'
New-Item -ItemType Directory -Force $program, $data, (Join-Path $data 'cap') | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'token.txt') (Join-Path $data 'token.txt') -Force
Copy-Item (Join-Path $PSScriptRoot 'setmode.ps1') (Join-Path $program 'setmode.ps1') -Force
# Only SYSTEM and administrators may change what is in Guesthouse's folders, as SYSTEM runs it. The
# host sends the same script at every start, after the sign-in step it uses.
. (Join-Path $PSScriptRoot 'logon-secret.ps1')
& (Join-Path $PSScriptRoot 'guest-rights.ps1')
New-NetFirewallRule -DisplayName 'gpupv-agent' -Direction Inbound -Protocol TCP -LocalPort 8765 -RemoteAddress 10.0.2.2 -Action Allow | Out-Null
# The agent, the service that runs it, the helper in each session and the uninstaller, as a start
# sends them. A guest whose
# service could not be made runs the agent from a task at each boot, as before, and a start hands it
# over to the service once it can.
$files = @{}
foreach ($name in 'agent.ps1', 'agent-service.cs', 'session-broker.cs', 'session-pipes.cs', 'session-windows.cs', 'serial-controller.cs',
    'session-helper.cs', 'session.ps1', 'helper-link.ps1', 'helper-proof.cs', 'console.ps1', 'handover.ps1', 'uninstall.ps1') {
    $files[$name] = [IO.File]::ReadAllBytes((Join-Path $PSScriptRoot $name))
}
$tools = & (Join-Path $PSScriptRoot 'guest-tools.ps1')
$tools | Out-File (Join-Path $data 'guest-tools.log')
if (-not (Get-Service -Name 'GuesthouseAgent' -ErrorAction SilentlyContinue)) {
    $agent = Join-Path $program 'agent.ps1'
    if (-not (Test-Path -LiteralPath $agent)) { Copy-Item (Join-Path $PSScriptRoot 'agent.ps1') $agent -Force }
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument ('-NoProfile -ExecutionPolicy Bypass -File "{0}"' -f $agent)
    $trigger = New-ScheduledTaskTrigger -AtStartup
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0
    Register-ScheduledTask -TaskName 'gpupv-agent' -Action $action -Trigger $trigger -User 'SYSTEM' -RunLevel Highest -Settings $settings -Force | Out-Null
}
powercfg /change standby-timeout-ac 0
powercfg /change monitor-timeout-ac 0
powercfg /hibernate off
# The largest firmware mode wins with this, and the app picks that with the VGA memory size.
bcdedit /set '{current}' highestmode on
# Windows looks here for the driver's user-mode half, under the name the daemon gives it. The disc
# has one maker's driver, in a folder named for the maker.
$stores = @{ nvidia = 'nv_dispi.inf_amd64_gpupv'; amd = 'amdxc.inf_amd64_gpupv'; intel = 'iigd_dch.inf_amd64_gpupv' }
foreach ($maker in $stores.Keys) {
    $from = Join-Path $PSScriptRoot $maker
    if (-not (Test-Path $from)) { continue }
    $store = Join-Path 'C:\Windows\System32\HostDriverStore\FileRepository' $stores[$maker]
    New-Item -ItemType Directory -Force $store | Out-Null
    robocopy $from $store /E /NP /NFL /NDL /NJH /NJS
    # The loaders and runtime the driver's INF would put in the system folders, which the app lists.
    $list = Join-Path $store 'system-files.txt'
    $placer = Join-Path $PSScriptRoot 'nv-files.ps1'
    if ($maker -eq 'intel' -and (Test-Path $list) -and (Test-Path $placer)) {
        & $placer $list -StoreFolder $stores[$maker] | Out-File (Join-Path $data 'system-files.log')
    }
}
# A machine on an Intel card asks Intel's Direct3D 12 driver to load its classic module, so that what
# a test run shows doesn't depend on the driver's own choice. 2 is the value said to do that, and
# nothing here has confirmed it.
if (Test-Path (Join-Path $PSScriptRoot 'intel')) {
    $intelKey = 'HKLM:\SOFTWARE\INTEL\IGFX\D3D12'
    New-Item -Path $intelKey -Force | Out-Null
    New-ItemProperty -Path $intelKey -Name 'EnableTrinity' -PropertyType DWord -Value 2 -Force | Out-Null
}
# Remote Desktop and SSH, as the machine was made. The host puts each script on the disc with the
# machine's choice above it, and leaves out the script for one nobody chose.
foreach ($name in 'remote-desktop.ps1', 'ssh.ps1') {
    $script = Join-Path $PSScriptRoot $name
    if (Test-Path $script) { & $script | Out-File -Append (Join-Path $data 'remote-access.log') }
}
# virtio-win's serial driver, for the agent's own port, when the disc has it. A start sends it to a
# guest that has none, as serial-driver.ps1 does there.
$serialDriver = Join-Path $PSScriptRoot 'windows-serial-driver'
if (Test-Path (Join-Path $serialDriver 'vioser.inf')) {
    $serialFolder = Join-Path $data 'serial-driver'
    New-Item -ItemType Directory -Force $serialFolder | Out-Null
    Copy-Item (Join-Path $serialDriver '*') $serialFolder -Force
    pnputil.exe /add-driver (Join-Path $serialFolder 'vioser.inf') /install | Out-File (Join-Path $data 'serial-driver.log')
}
if (Get-ScheduledTask -TaskName 'gpupv-agent' -ErrorAction SilentlyContinue) {
    Start-ScheduledTask -TaskName 'gpupv-agent'
} else {
    Start-Service -Name 'GuesthouseAgent'
}
'setup done' | Out-File (Join-Path $data 'setup.log')
