use super::*;

#[derive(Default)]
struct Fake {
    text: String,
    busy: bool,
}

impl Text for Fake {
    fn get(&mut self) -> Option<String> {
        (!self.busy).then(|| self.text.clone())
    }

    fn set(&mut self, text: &str) -> bool {
        if !self.busy {
            self.text = text.to_owned();
        }
        !self.busy
    }
}

#[test]
fn get_says_the_text_in_base64() {
    let mut clipboard = Fake { text: "héllo".into(), ..Fake::default() };
    assert_eq!(answer("get", &mut clipboard).as_deref(), Some(base64_encode("héllo".as_bytes()).as_str()));
    // PowerShell's -eq doesn't mind the case.
    assert!(answer("GET", &mut clipboard).is_some());
    assert_eq!(answer("get", &mut Fake::default()).as_deref(), Some(""));
}

#[test]
fn text_in_base64_is_set() {
    let mut clipboard = Fake::default();
    assert_eq!(answer(&base64_encode("a\r\nb ü".as_bytes()), &mut clipboard).as_deref(), Some("set"));
    assert_eq!(clipboard.text, "a\r\nb ü");
    // Bytes that aren't UTF-8 are set as .NET reads them, as replacement characters.
    assert_eq!(answer(&base64_encode(&[b'a', 0xff]), &mut clipboard).as_deref(), Some("set"));
    assert_eq!(clipboard.text, "a\u{fffd}");
}

#[test]
fn nothing_is_answered_for_nothing_to_do_or_a_busy_clipboard() {
    let mut clipboard = Fake { text: "kept".into(), ..Fake::default() };
    assert_eq!(answer("", &mut clipboard), None);
    assert_eq!(answer("not base64!", &mut clipboard), None);
    // Windows Forms doesn't set empty text.
    assert_eq!(answer(" ", &mut clipboard), None);
    assert_eq!(clipboard.text, "kept");
    let mut busy = Fake { busy: true, ..Fake::default() };
    assert_eq!(answer("get", &mut busy), None);
    assert_eq!(answer("YQ==", &mut busy), None);
}

#[test]
fn base64_is_read_as_dotnet_reads_it() {
    assert_eq!(from_base64("YWJj").as_deref(), Some(&b"abc"[..]));
    assert_eq!(from_base64("YW Jj\r\n").as_deref(), Some(&b"abc"[..]));
    assert_eq!(from_base64("YQ==").as_deref(), Some(&b"a"[..]));
    assert_eq!(from_base64("YQ= =").as_deref(), Some(&b"a"[..]));
    assert_eq!(from_base64("YWI=").as_deref(), Some(&b"ab"[..]));
    assert_eq!(from_base64("").as_deref(), Some(&b""[..]));
    assert_eq!(from_base64("YQ"), None);
    assert_eq!(from_base64("Y==="), None);
    assert_eq!(from_base64("YQ==YQ=="), None);
    assert_eq!(from_base64("YW-j"), None);
}

/// Wine has a clipboard too: what is set is read back, past the end of the old text.
#[test]
fn the_clipboard_keeps_text_set() {
    let mut clipboard = windows::Clipboard;
    assert!(clipboard.set("Guesthouse ünïcode 😀 longer text"));
    assert_eq!(clipboard.get().as_deref(), Some("Guesthouse ünïcode 😀 longer text"));
    assert!(clipboard.set("short"));
    assert_eq!(clipboard.get().as_deref(), Some("short"));
    assert_eq!(answer("get", &mut clipboard), Some(base64_encode(b"short")));
}
