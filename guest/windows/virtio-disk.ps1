# Sent by the host through the agent at a start, for virtio-win's disk driver (viostor), which a Windows
# machine needs before its disk moves from NVMe to virtio. Windows can only boot from a disk whose driver
# is set to load at boot, and only installing it on a device does that, so the host starts Windows once
# with a small scratch virtio disk first. The host asks in one of three ways:
#   with nothing set first, how far Windows is: 'needs the disk driver', 'staged' (in the driver store,
#   on no device yet) or 'ready' (on a device and set to load at boot, with nothing holding it back);
#   with $driverFiles (name = base64) set first, to put it in the driver store, beside virtio-win's licence;
#   with $readyBoot set first, on the boot with the scratch disk, to wait for Windows to put the driver on
#   it and then clear what would keep it from loading at the next boot.
$ErrorActionPreference = 'Stop'
$folder = 'C:\ProgramData\Guesthouse\virtio-drivers'
$service = 'HKLM:\SYSTEM\CurrentControlSet\Services\viostor'

function Test-DriverStaged {
    # pnputil names each driver by its original INF in every language.
    [bool](& pnputil.exe /enum-drivers | Select-String -SimpleMatch 'viostor.inf')
}

function Test-DriverOnDevice {
    if (-not (Test-Path -LiteralPath $service)) { return $false }
    $start = (Get-ItemProperty -LiteralPath $service -Name Start -ErrorAction SilentlyContinue).Start
    $start -eq 0
}

try {
    if (Get-Variable -Name readyBoot -ErrorAction SilentlyContinue) {
        # Windows puts the staged driver on the scratch disk a few seconds after it finds it.
        foreach ($try in 1..60) {
            if (Test-DriverOnDevice) { break }
            Start-Sleep -Seconds 1
        }
        if (-not (Test-DriverOnDevice)) { throw 'Windows did not put viostor on the scratch disk' }
        # Windows keeps a boot driver of a controller that isn't there from loading, with this key, and
        # puts it back at every boot without the controller. The next boot has the disk on virtio.
        Remove-Item -LiteralPath "$service\StartOverride" -Recurse -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath "$service\StartOverride") { throw 'its StartOverride key is still there' }
        # Written to the disk now, so a Windows that has to be turned off instead of shutting down keeps it.
        $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Services\viostor', $true)
        $key.Flush()
        $key.Close()
        'ready'
    } elseif (Get-Variable -Name driverFiles -ErrorAction SilentlyContinue) {
        New-Item -ItemType Directory -Force -Path $folder | Out-Null
        foreach ($name in $driverFiles.Keys) {
            [IO.File]::WriteAllBytes((Join-Path $folder $name), [Convert]::FromBase64String($driverFiles[$name]))
        }
        $said = & pnputil.exe /add-driver (Join-Path $folder 'viostor.inf') 2>&1 | Out-String
        if (-not (Test-DriverStaged)) { throw "pnputil did not add it: $said" }
        'staged'
    } elseif (Test-DriverOnDevice) {
        'ready'
    } elseif (Test-DriverStaged) {
        'staged'
    } else {
        'needs the disk driver'
    }
} catch {
    "FAILED virtio disk: $($_.Exception.Message)"
}
