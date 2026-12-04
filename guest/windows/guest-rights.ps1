# Sent by the host through the agent at every start, and run by setup.ps1 from the disc as Windows
# sets itself up, so a guest made before this has it from its next start. SYSTEM runs what is in
# Guesthouse's folders, its programs in Program Files and what they keep in ProgramData, and in
# C:\gpupv on a guest from before those, so only SYSTEM and administrators may change anything
# there. Everyone may read them, but the token, which is for SYSTEM and administrators alone: a helper's start lets the account it runs
# as read the token too. A script in the user's session writes only to a file made for it, given to
# whoever signs in here, or to the account at the console by the host as it runs the script. The
# tasks that run at each sign-in run for whoever signs in, not only for the account the install made.
# The host puts logon-secret.ps1 before this, whose step takes the sign-in password out of the registry.

# Whoever signs in at the screen or over Remote Desktop: INTERACTIVE, the same in every language.
$interactive = 'S-1-5-4'

# SYSTEM is S-1-5-18, the administrators' group S-1-5-32-544 and the users' group S-1-5-32-545, the
# same in every language.
function Get-Sid([string]$Sid) { New-Object System.Security.Principal.SecurityIdentifier $Sid }

function Get-Rule($Who, [string]$Rights, [string]$Inherit = 'None') {
    New-Object System.Security.AccessControl.FileSystemAccessRule $Who, $Rights, $Inherit, 'None', 'Allow'
}

function Test-Link($Item) { [bool]($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) }

# Takes away the link itself, never what it leads to.
function Remove-Link($Item) {
    if ($Item.PSIsContainer) { [IO.Directory]::Delete($Item.FullName) } else { [IO.File]::Delete($Item.FullName) }
}

# The folder's own rules, which everything in it takes: SYSTEM and administrators may do anything,
# users may read and run. Nothing above it counts any more. The owner is the administrators' group in
# a guest, and a test's own account in a test.
function Set-FolderRules([string]$Folder, $Owner) {
    $all = 'ContainerInherit, ObjectInherit'
    $rules = Get-Acl -LiteralPath $Folder
    $rules.SetOwner($Owner)
    $rules.SetAccessRuleProtection($true, $false)
    foreach ($rule in @($rules.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]))) {
        [void]$rules.RemoveAccessRuleSpecific($rule)
    }
    $rules.AddAccessRule((Get-Rule (Get-Sid 'S-1-5-18') 'FullControl' $all))
    $rules.AddAccessRule((Get-Rule (Get-Sid 'S-1-5-32-544') 'FullControl' $all))
    $rules.AddAccessRule((Get-Rule $Owner 'FullControl' $all))
    $rules.AddAccessRule((Get-Rule (Get-Sid 'S-1-5-32-545') 'ReadAndExecute' $all))
    Set-Acl -LiteralPath $Folder -AclObject $rules
}

# Whether an item inside has only what the folder gives it, and an owner that can't give more.
function Test-Inherits($Rules, $Owner) {
    $ownedBy = $Rules.GetOwner([System.Security.Principal.SecurityIdentifier])
    $own = @($Rules.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]))
    -not $Rules.AreAccessRulesProtected -and $own.Count -eq 0 -and
        ($ownedBy -eq $Owner -or $ownedBy.Value -eq 'S-1-5-18')
}

# Everything inside, one level at a time and into no link: a link is taken away, as is a second
# name for a file, and anything else gets only what the folder gives it, with the folder's owner.
# With -LinksOnly it only takes links and second names away, which goes first: Windows carries the
# folder's new rules down to what is in it, and so to a file outside through a second name. The
# files it is told to leave keep their own rules, which were never the folder's: the token's, and
# the copy a move writes before it renames it into place.
function Repair-Inside([string]$Folder, $Owner, [switch]$LinksOnly, [string]$Leave) {
    foreach ($item in @(Get-ChildItem -LiteralPath $Folder -Force)) {
        if (Test-Link $item) {
            Remove-Link $item
            "took away the link $($item.FullName)"
            continue
        }
        if (-not $item.PSIsContainer -and $item.LinkType -eq 'HardLink') {
            [IO.File]::Delete($item.FullName)
            "took away the second name $($item.FullName)"
            continue
        }
        if ($LinksOnly) {
            if ($item.PSIsContainer) { Repair-Inside $item.FullName $Owner -LinksOnly }
            continue
        }
        if ($Leave -and $item.FullName.StartsWith($Leave, [StringComparison]::OrdinalIgnoreCase)) { continue }
        try {
            $rules = Get-Acl -LiteralPath $item.FullName
            if (-not (Test-Inherits $rules $Owner)) {
                $rules.SetOwner($Owner)
                foreach ($rule in @($rules.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]))) {
                    [void]$rules.RemoveAccessRuleSpecific($rule)
                }
                $rules.SetAccessRuleProtection($false, $true)
                Set-Acl -LiteralPath $item.FullName -AclObject $rules
            }
        } catch {
            if ($item.PSIsContainer) {
                "the rules of $($item.FullName) could not be changed: $($_.Exception.Message)"
                continue
            }
            # A file whose rules can't be put right goes: SYSTEM and administrators may delete in here.
            [IO.File]::Delete($item.FullName)
            "took away $($item.FullName), whose rules could not be changed"
            continue
        }
        if ($item.PSIsContainer) { Repair-Inside $item.FullName $Owner }
    }
}

