# Sent by the host through the agent at every start, for virtio-win's serial driver (vioser), which
# the agent's own port needs. With no $driverFiles set above it, it says whether the guest has a
# serial device with no driver. With $driverFiles, each of the driver's files by name in Base64, it
# keeps them in C:\ProgramData\Guesthouse\serial-driver, beside virtio-win's licence, and puts the driver in Windows
# with pnputil, which also gives it to the device. Setup does the same from the install disc. Nothing
# here goes by a name that changes with Windows' language. The agent runs this in its own loop's
# scope, so no name here may be one of the agent's.
# virtio's serial device as QEMU offers it on PCI Express, and on a plain PCI bus.
$serialDeviceIds = 'PCI\VEN_1AF4&DEV_1043*', 'PCI\VEN_1AF4&DEV_1003*'
$serialDevices = @(Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object {
        $instance = $_.InstanceId
        @($serialDeviceIds | Where-Object { $instance -like $_ }).Count -gt 0
    })
if ($serialDevices.Count -eq 0) {
    'no serial device'
} elseif (@($serialDevices | Where-Object { $_.Status -eq 'OK' -and $_.Service }).Count -gt 0) {
    # Only with a driver's service: one whose driver pnputil took away says OK with none at all.
    'serial driver in'
} elseif (-not $driverFiles) {
    'needs the serial driver'
} else {
    $serialFolder = 'C:\ProgramData\Guesthouse\serial-driver'
    try {
        New-Item -ItemType Directory -Force $serialFolder | Out-Null
        # Setup copied them from the disc, which leaves them read-only, so each is written beside its
        # place and moved over it, as guest-tools.ps1 does.
        foreach ($name in $driverFiles.Keys) {
            $serialFile = Join-Path $serialFolder $name
            [IO.File]::WriteAllBytes("$serialFile.new", [Convert]::FromBase64String($driverFiles[$name]))
            Move-Item -LiteralPath "$serialFile.new" -Destination $serialFile -Force -ErrorAction Stop
        }
        $pnputilSaid = & pnputil.exe /add-driver (Join-Path $serialFolder 'vioser.inf') /install 2>&1 | Out-String
        # 3010 is in, with a restart asked for that the port doesn't need.
        if ($LASTEXITCODE -in 0, 3010) {
            'serial driver installed'
        } else {
            "FAILED: pnputil stopped with $LASTEXITCODE. $($pnputilSaid.Trim())"
        }
    } catch {
        "FAILED: $_"
    }
}
