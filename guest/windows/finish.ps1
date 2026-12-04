# Sent by the host through the agent until it says finished. Setup logs in as defaultuser0 first and
# can restart, so the account only counts once it has a desktop of its own. The host puts its name in.
# The task runs for whoever signs in, as the users' group, S-1-5-32-545 in every language.
$user = '@USER@'
$ownsExplorer = '\\' + [regex]::Escape($user) + '$'
if (-not (Get-Process explorer -IncludeUserName -ea 0 | ? UserName -match $ownsExplorer)) { 'not logged in yet'; return }
$users = (New-Object System.Security.Principal.SecurityIdentifier 'S-1-5-32-545').Translate([System.Security.Principal.NTAccount]).Value
$action = New-ScheduledTaskAction -Execute conhost.exe -Argument '--headless powershell.exe -NoProfile -ExecutionPolicy Bypass -File "C:\Program Files\Guesthouse\setmode.ps1"'
$trigger = New-ScheduledTaskTrigger -AtLogOn
$principal = New-ScheduledTaskPrincipal -GroupId $users
Register-ScheduledTask -TaskName gpupv-setmode -Action $action -Trigger $trigger -Principal $principal -Force | Out-Null
'finished'
