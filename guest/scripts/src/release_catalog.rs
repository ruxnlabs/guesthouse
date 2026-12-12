//! Guesthouse Tools' setup (guest/windows-tools/setup.ps1) and the display driver's install script it runs:
//! `Test-ReleaseSigner` in sign-and-install.ps1, which decides whether a build's catalog is installed as it
//! is, with only its publisher trusted, or the build is signed on the machine as before; and
//! `Test-RunsFrom` in setup.ps1, which decides whether the screen helper's task is its to remove.
//! Certificates are made in memory, so no certificate store or account's rights are involved.

use crate::{Scratch, functions_from, quote, run, shell};
use std::path::{Path, PathBuf};

fn install_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../drivers/windows-display/setup/sign-and-install.ps1")
}

fn tools_script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../windows-tools").join(name)
}

/// A root, and a certificate it issued, in memory, as a CA's chain stands to a publisher's.
const MAKE: &str = r#"
function New-Test([string]$Name, $Uses, $Issuer) {
    $key = [System.Security.Cryptography.RSA]::Create(2048)
    $request = New-Object System.Security.Cryptography.X509Certificates.CertificateRequest "CN=$Name", $key, ([System.Security.Cryptography.HashAlgorithmName]::SHA256), ([System.Security.Cryptography.RSASignaturePadding]::Pkcs1)
    if ($Uses) {
        $oids = New-Object System.Security.Cryptography.OidCollection
        foreach ($use in $Uses) { [void]$oids.Add((New-Object System.Security.Cryptography.Oid $use)) }
        $request.CertificateExtensions.Add((New-Object System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension $oids, $false))
    }
    $from = [DateTimeOffset]::UtcNow.AddDays(-1); $to = [DateTimeOffset]::UtcNow.AddDays(30)
    # One issued a moment after its issuer must not outlive it, which .NET refuses.
    if ($Issuer -and $to -gt [DateTimeOffset]$Issuer.NotAfter) { $to = [DateTimeOffset]$Issuer.NotAfter }
    if (-not $Issuer) {
        $request.CertificateExtensions.Add((New-Object System.Security.Cryptography.X509Certificates.X509BasicConstraintsExtension $true, $false, 0, $true))
        return $request.CreateSelfSigned($from, $to)
    }
    $serial = [byte[]](1..8)
    $request.Create($Issuer, $from, $to, $serial)
}
$codeSigning = '1.3.6.1.5.5.7.3.3'
$root = New-Test 'guesthouse test root only' $null $null
$publisher = New-Test 'guesthouse test publisher only' @($codeSigning) $root
"#;

fn release_signer(case: &str) -> String {
    let Some(shell) = shell() else { return String::new() };
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'\n{}{MAKE}\nTest-ReleaseSigner {case}",
            functions_from(&install_script(), &["Test-ReleaseSigner"])
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    said.last().to_owned()
}

/// A catalog Windows reads as valid, signed by a publisher a CA issued for signing code: the release's.
#[test]
fn a_publisher_a_ca_issued_is_a_release() {
    if shell().is_none() {
        return;
    }
    assert_eq!(release_signer("'Valid' $publisher"), "True");
}

/// The certificate the script makes on a machine signs itself, and a root: never taken as a release's,
/// even where Windows trusts it, as it does once an earlier run put it in Trusted Root.
#[test]
fn a_certificate_that_signed_itself_is_not() {
    if shell().is_none() {
        return;
    }
    assert_eq!(
        release_signer("'Valid' (New-Test 'guesthouse test self only' @($codeSigning) $null)"),
        "False"
    );
}

/// Nor a signature Windows does not read as valid, none at all, or one by a certificate for other uses.
#[test]
fn a_signature_windows_does_not_trust_is_not() {
    if shell().is_none() {
        return;
    }
    assert_eq!(release_signer("'UnknownError' $publisher"), "False");
    assert_eq!(release_signer("'NotSigned' $null"), "False");
    assert_eq!(
        release_signer("'Valid' (New-Test 'guesthouse test tls only' @('1.3.6.1.5.5.7.3.1') $root)"),
        "False"
    );
    assert_eq!(release_signer("'Valid' (New-Test 'guesthouse test no uses' $null $root)"), "False");
}

