# Sent by the host through the agent at a start, for virtio-win's network driver (NetKVM), which a
# Windows machine needs before its network card moves from the e1000e to virtio. Windows has no driver
# of its own for a virtio card. The host asks in one of three ways:
#   with nothing set first, whether the driver is in Windows' driver store already;
#   with $driverFiles (name = base64) set first, to put it there, beside virtio-win's licence;
#   with $checkCard set first, on the first start on the virtio card, whether it has an address.
# The driver is only added to the store: there is no virtio card yet, and Windows puts the driver on
# the card by itself when it finds it at the next boot.
$ErrorActionPreference = 'Stop'
$folder = 'C:\ProgramData\Guesthouse\virtio-drivers'

function Test-DriverStaged {
    # pnputil names each driver by its original INF in every language.
    [bool](& pnputil.exe /enum-drivers | Select-String -SimpleMatch 'netkvm.inf')
}

function Get-CardAddress {
    $card = Get-NetAdapter -ErrorAction SilentlyContinue | Where-Object { $_.DriverFileName -eq 'netkvm.sys' }
    if (-not $card) { return 'no virtio card' }
    $card = $card | Select-Object -First 1
    if ($card.Status -ne 'Up') { return "the virtio card is $($card.Status)" }
    $address = Get-NetIPAddress -InterfaceIndex $card.ifIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress -notlike '169.254.*' } | Select-Object -First 1
    if (-not $address) { return 'the virtio card has no IPv4 address' }
    "virtio up $($address.IPAddress)"
}

try {
    if (Get-Variable -Name checkCard -ErrorAction SilentlyContinue) {
        # DHCP takes a few seconds after the desktop is up.
        $said = ''
        foreach ($try in 1..30) {
            $said = Get-CardAddress
            if ($said -like 'virtio up *') { break }
            Start-Sleep -Seconds 1
        }
        $said
    } elseif (Get-Variable -Name driverFiles -ErrorAction SilentlyContinue) {
        New-Item -ItemType Directory -Force -Path $folder | Out-Null
        foreach ($name in $driverFiles.Keys) {
            [IO.File]::WriteAllBytes((Join-Path $folder $name), [Convert]::FromBase64String($driverFiles[$name]))
        }
        $said = & pnputil.exe /add-driver (Join-Path $folder 'netkvm.inf') 2>&1 | Out-String
        if (-not (Test-DriverStaged)) { throw "pnputil did not add it: $said" }
        'staged'
    } elseif (Test-DriverStaged) {
        'staged'
    } else {
        'needs the network driver'
    }
} catch {
    "FAILED virtio net: $($_.Exception.Message)"
}
