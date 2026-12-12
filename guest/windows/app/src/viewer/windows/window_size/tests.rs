use super::screen::{covers, starts_with_ignoring_case, with_end};
use super::*;
use windows_sys::Win32::Foundation::RECT;

#[test]
fn numbers_are_read_as_powershell_reads_them() {
    assert_eq!(to_int("1920"), Some(1920));
    assert_eq!(to_int(" 60 "), Some(60));
    assert_eq!(to_int(""), Some(0));
    assert_eq!(to_int("+5"), Some(5));
    assert_eq!(to_int("-7"), Some(-7));
    assert_eq!(to_int("0x10"), Some(16));
    assert_eq!(to_int("0x80000000"), Some(i32::MIN));
    assert_eq!(to_int("1e3"), Some(1000));
    assert_eq!(to_int("2.5"), Some(2));
    assert_eq!(to_int("3.5"), Some(4));
    assert_eq!(to_int("2147483647"), Some(i32::MAX));
    assert_eq!(to_int("2147483648"), None);
    assert_eq!(to_int("0x100000000"), None);
    assert_eq!(to_int("abc"), None);
    assert_eq!(to_int("inf"), None);
    assert_eq!(to_int("NaN"), None);
    assert_eq!(to_int("--5"), None);
    assert_eq!(to_int("0x"), None);
}

#[test]
fn requests_are_four_words_or_five_with_listed() {
    let mode = Mode { width: 1920, height: 1080, rate: 60 };
    assert_eq!(
        Request::parse("1920 1080 60 1920x1080x60,800x600x60"),
        Some(Request { mode, modes: "1920x1080x60,800x600x60".into(), listed: false })
    );
    assert_eq!(
        Request::parse("1920 1080 60 a listed"),
        Some(Request { mode, modes: "a".into(), listed: true })
    );
    assert_eq!(Request::parse("1920 1080 60 a LISTED").map(|request| request.listed), Some(true));
    assert_eq!(Request::parse("1920 1080 60 a other"), None);
    assert_eq!(Request::parse("1920 1080 60"), None);
    assert_eq!(Request::parse(""), None);
    assert_eq!(Request::parse("wide 1080 60 a"), None);
    assert_eq!(Request::parse("1920 1080  ").map(|request| request.mode.rate), Some(0));
}

#[derive(Default)]
struct Fake {
    display: bool,
    /// After how many finds the display is there and lists the modes it has.
    away: u32,
    found: u32,
    listed: Vec<Mode>,
    current: Option<Mode>,
    fullscreen: bool,
    refuse: i32,
    set: Vec<Mode>,
}

impl Screen for Fake {
    fn find(&mut self) -> Option<Vec<u16>> {
        self.found += 1;
        (self.display && self.found > self.away).then(|| vec![b'D'.into(), 0])
    }
    fn lists(&mut self, _: &[u16], mode: Mode) -> bool {
        self.found > self.away && self.listed.contains(&mode)
    }
    fn is(&mut self, _: &[u16], mode: Mode) -> bool {
        self.current == Some(mode)
    }
    fn app_fullscreen(&mut self) -> bool {
        self.fullscreen
    }
    fn set(&mut self, _: &[u16], mode: Mode) -> i32 {
        if self.refuse == 0 {
            self.current = Some(mode);
            self.set.push(mode);
        }
        self.refuse
    }
    fn pause(&mut self) {}
}

const FULL_HD: Mode = Mode { width: 1920, height: 1080, rate: 60 };
const SMALL: Mode = Mode { width: 800, height: 600, rate: 60 };

fn ask(sizer: &mut Sizer, screen: &mut Fake, line: &str) -> String {
    sizer.size(screen, &Request::parse(line).unwrap())
}

#[test]
fn a_listed_size_is_switched_to() {
    let mut screen =
        Fake { display: true, listed: vec![FULL_HD, SMALL], current: Some(SMALL), ..Fake::default() };
    let mut sizer = Sizer::new(Duration::ZERO);
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 x"), "set 1920x1080");
    assert_eq!(screen.set, [FULL_HD]);
    // Already so: nothing to do.
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 x"), "set 1920x1080");
    assert_eq!(screen.set.len(), 1);
    screen.refuse = -2;
    assert_eq!(ask(&mut sizer, &mut screen, "800 600 60 x"), "refused -2");
}

