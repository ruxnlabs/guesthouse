//! Guesthouse Tools' setup (guest/windows-tools/setup.ps1) and the display driver's install script it runs:
//! `Test-ReleaseSigner` in sign-and-install.ps1, which decides whether a build's catalog is installed as it
//! is, with only its publisher trusted, or the build is signed on the machine as before; and
//! `Test-RunsFrom` in setup.ps1, which decides whether the screen helper's task is its to remove.
//! Certificates are made in memory, so no certificate store or account's rights are involved.

use crate::{functions_from, quote, run, shell};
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
    let folder = r"C:\Program Files\Guesthouse Tools";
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
            task(r"C:\Program Files\Guesthouse Tools\guesthouse-screen-helper.exe"),
            task(r#""C:\Program Files\Guesthouse Tools\guesthouse-screen-helper.exe""#),
            task(r"C:\Guesthouse\display\guesthouse-screen-helper.exe"),
            task(r"C:\Program Files\Guesthouse Tools Old\guesthouse-screen-helper.exe"),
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