/// The screen helper's task is the setup's to remove only when it runs a program from the setup's folder:
/// the Windows host's own, from C:\Guesthouse\display, stays.
#[test]
fn only_a_task_that_runs_from_its_folder_is_its_own() {
    let Some(shell) = shell() else { return };
    let folder = r"C:\Program Files\Guesthouse";
    let task = |execute: &str| {
        format!("([pscustomobject]@{{ Actions = @([pscustomobject]@{{ Execute = '{execute}' }}) }})")
    };
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'\n{}\
             Test-RunsFrom '{folder}' {}\n\
             Test-RunsFrom '{folder}\\' {}\n\
             Test-RunsFrom '{folder}' {}\n\
             Test-RunsFrom '{folder}' {}",
            functions_from(&tools_script("setup.ps1"), &["Test-RunsFrom"]),
            task(r"C:\Program Files\Guesthouse\guesthouse-screen-helper.exe"),
            task(r#""C:\Program Files\Guesthouse\guesthouse-screen-helper.exe""#),
            task(r"C:\Guesthouse\display\guesthouse-screen-helper.exe"),
            task(r"C:\Program Files\Guesthouse Tools\guesthouse-screen-helper.exe"),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(said.lines(), ["True", "True", "False", "False"], "{said}");
}

/// Every script the setup carries parses, in the shell the guest runs it with.
#[test]
fn its_scripts_parse() {
    let Some(shell) = shell() else { return };
    let display = Path::new(env!("CARGO_MANIFEST_DIR")).join("../drivers/windows-display/setup");
    for script in [tools_script("setup.ps1"), install_script(), display.join("make-catalog.ps1")] {
        let command = format!(
            "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$errors); \
             if ($errors.Count -gt 0) {{ $errors | ForEach-Object {{ $_.Message }}; exit 1 }}; 'parsed'",
            quote(&script)
        );
        let said = run(shell, &command);
        assert_eq!(said.last(), "parsed", "{}: {said}", script.display());
    }
}

/// What guest-tools.ps1 answers when the agent's service is set up, or on its way through a hand-over,
/// is a setup that worked; a failure, or no answer, is not.
#[test]
fn the_setup_takes_the_guest_tools_answers_a_start_takes() {
    let Some(shell) = shell() else { return };
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'\n{}\
             foreach ($answer in 'tools installed; the session helper is new (agent 4)', 'tools current (agent 4)',
                 'agent updated (agent 4)', 'handing over (agent 4)', 'handover running (agent 4)',
                 'FAILED: no guesthouse-guest.exe to run the service with (agent 4)', '') {{ Test-ToolsAnswer $answer }}",
            functions_from(&tools_script("setup.ps1"), &["Test-ToolsAnswer"]),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(said.lines(), ["True", "True", "True", "True", "True", "False", "False"], "{said}");
}

