# SPDX-License-Identifier: GPL-2.0-or-later
#
# What Guesthouse Tools' setup does in an x64 Windows guest once its files are in place, and what its
# uninstaller undoes. Run by the setup program (windows/setup built with its `tools` feature), elevated,
# hidden, from the install folder (C:\Program Files\Guesthouse Tools); never by hand except to repair:
#   powershell -ExecutionPolicy Bypass -File setup.ps1 install
#   powershell -ExecutionPolicy Bypass -File setup.ps1 uninstall
# The install folder holds, beside this script (payload.sh lays it out):
#   driver\sign-and-install.ps1, driver\vdd_settings.xml, driver\pkg\ with GuesthouseDisplay.dll and .inf,
#     and GuesthouseDisplay.cat when the release made and signed one
#   guesthouse-screen-helper.exe, nvapi64.dll: signed copies, which this does not start or place (below)
# install:   refuses a package with a private key in it. Then the display driver's own install script,
#            sign-and-install.ps1, as the hosts run it: with a catalog signed by a publisher Windows
#            already trusts the chain of, that publisher goes in Trusted Publishers and nothing else is
#            added; without one, the script signs the build on this machine as it always has. A publisher
#            this run added is written to publisher.txt, so the uninstall takes it out again.
# uninstall: removes the driver's device and its packages from Windows, the publisher this added, and
#            a screen helper task that runs the helper from here.
# The screen helper and the NVAPI wrapper are the host's to use: the Windows host starts the helper with
# a task of its own (windows/host/guest/display.ps1), and the NVAPI wrapper goes in System32 only on an
# NVIDIA card and only while the machine's switch for it is on (linux/app-core/src/actions/guest_files.rs).
# Exit code 0, or 3010 when it worked but Windows has to restart first, or 1 with the reason as the last
# line of setup.log.
param([Parameter(Mandatory)][ValidateSet('install', 'uninstall')][string]$Verb)
$ErrorActionPreference = 'Stop'
$app = $PSScriptRoot
$log = Join-Path $app 'setup.log'
$driver = Join-Path $app 'driver'
$installer = Join-Path $driver 'sign-and-install.ps1'
$package = Join-Path $driver 'pkg'
$catalogName = 'GuesthouseDisplay.cat'
$hardwareId = 'Root\GuesthouseDisplay'
$publisherFile = Join-Path $app 'publisher.txt'
$helperTask = 'Guesthouse screen helper'
$restartNeeded = 3010

# The setup program writes to the same file between this script's lines, so each line is written
# sharing the file and tried again if it's busy. A line that can't be written is lost: the log is
# never a reason to fail.
function Say([string]$line) {
    $bytes = [System.Text.Encoding]::UTF8.GetBytes("$(Get-Date -Format s) $line`r`n")
    for ($try = 0; $try -lt 20; $try++) {
        try {
            $file = [System.IO.File]::Open($log, [System.IO.FileMode]::Append, [System.IO.FileAccess]::Write, [System.IO.FileShare]::ReadWrite)
            try { $file.Write($bytes, 0, $bytes.Length) } finally { $file.Dispose() }
            return
        } catch { Start-Sleep -Milliseconds 50 }
    }
}

# Windows' error codes are 32 bits and most have the top bit set, which PowerShell reads as a
# negative number; the low 32 bits are what is said.
function Hex([long]$code) { '0x{0:x8}' -f ($code -band 4294967295) }

# The thumbprint of whoever signed the build's catalog, when Windows reads that signature as valid.
function Get-CatalogSigner {
    $file = Join-Path $package $catalogName
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { return $null }
    $signature = Get-AuthenticodeSignature -LiteralPath $file
    if ($signature.Status -ne 'Valid' -or -not $signature.SignerCertificate) { return $null }
    $signature.SignerCertificate.Thumbprint
}

# Our display devices, by the hardware ID the INF and sign-and-install.ps1 give them.
function Get-DisplayDevices {
    @(Get-PnpDevice -Class Display -ErrorAction SilentlyContinue | Where-Object {
            (Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName DEVPKEY_Device_HardwareIds -ErrorAction SilentlyContinue).Data -contains $hardwareId
        })
}