#[test]
fn the_screen_is_left_alone_without_the_display_or_under_a_fullscreen_app() {
    let mut sizer = Sizer::new(Duration::ZERO);
    assert_eq!(ask(&mut sizer, &mut Fake::default(), "1920 1080 60 x"), "no driver display");
    assert_eq!(ask(&mut sizer, &mut Fake::default(), "1920 1080 60 x listed"), "no driver display");
    let mut screen = Fake { display: true, listed: vec![FULL_HD], fullscreen: true, ..Fake::default() };
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 x"), "held by a fullscreen app");
    // Already so is said even then.
    screen.current = Some(FULL_HD);
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 x"), "set 1920x1080");
}

#[test]
fn a_size_not_listed_is_answered_with_the_modes_to_give_the_driver() {
    let mut screen = Fake { display: true, listed: vec![SMALL], ..Fake::default() };
    let mut sizer = Sizer::new(Duration::ZERO);
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 800x600x60"), "modes 800x600x60,1920x1080x60");
    // Already among the host's, in either case: not again.
    assert_eq!(
        ask(&mut sizer, &mut screen, "1920 1080 60 800x600x60,1920X1080X60"),
        "modes 800x600x60,1920X1080X60"
    );
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 "), "modes ,1920x1080x60");
    // Once listed, the size is kept in the list while it is the screen's.
    screen.listed.push(FULL_HD);
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 800x600x60,1920x1080x60 listed"), "set 1920x1080");
    screen.listed = vec![FULL_HD];
    assert_eq!(
        ask(&mut sizer, &mut screen, "1024 768 60 800x600x60"),
        "modes 800x600x60,1920x1080x60,1024x768x60"
    );
}

#[test]
fn listed_waits_for_the_display_to_come_back() {
    let mut screen = Fake { display: true, away: 3, listed: vec![FULL_HD], ..Fake::default() };
    let mut sizer = Sizer::new(Duration::from_secs(5));
    assert_eq!(ask(&mut sizer, &mut screen, "1920 1080 60 x listed"), "set 1920x1080");
    assert_eq!(screen.found, 4);
    let mut screen = Fake { display: true, listed: vec![SMALL], ..Fake::default() };
    assert_eq!(
        ask(&mut Sizer::new(Duration::from_millis(20)), &mut screen, "1920 1080 60 x listed"),
        "not listed"
    );
}

#[test]
fn our_monitor_is_known_by_its_id_in_either_case() {
    let field = |text: &str| {
        let mut field = [0u16; 128];
        for (at, unit) in text.encode_utf16().enumerate() {
            field[at] = unit;
        }
        field
    };
    assert!(starts_with_ignoring_case(&field(r"MONITOR\GHS0001\{4d36e96e}\0001"), r"MONITOR\GHS0001\"));
    assert!(starts_with_ignoring_case(&field(r"monitor\ghs0001\x"), r"MONITOR\GHS0001\"));
    assert!(starts_with_ignoring_case(&field(r"MONITOR\GHS0001\"), r"MONITOR\GHS0001\"));
    assert!(!starts_with_ignoring_case(&field(r"MONITOR\GHS0001"), r"MONITOR\GHS0001\"));
    assert!(!starts_with_ignoring_case(&field(r"MONITOR\RHT1234\x"), r"MONITOR\GHS0001\"));
    assert_eq!(with_end(&field("ab")[..4]), [u16::from(b'a'), b'b'.into(), 0]);
    assert_eq!(with_end(&[u16::from(b'a'); 3]), [u16::from(b'a'), b'a'.into(), b'a'.into(), 0]);
}

#[test]
fn a_window_covers_its_monitor_when_as_large_or_larger() {
    let monitor = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    assert!(covers(&monitor, &monitor));
    assert!(covers(&RECT { left: -8, top: -8, right: 1928, bottom: 1088 }, &monitor));
    assert!(!covers(&RECT { left: 0, top: 0, right: 1920, bottom: 1040 }, &monitor));
}

/// Wine has a display of its own, which isn't the driver's.
#[test]
fn windows_shows_on_no_driver_display_here() {
    assert_eq!(screen::Windows.find(), None);
}
