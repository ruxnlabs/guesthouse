//! The distributions' own signed files, checked with the keys the catalog pins, and a key made for these tests
//! with `gpg` for the Ed25519 forms: each in every shape it comes in, and each refused once a byte changes.

use guesthouse_update_check::openpgp::{Refusal, Verifier, verify, verify_clearsigned, verify_detached};

macro_rules! key {
    ($name:literal) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog/src/", $name))
    };
}
macro_rules! data {
    ($name:literal) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name))
    };
}

const DEBIAN_KEY: &[u8] = key!("debian_cd_signing_key.bin");
const DEBIAN_FINGERPRINT: &str = "df9b9c49eaa9298432589d76da87e80d6294be9b";
const DEBIAN_SUMS: &[u8] = data!("debian-SHA256SUMS");
const DEBIAN_SIGNATURE: &[u8] = data!("debian-SHA256SUMS.sign");

const FEDORA_KEY: &[u8] = key!("fedora_45_signing_key.bin");
const FEDORA_FINGERPRINT: &str = "4f50a6114cd5c6976a7f1179655a4b02f577861e";
const FEDORA_CHECKSUM: &[u8] = data!("fedora-45-CHECKSUM");

const ARCH_KEY: &[u8] = key!("arch_release_signing_key.bin");
const ARCH_FINGERPRINT: &str = "3e80ca1a8b89f69cba57d98a76a5ef9054449a5c";
const ARCH_SIGNATURE: &[u8] = data!("archlinux-x86_64.iso.sig");

/// A legacy EdDSA key made with `gpg --quick-gen-key ... ed25519`, and what it signed.
const TEST_KEY: &[u8] = data!("test_ed25519_key.bin");
const TEST_FINGERPRINT: &str = "616cc2d06397549facf7d3b90a34ec597761b831";
const TEST_MESSAGE: &[u8] = data!("eddsa-message.txt");
/// `gpg --digest-algo SHA512 --detach-sign`: binary, a document's bytes, SHA-512.
const TEST_BINARY: &[u8] = data!("eddsa-message.sig");
/// `gpg --digest-algo SHA256 --armor --detach-sign`: armored, a document's bytes, SHA-256.
const TEST_ARMORED: &[u8] = data!("eddsa-message.asc");
/// `gpg --digest-algo SHA512 --textmode --detach-sign`: binary, text, SHA-512.
const TEST_TEXT: &[u8] = data!("eddsa-message-text.sig");
/// `gpg --digest-algo SHA512 --clearsign`.
const TEST_CLEARSIGNED: &[u8] = data!("eddsa-message-clear.asc");

fn changed(bytes: &[u8], at: usize) -> Vec<u8> {
    let mut out = bytes.to_vec();
    out[at] ^= 1;
    out
}

#[test]
fn debian_s_list_checks_out_with_its_cd_signing_key() {
    assert_eq!(verify_detached(DEBIAN_KEY, DEBIAN_FINGERPRINT, DEBIAN_SUMS, DEBIAN_SIGNATURE), Ok(()));
    // An RSA signature of a document's bytes, armored, which the older check takes too.
    assert_eq!(verify(DEBIAN_KEY, DEBIAN_FINGERPRINT, DEBIAN_SUMS, DEBIAN_SIGNATURE), Ok(()));
}

#[test]
fn a_changed_debian_list_or_another_key_is_refused() {
    let list = changed(DEBIAN_SUMS, 10);
    assert_eq!(
        verify_detached(DEBIAN_KEY, DEBIAN_FINGERPRINT, &list, DEBIAN_SIGNATURE),
        Err(Refusal::Mismatch)
    );
    let other = verify_detached(FEDORA_KEY, FEDORA_FINGERPRINT, DEBIAN_SUMS, DEBIAN_SIGNATURE);
    assert_eq!(other, Err(Refusal::Mismatch));
    let unpinned = verify_detached(DEBIAN_KEY, FEDORA_FINGERPRINT, DEBIAN_SUMS, DEBIAN_SIGNATURE);
    assert_eq!(unpinned, Err(Refusal::Key));
    // ring checks RSA only over the whole message, so the check in pieces refuses an RSA key.
    assert!(matches!(Verifier::new(DEBIAN_KEY, DEBIAN_FINGERPRINT, DEBIAN_SIGNATURE), Err(Refusal::Key)));
}

