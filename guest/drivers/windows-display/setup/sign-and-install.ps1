# Installs a build of the driver. A build whose pkg carries GuesthouseDisplay.cat signed by a publisher Windows already trusts the
# chain of (a release, signed on the signing PC) is installed as it is: that publisher, and nothing else, goes in the machine's
# Trusted Publishers, so Windows installs it without asking; no root is added and no key made. Any other build is signed on this
# machine: the certificate is made here, trusted only here, and its private key is deleted before the install, so nothing can be
# signed with it afterwards. BUILDING.md says what that means for the machine.
# Usage, as an administrator: sign-and-install.ps1 FOLDER, which holds vdd_settings.xml, and pkg with GuesthouseDisplay.dll and
# GuesthouseDisplay.inf, and GuesthouseDisplay.cat when the build has a signed one.
param([Parameter(Mandatory)][string]$Folder)
$ErrorActionPreference = 'Continue'
$folder = $Folder
$package = "$folder\pkg"
$settingsFolder = 'C:\VirtualDisplayDriver'
$storeKey = 'HKLM:\SOFTWARE\Microsoft\SystemCertificates\TrustedPublisher\Certificates'
$hardwareId = 'Root\GuesthouseDisplay'
$subject = 'CN=Guesthouse display driver, this machine only'
# Windows puts the name in quotes in what it reads back, as it has a comma in it.
$ourCertificates = '*Guesthouse display driver, this machine only*'
$yearsValid = 10

"secure boot: $(Confirm-SecureBootUEFI)"

# Only the newest root is ever needed, and a run that died part way could have left a key behind, which
# must never stay. A driver already installed keeps working, as Windows checked it when it went in.
foreach ($store in 'Root', 'TrustedPublisher') {
    Get-ChildItem "Cert:\LocalMachine\$store" | Where-Object Subject -like $ourCertificates | Remove-Item
}
# -DeleteKey only exists once Remove-Item has a path it can see, so it can't come down a pipeline.
Get-ChildItem Cert:\LocalMachine\My | Where-Object Subject -like $ourCertificates |
    ForEach-Object { Remove-Item "Cert:\LocalMachine\My\$($_.Thumbprint)" -DeleteKey }

# The settings' folder is SYSTEM's and the administrators'. The driver's own account (LocalService) may change what is
# in it, and everyone may read it. A folder that someone else owns, or a link, goes and is made anew, so nothing in
# it is another account's; a folder SYSTEM or the administrators made keeps its files, which take its rules.
# Takes every link inside a folder away, one level at a time and never into a link.
function Remove-InnerLinks([string]$Path) {
    foreach ($child in @(Get-ChildItem -LiteralPath $Path -Force -ErrorAction SilentlyContinue)) {
        if ($child.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            if ($child.PSIsContainer) { & cmd.exe /c rmdir "$($child.FullName)" 2>$null | Out-Null }
            else { Remove-Item -LiteralPath $child.FullName -Force -ErrorAction SilentlyContinue }
        } elseif ($child.PSIsContainer) {
            Remove-InnerLinks $child.FullName
        }
    }
}

function Set-SettingsFolder([string]$Path, [string[]]$Owners = ('S-1-5-18', 'S-1-5-32-544')) {
    # A program's complaint on its error stream is not a stop here.
    $ErrorActionPreference = 'Continue'
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if ($item) {
        $owner = $null
        try { $owner = (Get-Acl -LiteralPath $Path).GetOwner([System.Security.Principal.SecurityIdentifier]).Value } catch { }
        $link = [bool]($item.Attributes -band [IO.FileAttributes]::ReparsePoint)
        if ($link -or $Owners -notcontains $owner) {
            # rmdir takes a link away without going into it.
            & cmd.exe /c rmdir /s /q "$Path" 2>$null
            if (Test-Path -LiteralPath $Path) { throw "$Path can't be replaced" }
        }
    }
    New-Item -ItemType Directory -Force $Path | Out-Null
    Remove-InnerLinks $Path
    & icacls.exe $Path /reset /Q | Out-Null
    & icacls.exe $Path /setowner '*S-1-5-32-544' /Q 2>$null | Out-Null
    & icacls.exe $Path /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-19:(OI)(CI)M' '*S-1-5-32-545:(OI)(CI)RX' /Q | Out-Null
    & icacls.exe "$Path\*" /reset /T /Q 2>$null | Out-Null
}

