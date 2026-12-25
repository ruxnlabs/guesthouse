// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The Mac's keyboard layout as Linux (XKB layout + variant) and Windows (BCP-47 tag,
//! `LANGID:KLID` InputLocale, and 8-hex-digit KLID) name it, so guest consoles, sign-in
//! screens, and desktops put the same characters on the same physical keys.
//!
//! The Mac's is the input source macOS says is in use for the keyboard
//! (`com.apple.HIToolbox`'s `AppleCurrentKeyboardLayoutInputSourceID`, as `defaults` reads it).
//! Its name is matched for common layouts; an unknown source gives nothing and the guest keeps
//! what it has.

/// A layout as XKB names it: `de`, or `ch` with the variant `fr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Xkb {
    pub layout: &'static str,
    pub variant: &'static str,
}

impl Xkb {
    /// The form the guest reads from its firmware file: the layout, and the variant after a
    /// space when there is one (`de`, `ch fr`).
    pub fn text(&self) -> String {
        if self.variant.is_empty() {
            self.layout.to_string()
        } else {
            format!("{} {}", self.layout, self.variant)
        }
    }
}

/// A Windows keyboard layout corresponding to a macOS input source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsLayout {
    /// BCP-47 language tag (e.g. `"de-DE"`, `"en-US"`, `"fr-CH"`).
    pub tag: &'static str,
    /// `LANGID:KLID` pair accepted by Windows `<InputLocale>` and `Set-WinDefaultInputMethodOverride`.
    pub input_locale: &'static str,
    /// 8-hex-digit Windows Keyboard Layout Identifier (KLID) for `LoadKeyboardLayoutW`.
    pub klid: &'static str,
}

struct LayoutEntry {
    mac: &'static str,
    xkb_layout: &'static str,
    xkb_variant: &'static str,
    win_tag: &'static str,
    win_langid: &'static str,
    win_klid: &'static str,
}

const fn entry(
    mac: &'static str,
    xkb_layout: &'static str,
    xkb_variant: &'static str,
    win_tag: &'static str,
    win_langid: &'static str,
    win_klid: &'static str,
) -> LayoutEntry {
    LayoutEntry { mac, xkb_layout, xkb_variant, win_tag, win_langid, win_klid }
}

/// macOS's names (after `com.apple.keylayout.`), XKB's layout/variant, and Windows' tag/LANGID/KLID.
const TABLE: &[LayoutEntry] = &[
    entry("ABC", "us", "", "en-US", "0409", "00000409"),
    entry("US", "us", "", "en-US", "0409", "00000409"),
    entry("USExtended", "us", "", "en-US", "0409", "00000409"),
    entry("USInternational-PC", "us", "intl", "en-US", "0409", "00020409"),
    entry("Dvorak", "us", "dvorak", "en-US", "0409", "00010409"),
    entry("Colemak", "us", "colemak", "en-US", "0409", "00000409"),
    entry("British", "gb", "", "en-GB", "0809", "00000809"),
    entry("British-PC", "gb", "", "en-GB", "0809", "00000809"),
    entry("Irish", "ie", "", "en-IE", "1809", "00001809"),
    entry("German", "de", "", "de-DE", "0407", "00000407"),
    entry("Austrian", "at", "", "de-AT", "0c07", "00000407"),
    entry("SwissGerman", "ch", "", "de-CH", "0807", "00000807"),
    entry("SwissFrench", "ch", "fr", "fr-CH", "100c", "0000100c"),
    entry("French", "fr", "", "fr-FR", "040c", "0000040c"),
    entry("French-PC", "fr", "", "fr-FR", "040c", "0000040c"),
    entry("French-numerical", "fr", "", "fr-FR", "040c", "0000040c"),
    entry("Belgian", "be", "", "fr-BE", "080c", "0000080c"),
    entry("Dutch", "nl", "", "nl-NL", "0413", "00000413"),
    entry("Spanish", "es", "", "es-ES", "0c0a", "0000040a"),
    entry("Spanish-ISO", "es", "", "es-ES", "0c0a", "0000040a"),
    entry("Italian", "it", "", "it-IT", "0410", "00000410"),
    entry("Italian-Pro", "it", "", "it-IT", "0410", "00000410"),
    entry("Portuguese", "pt", "", "pt-PT", "0816", "00000816"),
    entry("Brazilian", "br", "", "pt-BR", "0416", "00000416"),
    entry("Brazilian-ABNT2", "br", "", "pt-BR", "0416", "00010416"),
    entry("Brazilian-Pro", "br", "", "pt-BR", "0416", "00000416"),
    entry("Swedish", "se", "", "sv-SE", "041d", "0000041d"),
    entry("Swedish-Pro", "se", "", "sv-SE", "041d", "0000041d"),
    entry("Norwegian", "no", "", "nb-NO", "0414", "00000414"),
    entry("Danish", "dk", "", "da-DK", "0406", "00000406"),
    entry("Finnish", "fi", "", "fi-FI", "040b", "0000040b"),
    entry("Icelandic", "is", "", "is-IS", "040f", "0000040f"),
    entry("Polish", "pl", "", "pl-PL", "0415", "00000415"),
    entry("PolishPro", "pl", "", "pl-PL", "0415", "00000415"),
    entry("Czech", "cz", "", "cs-CZ", "0405", "00000405"),
    entry("Czech-QWERTY", "cz", "qwerty", "cs-CZ", "0405", "00010405"),
    entry("Slovak", "sk", "", "sk-SK", "041b", "0000041b"),
    entry("Hungarian", "hu", "", "hu-HU", "040e", "0000040e"),
    entry("Slovenian", "si", "", "sl-SI", "0424", "00000424"),
    entry("Croatian", "hr", "", "hr-HR", "041a", "0000041a"),
    entry("Romanian", "ro", "", "ro-RO", "0418", "00000418"),
    entry("Turkish-QWERTY-PC", "tr", "", "tr-TR", "041f", "0000041f"),
    entry("Greek", "gr", "", "el-GR", "0408", "00000408"),
    entry("Russian", "ru", "", "ru-RU", "0419", "00000419"),
    entry("Russian-PC", "ru", "", "ru-RU", "0419", "00000419"),
    entry("Ukrainian", "ua", "", "uk-UA", "0422", "00000422"),
    entry("Estonian", "ee", "", "et-EE", "0425", "00000425"),
    entry("Latvian", "lv", "", "lv-LV", "0426", "00000426"),
    entry("Lithuanian", "lt", "", "lt-LT", "0427", "00000427"),
    entry("Hebrew", "il", "", "he-IL", "040d", "0000040d"),
];