/// The setup's run of sign-and-install.ps1, with Windows stood in: a build it installed and whose device
/// works is left alone; another one is installed, written down as installed, and given the take-over at
/// the default size where the host gave none; a restart Windows asks for is said.
#[test]
fn the_setup_installs_a_driver_build_once() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let driver = scratch.path("idd");
    std::fs::create_dir_all(driver.join("pkg")).unwrap();
    for name in ["GuesthouseDisplay.dll", "GuesthouseDisplay.inf"] {
        std::fs::write(driver.join("pkg").join(name), name).unwrap();
    }
    std::fs::write(driver.join("vdd_settings.xml"), "settings").unwrap();
    std::fs::write(
        driver.join("sign-and-install.ps1"),
        "param($Folder)\n'Added driver packages:  1'\n'update True error 0 reboot True'\n",
    )
    .unwrap();
    std::fs::write(
        driver.join("install-take-over.ps1"),
        "param([int]$Width, [int]$Height, [int]$Hz)\n\"the take-over runs at ${Width}x$Height $Hz Hz\"\n",
    )
    .unwrap();
    let pd = scratch.path("pd");
    std::fs::create_dir_all(pd.join("Guesthouse")).unwrap();
    let install = |device: &str| {
        run(
            shell,
            &format!(
                "$ErrorActionPreference = 'Stop'\n{}\
                 $env:ProgramData = {pd}
                 $driver = {driver}
                 $installer = Join-Path $driver 'sign-and-install.ps1'
                 $takeOver = Join-Path $driver 'install-take-over.ps1'
                 $package = Join-Path $driver 'pkg'
                 $buildFiles = 'GuesthouseDisplay.dll', 'GuesthouseDisplay.inf'
                 $installedFile = Join-Path $driver 'installed.txt'
                 $publisherFile = Join-Path $driver 'publisher.txt'
                 $takeOverSize = 1920, 1080, 60
                 function Say([string]$Line) {{ \"said: $Line\" | Out-Host }}
                 function Get-CatalogSigner {{ $null }}
                 $global:device = '{device}'
                 function Get-DisplayDevices {{ [pscustomobject]@{{ Status = $global:device }} }}
                 function powershell.exe {{ $global:device = 'OK'; & $args[4] $args[5] }}
                 \"restart $(Install-Driver)\"",
                functions_from(&tools_script("setup.ps1"), &["Install-Driver", "Get-DriverBuild"]),
                pd = quote(&pd),
                driver = quote(&driver),
            ),
        )
    };
    let said = install("OK");
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(said.last(), "restart True", "{said}");
    assert!(
        said.stdout.contains("said: Windows has the display driver, and its device is working"),
        "{said}"
    );
    assert!(said.stdout.contains("said:   the take-over runs at 1920x1080 60 Hz"), "{said}");
    let build = std::fs::read_to_string(driver.join("installed.txt")).unwrap();
    assert!(build.trim().contains('-'), "{build}");
    let said = install("OK");
    assert_eq!(said.last(), "restart False", "{said}");
    assert!(said.stdout.contains("said: Windows has this display driver already"), "{said}");
    assert!(!said.stdout.contains("Added driver packages"), "{said}");
    // A device that stopped working gets the build again; a size the host gave stays.
    std::fs::write(pd.join("Guesthouse").join("take-over.txt"), "2560 1440 144").unwrap();
    let said = install("Error");
    assert_eq!(said.code, Some(0), "{said}");
    assert!(said.stdout.contains("Added driver packages"), "{said}");
    assert!(!said.stdout.contains("the take-over runs"), "{said}");
}

/// A build without the display driver, as a Linux PC's own build is, installs the guest tools and says
/// Windows stays on its basic display, without trying the driver; one with it tries it.
#[test]
fn a_setup_without_the_driver_installs_the_rest() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let app = scratch.path("Guesthouse");
    std::fs::create_dir_all(app.join("idd/pkg")).unwrap();
    let install = || {
        run(
            shell,
            &format!(
                "$ErrorActionPreference = 'Stop'\n{}\
                 $app = {app}
                 $package = Join-Path $app 'idd\\pkg'
                 $buildFiles = 'GuesthouseDisplay.dll', 'GuesthouseDisplay.inf'
                 $macsKey = Join-Path $app 'no such key'
                 function Say([string]$Line) {{ \"said: $Line\" | Out-Host }}
                 function Install-GuestTools {{ 'the guest tools' | Out-Host }}
                 function Install-Driver {{ 'the driver tried' | Out-Host; $false }}
                 Install",
                functions_from(&tools_script("setup.ps1"), &["Install", "Test-BuildHasDriver"]),
                app = quote(&app),
            ),
        )
    };
    let said = install();
    assert_eq!(said.code, Some(0), "{said}");
    assert!(said.stdout.contains("the guest tools"), "{said}");
    assert!(said.stdout.contains("no display driver, so Windows stays on its basic display"), "{said}");
    assert!(!said.stdout.contains("the driver tried"), "{said}");
    std::fs::write(app.join("idd/pkg/GuesthouseDisplay.dll"), "MZ").unwrap();
    let said = install();
    assert_eq!(said.code, Some(0), "{said}");
    assert!(said.stdout.contains("the driver tried"), "{said}");
}
