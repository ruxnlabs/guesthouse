# SPDX-License-Identifier: MIT
# Run in the clone beside d3d11vdec.exe, the samples and the reference hashes.
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot

function Test-Pictures {
    param([string]$Codec, [string]$Stream, [int]$Width, [int]$Height,
          [int]$Count, [string[]]$Switches = @())
    $expected = @(Get-Content -LiteralPath "$Stream.hashes")
    if ($expected.Count -lt $Count) { throw "Too few reference pictures in $Stream.hashes" }
    $seen = @{}
    & .\d3d11vdec.exe @Switches $Codec $Stream $Width $Height $Count | ForEach-Object {
        Write-Host $_
        if ($_ -match '^(\d+) picture=(\d+) slice=\d+ fnv1a=([0-9a-f]{16}) ') {
            $processId = $Matches[1]
            $picture = [int]$Matches[2]
            if ($picture -ne [int]$seen[$processId] -or $Matches[3] -ne $expected[$picture]) {
                throw "Unexpected picture $picture in process $processId"
            }
            $seen[$processId] = $picture + 1
        }
    }
    if ($LASTEXITCODE) { throw "d3d11vdec failed with $LASTEXITCODE" }
    $processes = if ($Switches -contains '--two') { 2 } else { 1 }
    if ($seen.Count -ne $processes) { throw "Expected $processes decoders" }
    foreach ($n in $seen.Values) {
        if ($n -ne $Count) { throw "Received $n of $Count pictures" }
    }
}

Test-Pictures vp9 vp9_720p60.vp9 1280 720 120
Test-Pictures vp9 vp9_720p60.vp9 1280 720 30 -Switches @('--two')
& .\d3d11vdec.exe --exit vp9 vp9_720p60.vp9 1280 720
if ($LASTEXITCODE -ne 77) { throw "Expected deliberate exit 77, got $LASTEXITCODE" }
Test-Pictures vp9 vp9_720p60.vp9 1280 720 10 -Switches @('--submit1')
if (Test-Path -LiteralPath av1_4k60.av1) {
    Test-Pictures av1 av1_4k60.av1 3840 2160 360
    Test-Pictures av1 av1_4k60.av1 3840 2160 10 -Switches @('--submit1')
}
Write-Host 'All requested pictures matched.'
