# Sent by the host through the agent at a start, for virtio-win's serial driver (vioser). The port that
# the host's commands and copies come in on is on a virtio serial controller, and Windows has no driver
# of its own for one. The host asks in one of two ways:
#   with nothing set first, whether the controller has the driver;
#   with $driverFiles (name = base64) set first, to put it in, beside virtio-win's licence.
# The controller is there already, so pnputil puts the driver on it at once and Windows needs no restart.
# The agent looks for its port every two seconds and takes it as soon as it is there.
$ErrorActionPreference = 'Stop'
$folder = 'C:\ProgramData\Guesthouse\virtio-drivers'
# Where the host puts the controller that has the agent's port, as Windows says it: bus 0, device 0x1d.
$agentPlace = 'PCIROOT(0)#PCI(1D00)'

function Get-Controller {
    # 1043 is the modern device and 1003 the transitional one.
    @(Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue |
            Where-Object { $_.InstanceId -like 'PCI\VEN_1AF4&DEV_1043&*' -or $_.InstanceId -like 'PCI\VEN_1AF4&DEV_1003&*' })
}

# On QEMU a plugin's ports are on a controller of their own, and that one says nothing about the agent's.
function Get-AgentController {
    $all = @(Get-Controller)
    if ($all.Count -lt 2) { return $all }
    $own = @($all | Where-Object {
            $places = Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName 'DEVPKEY_Device_LocationPaths' -ErrorAction SilentlyContinue
            @($places.Data) -contains $agentPlace
        })
    # In a VM that somebody else has made, any of them can be the agent's.
    if ($own.Count -gt 0) { $own } else { $all }
}

function Test-DriverOnController {
    # One whose driver was taken away says OK too, but with no service.
    -not (Get-AgentController | Where-Object { $_.Status -ne 'OK' -or -not $_.Service })
}

try {
    if (@(Get-Controller).Count -eq 0) {
        'no serial controller'
    } elseif (Test-DriverOnController) {
        'serial up'
    } elseif (Get-Variable -Name driverFiles -ErrorAction SilentlyContinue) {
        New-Item -ItemType Directory -Force -Path $folder | Out-Null
        foreach ($name in $driverFiles.Keys) {
            [IO.File]::WriteAllBytes((Join-Path $folder $name), [Convert]::FromBase64String($driverFiles[$name]))
        }
        $said = & pnputil.exe /add-driver (Join-Path $folder 'vioser.inf') /install 2>&1 | Out-String
        # By the controller and not by pnputil's exit code, which has several for a driver that is in.
        $isUp = $false
        foreach ($try in 1..30) {
            $isUp = Test-DriverOnController
            if ($isUp) { break }
            Start-Sleep -Seconds 1
        }
        if (-not $isUp) { throw "Windows did not put it on the controller: $said" }
        'serial up'
    } else {
        'needs the serial driver'
    }
} catch {
    "FAILED virtio serial: $($_.Exception.Message)"
}