# Whether a task's action runs a program from this folder.
function Test-RunsFrom([string]$Folder, $Task) {
    $inside = $Folder.TrimEnd('\') + '\'
    foreach ($action in @($Task.Actions)) {
        if ("$($action.Execute)".Trim('"').StartsWith($inside, [StringComparison]::OrdinalIgnoreCase)) { return $true }
    }
    $false
}

# The names Windows published our driver under (oemN.inf), found by the catalog each names, which
# reads the same in every language (pnputil's own list does not).
function Get-PublishedInfs {
    $found = @()
    foreach ($file in Get-ChildItem -Path (Join-Path $env:windir 'INF') -Filter 'oem*.inf' -ErrorAction SilentlyContinue) {
        if (Select-String -LiteralPath $file.FullName -Pattern "^\s*CatalogFile\s*=\s*$([regex]::Escape($catalogName))\s*$" -Quiet) {
            $found += $file.Name
        }
    }
    return $found
}

function Install {
    if (Get-ChildItem -LiteralPath $app -Recurse -File | Where-Object { $_.Extension -in '.pfx', '.p12', '.pvk', '.key', '.snk' }) {
        throw 'The package has a private key in it, which no package may carry'
    }
    foreach ($needed in $installer, (Join-Path $driver 'vdd_settings.xml'), (Join-Path $package 'GuesthouseDisplay.dll'), (Join-Path $package 'GuesthouseDisplay.inf')) {
        if (-not (Test-Path -LiteralPath $needed -PathType Leaf)) { throw "$needed is not there" }
    }
    $signer = Get-CatalogSigner
    $trusted = $signer -and (Test-Path -LiteralPath "Cert:\LocalMachine\TrustedPublisher\$signer")
    if (-not $signer) { Say 'The build has no catalog signed for release: it is signed on this machine, as the hosts do it' }

    # Its own PowerShell, as the hosts run it: it reads its folder from its argument and says each step.
    # What it writes to its error stream is read as lines too, which Windows PowerShell would otherwise
    # turn into a stop here.
    $ErrorActionPreference = 'Continue'
    $said = @(& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $installer $driver 2>&1 | ForEach-Object { "$_" })
    $ErrorActionPreference = 'Stop'
    foreach ($line in $said) { if ($line.Trim()) { Say "  $($line.Trim())" } }
    $text = $said -join "`n"
    if ($signer -and -not $trusted -and $text -match 'no root added' -and (Test-Path -LiteralPath "Cert:\LocalMachine\TrustedPublisher\$signer")) {
        Set-Content -LiteralPath $publisherFile -Value $signer -Encoding ascii
        Say "The catalog's publisher ($signer) is trusted on this machine; no root was added and no key made"
    }
    if ($text -notmatch '(?m)^update True') {
        $last = @($said | Where-Object { $_ -match '^(update|create|hwid|register) ' } | Select-Object -Last 1)
        throw "Windows did not take the display driver ($(if ($last) { $last } else { 'no answer from sign-and-install.ps1' }))"
    }
    $device = Get-DisplayDevices | Select-Object -First 1
    if (-not $device -or $device.Status -ne 'OK') {
        $state = if ($device) { "$($device.Status), problem $([int]$device.ConfigManagerErrorCode)" } else { 'no device' }
        throw "Windows has the display driver, and its device is not working: $state"
    }
    Say 'Windows has the display driver, and its device is working'
    if ($text -match 'reboot True') {
        Say 'Windows has to restart before it uses the display driver'
        exit $restartNeeded
    }
}

function Uninstall {
    $task = Get-ScheduledTask -TaskName $helperTask -ErrorAction SilentlyContinue
    if ($task -and (Test-RunsFrom $app $task)) {
        Stop-ScheduledTask -InputObject $task -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -InputObject $task -Confirm:$false
        Say 'The screen helper''s task is removed'
    }
    $restart = $false
    foreach ($device in Get-DisplayDevices) {
        $said = (pnputil /remove-device $device.InstanceId) -join ' '
        $code = $LASTEXITCODE
        if ($code -ne 0 -and $code -ne $restartNeeded) {
            throw "Windows would not remove the display device with error $(Hex $code): $said"
        }
        if ($code -eq $restartNeeded) { $restart = $true }
        Say "The display device $($device.InstanceId) is removed"
    }
    foreach ($name in Get-PublishedInfs) {
        $said = (pnputil /delete-driver $name /uninstall /force) -join ' '
        $code = $LASTEXITCODE
        if ($code -ne 0 -and $code -ne $restartNeeded) {
            throw "Windows would not remove the display driver ($name) with error $(Hex $code): $said"
        }
        if ($code -eq $restartNeeded) { $restart = $true }
        Say "The display driver ($name) is out of Windows"
    }
    $added = "$(Get-Content -LiteralPath $publisherFile -TotalCount 1 -ErrorAction SilentlyContinue)".Trim()
    if ($added -match '^[0-9A-Fa-f]{40}$' -and (Test-Path -LiteralPath "Cert:\LocalMachine\TrustedPublisher\$added")) {
        Remove-Item -LiteralPath "Cert:\LocalMachine\TrustedPublisher\$added"
        Say "The publisher this trusted ($added) is no longer trusted"
    }
    if ($restart) { exit $restartNeeded }
}

try {
    Say "setup.ps1 $Verb"
    if ($Verb -eq 'install') { Install } else { Uninstall }
    exit 0
} catch {
    Say "FAILED: $($_.Exception.Message)"
    exit 1
}