# Whether a catalog's signature is a release's: Windows trusts its chain already, without a root of ours; its certificate is for
# signing code; and it did not sign itself, as the one this script makes on a machine does.
function Test-ReleaseSigner([string]$Status, $Signer) {
    if ($Status -ne 'Valid' -or -not $Signer -or $Signer.Subject -eq $Signer.Issuer) { return $false }
    foreach ($extension in $Signer.Extensions) {
        if ($extension -is [Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]) {
            return @($extension.EnhancedKeyUsages | ForEach-Object Value) -contains '1.3.6.1.5.5.7.3.3'
        }
    }
    $false
}

Set-SettingsFolder $settingsFolder
Copy-Item "$folder\vdd_settings.xml" $settingsFolder -Force

# A catalog that came with the build, signed by a publisher whose chain Windows trusts already. One this machine made at an
# earlier run is not it: its certificate went from the stores above, and it signed itself.
$catalogFile = "$package\GuesthouseDisplay.cat"
$publisher = $null
if (Test-Path -LiteralPath $catalogFile) {
    $signature = Get-AuthenticodeSignature -LiteralPath $catalogFile
    $signer = $signature.SignerCertificate
    if (Test-ReleaseSigner "$($signature.Status)" $signer) {
        $publisher = $signer
    } else {
        "catalog in the build not used: $($signature.Status), $(if ($signer) { $signer.Subject } else { 'no signer' })"
    }
}