#[test]
fn fedora_s_clearsigned_checksums_check_out_and_come_back_as_signed() {
    let text = verify_clearsigned(FEDORA_KEY, FEDORA_FINGERPRINT, FEDORA_CHECKSUM).unwrap();
    assert!(text.starts_with("# Fedora-Server-dvd-x86_64-45-1.4.iso: 4100390912 bytes\n"));
    assert!(text.contains(
        "SHA256 (Fedora-Server-netinst-x86_64-45-1.4.iso) = \
         a1e916f139a05955b943cf183b020780cca9c399b02b8f5ec4354c9e5c1dff1a"
    ));
    assert!(!text.contains("PGP"));
    // The file's own CR LF line endings sign the same text.
    let crlf = String::from_utf8(FEDORA_CHECKSUM.to_vec()).unwrap().replace('\n', "\r\n");
    assert_eq!(verify_clearsigned(FEDORA_KEY, FEDORA_FINGERPRINT, crlf.as_bytes()), Ok(text));
}

#[test]
fn a_changed_fedora_checksum_or_another_key_is_refused() {
    let at = FEDORA_CHECKSUM.windows(4).position(|four| four == b"fcc0").unwrap();
    let digest = changed(FEDORA_CHECKSUM, at);
    assert_eq!(verify_clearsigned(FEDORA_KEY, FEDORA_FINGERPRINT, &digest), Err(Refusal::Mismatch));
    assert_eq!(verify_clearsigned(DEBIAN_KEY, DEBIAN_FINGERPRINT, FEDORA_CHECKSUM), Err(Refusal::Mismatch));
    // Text added above the frame, or a frame cut short, isn't a clearsigned message.
    let prefixed = [b"SHA256 (evil.iso) = 00\n", FEDORA_CHECKSUM].concat();
    assert_eq!(verify_clearsigned(FEDORA_KEY, FEDORA_FINGERPRINT, &prefixed), Err(Refusal::Signature));
    let cut = &FEDORA_CHECKSUM[..FEDORA_CHECKSUM.len() / 2];
    assert_eq!(verify_clearsigned(FEDORA_KEY, FEDORA_FINGERPRINT, cut), Err(Refusal::Signature));
    // A Hash header that doesn't name the signature's hash.
    let header = String::from_utf8(FEDORA_CHECKSUM.to_vec()).unwrap().replace("Hash: SHA256", "Hash: SHA512");
    let header = verify_clearsigned(FEDORA_KEY, FEDORA_FINGERPRINT, header.as_bytes());
    assert_eq!(header, Err(Refusal::Signature));
}

#[test]
fn eddsa_signatures_check_out_binary_armored_and_over_text() {
    for signature in [TEST_BINARY, TEST_ARMORED, TEST_TEXT] {
        assert_eq!(verify_detached(TEST_KEY, TEST_FINGERPRINT, TEST_MESSAGE, signature), Ok(()));
    }
    // A signature of text holds whatever the line endings; one of bytes doesn't.
    let crlf = String::from_utf8(TEST_MESSAGE.to_vec()).unwrap().replace('\n', "\r\n");
    assert_eq!(verify_detached(TEST_KEY, TEST_FINGERPRINT, crlf.as_bytes(), TEST_TEXT), Ok(()));
    let bytes = verify_detached(TEST_KEY, TEST_FINGERPRINT, crlf.as_bytes(), TEST_BINARY);
    assert_eq!(bytes, Err(Refusal::Mismatch));
    // The older check takes only RSA keys.
    assert_eq!(verify(TEST_KEY, TEST_FINGERPRINT, TEST_MESSAGE, TEST_ARMORED), Err(Refusal::Key));
}

#[test]
fn a_changed_file_or_signature_is_refused_for_eddsa() {
    let message = changed(TEST_MESSAGE, 3);
    for signature in [TEST_BINARY, TEST_ARMORED, TEST_TEXT] {
        assert_eq!(verify_detached(TEST_KEY, TEST_FINGERPRINT, &message, signature), Err(Refusal::Mismatch));
    }
    let signature = changed(TEST_BINARY, TEST_BINARY.len() - 5);
    assert_eq!(verify_detached(TEST_KEY, TEST_FINGERPRINT, TEST_MESSAGE, &signature), Err(Refusal::Mismatch));
    let signature = verify_detached(TEST_KEY, TEST_FINGERPRINT, TEST_MESSAGE, &TEST_BINARY[..60]);
    assert_eq!(signature, Err(Refusal::Signature));
    let other = verify_detached(ARCH_KEY, ARCH_FINGERPRINT, TEST_MESSAGE, TEST_BINARY);
    assert_eq!(other, Err(Refusal::Mismatch));
}