fn lookup(id: &str) -> Option<&'static LayoutEntry> {
    let name = id.trim().strip_prefix("com.apple.keylayout.")?;
    TABLE.iter().find(|e| e.mac == name)
}

fn read_mac_input_source() -> Option<String> {
    // `defaults` asks the preferences daemon, which can be slow or stuck on a busy Mac; the
    // start of a machine waits for this, so it waits only a few seconds (`probe::run_briefly`).
    let ran = crate::probe::run_briefly(
        "/usr/bin/defaults",
        &["read", "com.apple.HIToolbox", "AppleCurrentKeyboardLayoutInputSourceID"],
    )?;
    ran.succeeded.then_some(ran.stdout)
}

/// XKB's layout for a macOS input source (`com.apple.keylayout.German`), if the table has it.
pub fn from_input_source(id: &str) -> Option<Xkb> {
    let e = lookup(id)?;
    Some(Xkb { layout: e.xkb_layout, variant: e.xkb_variant })
}

/// Windows' layout metadata for a macOS input source (`com.apple.keylayout.German`), if known.
pub fn windows_from_input_source(id: &str) -> Option<WindowsLayout> {
    let e = lookup(id)?;
    Some(WindowsLayout {
        tag: e.win_tag,
        input_locale: match (e.win_langid, e.win_klid) {
            ("0409", "00000409") => "0409:00000409",
            ("0409", "00020409") => "0409:00020409",
            ("0409", "00010409") => "0409:00010409",
            ("0809", "00000809") => "0809:00000809",
            ("1809", "00001809") => "1809:00001809",
            ("0407", "00000407") => "0407:00000407",
            ("0c07", "00000407") => "0c07:00000407",
            ("0807", "00000807") => "0807:00000807",
            ("100c", "0000100c") => "100c:0000100c",
            ("040c", "0000040c") => "040c:0000040c",
            ("080c", "0000080c") => "080c:0000080c",
            ("0413", "00000413") => "0413:00000413",
            ("0c0a", "0000040a") => "0c0a:0000040a",
            ("0410", "00000410") => "0410:00000410",
            ("0816", "00000816") => "0816:00000816",
            ("0416", "00000416") => "0416:00000416",
            ("0416", "00010416") => "0416:00010416",
            ("041d", "0000041d") => "041d:0000041d",
            ("0414", "00000414") => "0414:00000414",
            ("0406", "00000406") => "0406:00000406",
            ("040b", "0000040b") => "040b:0000040b",
            ("040f", "0000040f") => "040f:0000040f",
            ("0415", "00000415") => "0415:00000415",
            ("0405", "00000405") => "0405:00000405",
            ("0405", "00010405") => "0405:00010405",
            ("041b", "0000041b") => "041b:0000041b",
            ("040e", "0000040e") => "040e:0000040e",
            ("0424", "00000424") => "0424:00000424",
            ("041a", "0000041a") => "041a:0000041a",
            ("0418", "00000418") => "0418:00000418",
            ("041f", "0000041f") => "041f:0000041f",
            ("0408", "00000408") => "0408:00000408",
            ("0419", "00000419") => "0419:00000419",
            ("0422", "00000422") => "0422:00000422",
            ("0425", "00000425") => "0425:00000425",
            ("0426", "00000426") => "0426:00000426",
            ("0427", "00000427") => "0427:00000427",
            ("040d", "0000040d") => "040d:0000040d",
            _ => unreachable!("every TABLE entry has an explicit LANGID:KLID pair"),
        },
        klid: e.win_klid,
    })
}

