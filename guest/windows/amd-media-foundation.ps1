# Sent by the host through the agent once the desktop is up, with $payload set above it: base64
# UTF-8 JSON of the Media Foundation transforms and COM classes the driver's INF lists for this card,
# prepared on the host. A value already in the registry with the same kind and data stays untouched,
# so a second start writes nothing. The HardwareMFT switch is Windows' own, so a value of it set
# otherwise stays as set. Nothing is ever removed.
$switchKey = '^Software\\(Wow6432Node\\)?Microsoft\\Windows Media Foundation\\HardwareMFT$'
$clock = [Diagnostics.Stopwatch]::StartNew()
$data = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($payload)) | ConvertFrom-Json

function Same-Bytes($a, $b) {
    if ($null -eq $a -or $null -eq $b -or $a.Length -ne $b.Length) { return $false }
    for ($i = 0; $i -lt $a.Length; $i++) { if ($a[$i] -ne $b[$i]) { return $false } }
    $true
}

function Find-Entry($entry) {
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($entry.key)
    if (-not $key) { return 'none' }
    try {
        if ($entry.kind -eq 'KeyOnly') { return 'same' }
        $has = $key.GetValue($entry.name, $null, 'DoNotExpandEnvironmentNames')
        if ($null -eq $has) { return 'none' }
        if ($key.GetValueKind($entry.name).ToString() -ne $entry.kind) { return 'other' }
        $same = switch ($entry.kind) {
            'Binary' { Same-Bytes ([byte[]]$has) ([Convert]::FromBase64String($entry.value)) }
            'DWord' { [int32]$has -eq [int32]$entry.value }
            default { [string]$has -eq [string]$entry.value }
        }
        if ($same) { 'same' } else { 'other' }
    } finally {
        $key.Close()
    }
}

function Write-Entry($entry) {
    $key = [Microsoft.Win32.Registry]::LocalMachine.CreateSubKey($entry.key)
    try {
        switch ($entry.kind) {
            'KeyOnly' { }
            'Binary' { $key.SetValue($entry.name, [Convert]::FromBase64String($entry.value), 'Binary') }
            'DWord' { $key.SetValue($entry.name, [int32]$entry.value, 'DWord') }
            default { $key.SetValue($entry.name, [string]$entry.value, $entry.kind) }
        }
    } finally {
        $key.Close()
    }
}

$written = 0
$failed = 0
$left = 0
foreach ($entry in $data.entries) {
    try {
        $has = Find-Entry $entry
        if ($has -eq 'same') { continue }
        if ($has -eq 'other' -and $entry.key -match $switchKey) {
            $left++
            "left HKLM\$($entry.key) $($entry.name) as it is set, which isn't as the INF writes it"
            continue
        }
        Write-Entry $entry
        $written++
    } catch {
        $failed++
        "FAILED HKLM\$($entry.key) $($entry.name): $($_.Exception.Message)"
    }
}
$all = "$($data.entries.Count) values of $($data.transforms) transforms"
if (-not ($written -or $failed -or $left)) { "kept $all in $($clock.ElapsedMilliseconds) ms" }
else {
    $said = "registered $written of $all, failed $failed"
    if ($left) { $said += ", left $left of the switch's as set" }
    "$said, in $($clock.ElapsedMilliseconds) ms"
}