#[test]
fn an_eddsa_clearsigned_message_comes_back_unescaped_and_trimmed() {
    let text = verify_clearsigned(TEST_KEY, TEST_FINGERPRINT, TEST_CLEARSIGNED).unwrap();
    let expected = "SHA256 (example.iso) = 0123456789abcdef\n\
                    - a line that starts with a dash\n\
                    \ttrailing tab and spaces\n\
                    last line\n";
    assert_eq!(text, expected);
    let at = TEST_CLEARSIGNED.windows(4).position(|four| four == b"last").unwrap();
    let message = changed(TEST_CLEARSIGNED, at);
    assert_eq!(verify_clearsigned(TEST_KEY, TEST_FINGERPRINT, &message), Err(Refusal::Mismatch));
    // Trailing spaces aren't signed, so adding one changes nothing; a dash line left unescaped is refused.
    let spaced = String::from_utf8(TEST_CLEARSIGNED.to_vec()).unwrap().replace("last line", "last line  ");
    assert_eq!(verify_clearsigned(TEST_KEY, TEST_FINGERPRINT, spaced.as_bytes()), Ok(expected.to_string()));
    let unescaped =
        String::from_utf8(TEST_CLEARSIGNED.to_vec()).unwrap().replace("\n- - a line", "\n-- a line");
    let unescaped = verify_clearsigned(TEST_KEY, TEST_FINGERPRINT, unescaped.as_bytes());
    assert_eq!(unescaped, Err(Refusal::Signature));
}

fn in_pieces(signature: &[u8], data: &[u8], size: usize) -> Result<(), Refusal> {
    let mut verifier = Verifier::new(TEST_KEY, TEST_FINGERPRINT, signature)?;
    data.chunks(size).for_each(|piece| verifier.update(piece));
    verifier.finish()
}

#[test]
fn eddsa_signatures_check_out_over_a_file_given_in_pieces() {
    let crlf = String::from_utf8(TEST_MESSAGE.to_vec()).unwrap().replace('\n', "\r\n");
    for size in [1, 2, 7, 1000] {
        assert_eq!(in_pieces(TEST_BINARY, TEST_MESSAGE, size), Ok(()));
        assert_eq!(in_pieces(TEST_ARMORED, TEST_MESSAGE, size), Ok(()));
        assert_eq!(in_pieces(TEST_TEXT, TEST_MESSAGE, size), Ok(()));
        // A CR LF split between two pieces stays one line ending.
        assert_eq!(in_pieces(TEST_TEXT, crlf.as_bytes(), size), Ok(()));
        assert_eq!(in_pieces(TEST_BINARY, &changed(TEST_MESSAGE, 50), size), Err(Refusal::Mismatch));
    }
    assert_eq!(in_pieces(TEST_BINARY, &TEST_MESSAGE[1..], 7), Err(Refusal::Mismatch));
}

#[test]
fn arch_s_image_signature_reads_as_eddsa_by_its_release_key() {
    // The image itself is too large to keep here; the signature is taken, and other bytes are refused.
    let mut verifier = Verifier::new(ARCH_KEY, ARCH_FINGERPRINT, ARCH_SIGNATURE).unwrap();
    verifier.update(b"not the image");
    assert_eq!(verifier.finish(), Err(Refusal::Mismatch));
    assert!(matches!(Verifier::new(ARCH_KEY, &"0".repeat(40), ARCH_SIGNATURE), Err(Refusal::Key)));
}

/// Arch's image, checked whole in pieces: run with the image's path in `GUESTHOUSE_ARCH_ISO` and `--ignored`.
#[test]
#[ignore = "needs the 1.4 GB image downloaded"]
fn arch_s_image_checks_out_in_pieces() {
    use std::io::Read;
    let path = std::env::var("GUESTHOUSE_ARCH_ISO").expect("GUESTHOUSE_ARCH_ISO");
    let mut file = std::fs::File::open(path).unwrap();
    let mut verifier = Verifier::new(ARCH_KEY, ARCH_FINGERPRINT, ARCH_SIGNATURE).unwrap();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        verifier.update(&buffer[..read]);
    }
    assert_eq!(verifier.finish(), Ok(()));
}