/// The layout the Mac's keyboard has now, for Linux guests (XKB), if macOS says and the table knows it.
pub fn mac_layout() -> Option<Xkb> {
    from_input_source(&read_mac_input_source()?)
}

/// The layout the Mac's keyboard has now, for Windows guests, if macOS says and the table knows it.
pub fn mac_windows_layout() -> Option<WindowsLayout> {
    windows_from_input_source(&read_mac_input_source()?)
}

/// Sends the Mac's Windows keyboard layout to a running Windows guest's `GuesthouseAgent` over
/// `agent.sock` (`op: "set_keyboard_layout"`).
pub fn sync_windows_guest_layout(socket: &std::path::Path, layout: WindowsLayout) -> Result<(), String> {
    let req = serde_json::json!({
        "op": "set_keyboard_layout",
        "tag": layout.tag,
        "input_locale": layout.input_locale,
        "klid": layout.klid,
    });
    crate::guest_channel::call(socket, &req, std::time::Duration::from_secs(3)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_names_are_xkb_s_and_others_are_nothing() {
        let text = |id: &str| from_input_source(id).map(|xkb| xkb.text());
        assert_eq!(text("com.apple.keylayout.German\n").as_deref(), Some("de"));
        assert_eq!(text("com.apple.keylayout.ABC").as_deref(), Some("us"));
        assert_eq!(text("com.apple.keylayout.SwissFrench").as_deref(), Some("ch fr"));
        assert_eq!(text("com.apple.keylayout.Klingon"), None);
        assert_eq!(text("com.apple.inputmethod.Kotoeri.Japanese"), None);
        assert_eq!(text(""), None);
    }

    #[test]
    fn mac_names_map_to_windows_klid_and_input_locale() {
        let de = windows_from_input_source("com.apple.keylayout.German\n").unwrap();
        assert_eq!(
            de,
            WindowsLayout { tag: "de-DE", input_locale: "0407:00000407", klid: "00000407" }
        );
        let intl = windows_from_input_source("com.apple.keylayout.USInternational-PC").unwrap();
        assert_eq!(
            intl,
            WindowsLayout { tag: "en-US", input_locale: "0409:00020409", klid: "00020409" }
        );
        let ch_fr = windows_from_input_source("com.apple.keylayout.SwissFrench").unwrap();
        assert_eq!(
            ch_fr,
            WindowsLayout { tag: "fr-CH", input_locale: "100c:0000100c", klid: "0000100c" }
        );
        assert_eq!(windows_from_input_source("com.apple.keylayout.Klingon"), None);
    }

    #[test]
    fn every_name_in_the_table_is_valid_for_linux_and_windows() {
        for e in TABLE {
            assert!(!e.mac.is_empty() && !e.xkb_layout.is_empty(), "{}", e.mac);
            for word in [e.xkb_layout, e.xkb_variant] {
                assert!(word.bytes().all(|b| b.is_ascii_lowercase()), "{}: {word}", e.mac);
            }
            let win = windows_from_input_source(&format!("com.apple.keylayout.{}", e.mac))
                .expect("windows entry");
            assert_eq!(win.klid.len(), 8, "{}: bad klid {}", e.mac, win.klid);
            assert!(win.klid.bytes().all(|b| b.is_ascii_hexdigit()), "{}: bad klid {}", e.mac, win.klid);
            assert_eq!(
                win.input_locale,
                format!("{}:{}", e.win_langid, e.win_klid),
                "{}: input_locale mismatch",
                e.mac
            );
            assert!(win.tag.contains('-'), "{}: tag {}", e.mac, win.tag);
        }
    }

    #[test]
    fn this_mac_s_layout_reads_without_failing() {
        // Whatever this Mac has; only that asking does not fail or hang.
        let _ = mac_layout();
        let _ = mac_windows_layout();
    }

    #[test]
    fn windows_guest_layout_sync_sends_expected_rpc_and_agent_supports_it() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        assert!(crate::guest_channel::scripts::WIN_AGENT_SCRIPT.contains("'set_keyboard_layout'"));

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("agent.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(req["op"], "set_keyboard_layout");
            assert_eq!(req["tag"], "de-DE");
            assert_eq!(req["input_locale"], "0407:00000407");
            assert_eq!(req["klid"], "00000407");
            stream.write_all(b"{\"ok\":true}\n").unwrap();
        });
        let de = windows_from_input_source("com.apple.keylayout.German").unwrap();
        sync_windows_guest_layout(&sock, de).unwrap();
        handle.join().unwrap();
    }
}