if ($publisher) {
    "catalog signed by: $($publisher.Subject), $($publisher.Thumbprint)"
    if (-not (Test-Path $storeKey)) { New-Item -Path $storeKey -Force | Out-Null }
    $public = New-Object Security.Cryptography.X509Certificates.X509Certificate2 (, $publisher.Export('Cert'))
    $store = New-Object Security.Cryptography.X509Certificates.X509Store 'TrustedPublisher', 'LocalMachine'
    $store.Open('ReadWrite')
    $store.Add($public)
    $store.Close()
    "in TrustedPublisher: $(Test-Path "Cert:\LocalMachine\TrustedPublisher\$($publisher.Thumbprint)")"
    "no root added, no key made"
    # A package this machine signed at an earlier install stays in Windows' store under the same version, and Windows then
    # says the release's is already there and keeps the old one. So those go first: every package of ours whose catalog,
    # as Windows holds it, isn't signed by this publisher.
    $catalogs = "$env:SystemRoot\System32\CatRoot\{F750E6C3-38EE-11D1-85E5-00C04FC295EE}"
    Get-ChildItem "$env:SystemRoot\INF" -Filter 'oem*.inf' -ErrorAction SilentlyContinue |
        Where-Object { Select-String -LiteralPath $_.FullName -Pattern '^\s*CatalogFile\s*=\s*GuesthouseDisplay\.cat\s*$' -Quiet } |
        ForEach-Object {
            $held = Get-AuthenticodeSignature -LiteralPath "$catalogs\$($_.BaseName).cat" -ErrorAction SilentlyContinue
            if (-not $held -or -not $held.SignerCertificate -or $held.SignerCertificate.Thumbprint -ne $publisher.Thumbprint) {
                "package $($_.Name) isn't the publisher's, taken out: $((pnputil /delete-driver $_.Name /force 2>&1 | Select-Object -Last 1))"
            }
        }
} else {
    # The catalog names every file in the folder, so it's made outside and moved in.
    $catalog = "$folder\GuesthouseDisplay.cat"
    Remove-Item "$package\GuesthouseDisplay.cat", $catalog -ErrorAction SilentlyContinue
    New-FileCatalog -Path $package -CatalogFilePath $catalog -CatalogVersion 2.0 | Out-Null
    Move-Item $catalog "$package\GuesthouseDisplay.cat" -Force

    $certificate = New-SelfSignedCertificate -Type CodeSigningCert -Subject $subject -CertStoreLocation Cert:\LocalMachine\My `
        -KeyExportPolicy NonExportable -NotAfter (Get-Date).AddYears($yearsValid)
    "certificate: $($certificate.Thumbprint)"
    $public = New-Object Security.Cryptography.X509Certificates.X509Certificate2 (, $certificate.Export('Cert'))

    if (-not (Test-Path $storeKey)) { New-Item -Path $storeKey -Force | Out-Null }
    foreach ($name in 'Root', 'TrustedPublisher') {
        $store = New-Object Security.Cryptography.X509Certificates.X509Store $name, 'LocalMachine'
        $store.Open('ReadWrite')
        $store.Add($public)
        $store.Close()
    }
    "in Root: $(Test-Path "Cert:\LocalMachine\Root\$($certificate.Thumbprint)")"
    "in TrustedPublisher: $(Test-Path "Cert:\LocalMachine\TrustedPublisher\$($certificate.Thumbprint)")"

    $signed = Set-AuthenticodeSignature -FilePath "$package\GuesthouseDisplay.cat" -Certificate $certificate -HashAlgorithm SHA256
    "signing: $($signed.Status) $($signed.StatusMessage)"
    Remove-Item "Cert:\LocalMachine\My\$($certificate.Thumbprint)" -DeleteKey
    "private key still there: $(Test-Path "Cert:\LocalMachine\My\$($certificate.Thumbprint)")"
}

$source = @'
using System; using System.Runtime.InteropServices;
public class Dev {
  [StructLayout(LayoutKind.Sequential)] public struct SP { public int cbSize; public Guid ClassGuid; public int DevInst; public IntPtr Reserved; }
  [DllImport("setupapi.dll", SetLastError=true)] public static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid g, IntPtr h);
  [DllImport("setupapi.dll", SetLastError=true, CharSet=CharSet.Unicode)] public static extern bool SetupDiCreateDeviceInfoW(IntPtr s, string name, ref Guid g, string desc, IntPtr h, int flags, ref SP d);
  [DllImport("setupapi.dll", SetLastError=true, CharSet=CharSet.Unicode)] public static extern bool SetupDiSetDeviceRegistryPropertyW(IntPtr s, ref SP d, int prop, byte[] b, int n);
  [DllImport("setupapi.dll", SetLastError=true)] public static extern bool SetupDiCallClassInstaller(int f, IntPtr s, ref SP d);
  [DllImport("newdev.dll", SetLastError=true, CharSet=CharSet.Unicode)] public static extern bool UpdateDriverForPlugAndPlayDevicesW(IntPtr h, string id, string inf, int flags, out bool reboot);
  public static string Make(string id, string inf) {
    Guid g = new Guid("4d36e968-e325-11ce-bfc1-08002be10318");
    IntPtr s = SetupDiCreateDeviceInfoList(ref g, IntPtr.Zero);
    SP d = new SP(); d.cbSize = Marshal.SizeOf(d);
    if (!SetupDiCreateDeviceInfoW(s, "Display", ref g, null, IntPtr.Zero, 1, ref d)) return "create " + Marshal.GetLastWin32Error();
    byte[] b = System.Text.Encoding.Unicode.GetBytes(id + "\0\0");
    if (!SetupDiSetDeviceRegistryPropertyW(s, ref d, 1, b, b.Length)) return "hwid " + Marshal.GetLastWin32Error();
    if (!SetupDiCallClassInstaller(0x19, s, ref d)) return "register " + Marshal.GetLastWin32Error();
    return Update(id, inf);
  }
  public static string Update(string id, string inf) {
    bool r; bool ok = UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero, id, inf, 1, out r);
    return "update " + ok + " error " + Marshal.GetLastWin32Error() + " reboot " + r;
  }
}
'@
Add-Type $source
pnputil /add-driver "$package\GuesthouseDisplay.inf" 2>&1 | Select-Object -Last 4
# A second device would be a second monitor, so a newer build goes onto the one that's here.
$ours = Get-PnpDevice -Class Display -ea 0 | Where-Object {
    (Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName DEVPKEY_Device_HardwareIds -ea 0).Data -contains $hardwareId
}
if ($ours) {
    [Dev]::Update($hardwareId, "$package\GuesthouseDisplay.inf")
} else {
    [Dev]::Make($hardwareId, "$package\GuesthouseDisplay.inf")
}
Start-Sleep 6
Get-PnpDevice -Class Display | ForEach-Object { "$($_.Status) $($_.Problem) $($_.FriendlyName) $($_.InstanceId)" }