# The token: SYSTEM and administrators alone, until a helper's start adds the account it runs as.
function Set-TokenRules([string]$File, $Owner) {
    if (-not (Test-Path -LiteralPath $File -PathType Leaf)) { return }
    $rules = Get-Acl -LiteralPath $File
    $rules.SetOwner($Owner)
    $rules.SetAccessRuleProtection($true, $false)
    foreach ($rule in @($rules.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]))) {
        [void]$rules.RemoveAccessRuleSpecific($rule)
    }
    $rules.AddAccessRule((Get-Rule (Get-Sid 'S-1-5-18') 'FullControl'))
    $rules.AddAccessRule((Get-Rule (Get-Sid 'S-1-5-32-544') 'FullControl'))
    $rules.AddAccessRule((Get-Rule $Owner 'FullControl'))
    Set-Acl -LiteralPath $File -AclObject $rules
}

# The guest's folder as SYSTEM keeps it.
function Set-GuestFolder([string]$Folder, [string]$Owner = 'S-1-5-32-544') {
    $ownerSid = Get-Sid $Owner
    $found = Get-Item -LiteralPath $Folder -Force -ErrorAction SilentlyContinue
    if ($found -and (Test-Link $found)) {
        Remove-Link $found
        "took away the link $Folder"
    }
    New-Item -ItemType Directory -Force -Path $Folder | Out-Null
    Repair-Inside $Folder $ownerSid -LinksOnly
    Set-FolderRules $Folder $ownerSid
    $token = Join-Path $Folder 'token.txt'
    Repair-Inside $Folder $ownerSid -Leave $token
    Set-TokenRules $token $ownerSid
}

# A file a script in the user's session writes to, which SYSTEM makes, and which only the SID's
# accounts may also read and write. They can't take the file away or make another in its place.
function Grant-SessionFile([string]$File, [string]$Sid) {
    if (-not (Test-Path -LiteralPath $File -PathType Leaf)) { [IO.File]::WriteAllText($File, '') }
    $rules = Get-Acl -LiteralPath $File
    $rules.AddAccessRule((Get-Rule (Get-Sid $Sid) 'Read, Write'))
    Set-Acl -LiteralPath $File -AclObject $rules
}

# A task the guest runs at each sign-in, made to run for one account, runs for whoever signs in from
# now on: the account the install made may be gone, or someone else may sign in. Only who it runs for
# changes. Its actions stay as they are, as something in the guest may have wrapped them.
function Set-LogonTaskForEveryone([string]$Name) {
    $task = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $task) { return }
    $logon = 'MSFT_TaskLogonTrigger'
    $logons = @($task.Triggers | Where-Object { $_.CimClass.CimClassName -eq $logon })
    if (-not $logons) { return }
    if ($task.Principal.GroupId -and -not ($logons | Where-Object { $_.UserId })) { return }
    $users = (Get-Sid 'S-1-5-32-545').Translate([System.Security.Principal.NTAccount]).Value
    $others = @($task.Triggers | Where-Object { $_.CimClass.CimClassName -ne $logon })
    $task.Triggers = $others + @(New-ScheduledTaskTrigger -AtLogOn -ErrorAction Stop)
    $task.Principal = New-ScheduledTaskPrincipal -GroupId $users -ErrorAction Stop
    # The task itself goes back, as Set-ScheduledTask -Principal keeps the account beside the group,
    # which Windows refuses. A failed change says so here, and not that the task was moved.
    Set-ScheduledTask -InputObject $task -ErrorAction Stop | Out-Null
    "$Name runs for whoever signs in"
}

# Windows' copy of the answer file it was set up with, which has the account's password in it. It is
# only needed until setup has finished.
function Remove-AnswerFile([string]$File, [string]$SetupKey) {
    $setup = Get-ItemProperty -LiteralPath $SetupKey -ErrorAction SilentlyContinue
    if (-not $setup -or $setup.SystemSetupInProgress -ne 0 -or $setup.OOBEInProgress -ne 0) { return }
    if (Test-Path -LiteralPath $File -PathType Leaf) {
        Remove-Item -LiteralPath $File -Force
        "took away $File"
    }
}

$program = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'
# Until a start has moved what was in it. Not made again here once it's gone.
$old = 'C:\gpupv'
foreach ($folder in @($program, $data) + @($old | Where-Object { Test-Path -LiteralPath $_ })) {
    try { Set-GuestFolder $folder; "${folder}: SYSTEM and administrators only" } catch { "${folder}: $($_.Exception.Message)" }
}
try {
    New-Item -ItemType Directory -Force -Path (Join-Path $data 'cap') | Out-Null
    Grant-SessionFile (Join-Path $data 'cap\setmode.txt') $interactive
} catch { "setmode.txt: $($_.Exception.Message)" }
try { Grant-SessionFile (Join-Path $data 'cap\display.log') $interactive } catch { "display.log: $($_.Exception.Message)" }
foreach ($name in 'gpupv-setmode', 'guesthouse-display') {
    try { Set-LogonTaskForEveryone $name } catch { "${name}: $($_.Exception.Message)" }
}
try { Remove-AnswerFile 'C:\Windows\Panther\unattend.xml' 'HKLM:\SYSTEM\Setup' } catch { "answer file: $($_.Exception.Message)" }
try { "sign-in password: $(Move-LeftPassword 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon')" } catch { "sign-in password: $($_.Exception.Message)" }
