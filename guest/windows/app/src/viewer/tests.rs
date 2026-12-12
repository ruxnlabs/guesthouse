use super::*;
use std::net::TcpListener;
use std::thread;

#[test]
fn only_scripts_of_its_own_in_guesthouses_folder_are_done_here() {
    let file = |path: &str| format!("-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{path}\"");
    assert_eq!(builtin(&file(r"C:\Program Files\Guesthouse\clipboard.ps1")), Some("clipboard"));
    assert_eq!(
        builtin(&(file(r"C:\Program Files\Guesthouse\Window-Size.ps1") + " -Sta")),
        Some("window-size")
    );
    assert_eq!(builtin(r"-NoProfile -File C:\gpupv\x\Guesthouse\idle-input.ps1"), Some("idle-input"));
    assert_eq!(builtin(&file(r"C:\Program Files\Guesthouse\console.ps1")), None);
    assert_eq!(builtin(&file(r"C:\Users\me\clipboard.ps1")), None);
    assert_eq!(builtin(&file(r"C:\Program Files\Guesthouse\clipboard.txt")), None);
    assert_eq!(builtin("-NoProfile -Command clipboard.ps1"), None);
    assert_eq!(builtin(""), None);
}

/// The values from RFC 4231's second case.
#[test]
fn the_proof_is_hmac_sha256() {
    assert_eq!(
        proof("Jefe", "what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    let long = "k".repeat(100);
    assert_eq!(proof(&long, "x").len(), 64);
    assert!(proof_holds(
        "Jefe",
        "what do ya want for nothing?",
        &proof("Jefe", "what do ya want for nothing?")
    ));
    assert!(!proof_holds(
        "Jefe",
        "what do ya want for nothing",
        &proof("Jefe", "what do ya want for nothing?")
    ));
    assert!(!proof_holds("Jefe", "x", "short"));
}

const KEY: &str = "0123456789abcdef0123456789abcdef";
const NONCE: &str = "00112233445566778899aabbccddeeff";
const THEIRS: &str = "ffeeddccbbaa99887766554433221100";

/// A caller as helper-link.ps1's Connect-ViewerHelper is, on a helper's port: what the helper said
/// last, or None where the caller gave up.
fn call(port: u16, key: &str, ask: &str) -> Option<String> {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut link = Link::new(stream, Duration::from_secs(5));
    let theirs = link.read_line(64)?;
    link.send(&format!("{THEIRS} {}\n", proof(key, &format!("caller {theirs} {THEIRS}"))));
    let answer = link.read_line(64)?;
    if !proof_holds(key, &format!("helper {THEIRS} {theirs}"), &answer) {
        return None;
    }
    link.send(&format!("{ask}\n"));
    link.read_line(1024)
}

fn helper(once: impl FnOnce(&mut Link) + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut link = Link::new(stream, Duration::from_secs(5));
        if link.confirm_caller(KEY, NONCE) {
            once(&mut link);
        }
    });
    port
}

#[test]
fn a_caller_with_the_key_is_answered() {
    let port = helper(|link| {
        let asked = link.read_line(100).unwrap();
        link.send(&format!("you said {asked}\n"));
    });
    assert_eq!(call(port, KEY, "get").as_deref(), Some("you said get"));
}

#[test]
fn a_caller_without_it_learns_nothing() {
    let port = helper(|link| {
        link.send("secret\n");
    });
    assert_eq!(call(port, "ffffffffffffffffffffffffffffffff", "get"), None);
}

#[test]
fn a_line_longer_than_the_most_is_none() {
    let port = helper(|link| {
        assert_eq!(link.read_line(4), None);
    });
    assert_eq!(call(port, KEY, "longer than four"), None);
}

#[test]
fn the_key_is_the_first_line_of_the_input() {
    assert_eq!(key_from(&format!("{KEY}\r\n")).as_deref(), Some(KEY));
    assert_eq!(key_from("short\r\n"), None);
    assert_eq!(key_from(""), None);
}
