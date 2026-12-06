# Sent by the host through the agent until it says finished. Setup logs in as defaultuser0 first and
# can restart, so the account only counts once it has a desktop of its own. The host puts its name in.
# The helper in each session, which Windows starts at sign-in, setup put in already.
$user = '@USER@'
$ownsExplorer = '\\' + [regex]::Escape($user) + '$'
if (-not (Get-Process explorer -IncludeUserName -ea 0 | ? UserName -match $ownsExplorer)) { 'not logged in yet'; return }
'finished'
