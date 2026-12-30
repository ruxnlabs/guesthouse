use super::com::{drop_files_bytes, file_name_bytes};
use super::dropped::{free_name, stem_and_ending};
use super::offer::leaf;
use super::wire::{self, LONGEST_LINE};
use super::*;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

const KEY: &str = "0123456789abcdef0123456789abcdef";
const MINE: &str = "ffeeddccbbaa99887766554433221100";

/// A folder of its own for a test, empty.
fn scratch(name: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let folder = std::env::temp_dir().join(format!(
        "guesthouse-files-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    folder
}

#[test]
fn a_line_ends_at_its_line_end_or_the_connections() {
    let mut input: &[u8] = b"put a b\nrest";
    assert_eq!(wire::read_line(&mut input).unwrap(), "put a b");
    assert_eq!(wire::read_line(&mut input).unwrap(), "rest");
    assert_eq!(wire::read_line(&mut input).unwrap(), "");
    let mut longest = vec![b'x'; LONGEST_LINE];
    longest.push(b'\n');
    assert_eq!(wire::read_line(&mut longest.as_slice()).unwrap().len(), LONGEST_LINE);
    let too_long = vec![b'x'; LONGEST_LINE + 1];
    assert!(wire::read_line(&mut too_long.as_slice()).is_err());
}

#[test]
fn names_are_base64_as_dotnet_reads_it() {
    assert_eq!(wire::pack("a b/ü"), "YSBiL8O8");
    assert_eq!(wire::unpack("YSBiL8O8").unwrap(), "a b/ü");
    assert_eq!(wire::unpack("YQ==").unwrap(), "a");
    assert_eq!(wire::unpack("").unwrap(), "");
    assert!(wire::unpack("YQ=").is_err());
    assert!(wire::unpack("Y===").is_err());
    assert!(wire::unpack("Y=Q=").is_err());
    assert!(wire::unpack("YQ!=").is_err());
}

#[test]
fn numbers_are_read_as_dotnet_reads_them() {
    assert_eq!(wire::number::<i32>(" 12 "), Ok(12));
    assert_eq!(wire::number::<i32>("+7"), Ok(7));
    assert_eq!(wire::number::<i64>("-3"), Ok(-3));
    assert_eq!(wire::number::<i32>("x"), Err(Failure("Input string was not in a correct format.".into())));
    assert_eq!(
        wire::number::<i32>("2147483648"),
        Err(Failure("Value was either too large or too small for an Int32.".into()))
    );
}

#[test]
fn a_copy_is_all_of_it_or_fails() {
    let mut out = Vec::new();
    wire::copy(&mut &b"abcdef"[..], &mut out, 4).unwrap();
    assert_eq!(out, b"abcd");
    assert!(wire::copy(&mut &b"ab"[..], &mut Vec::new(), 3).is_err());
    wire::copy(&mut &b""[..], &mut Vec::new(), -5).unwrap();
}

#[test]
fn nothing_a_host_names_leads_out_of_its_drop() {
    let dropped = Dropped::new(PathBuf::from(r"C:\Dropped"), PathBuf::from(r"C:\Desktop"));
    assert_eq!(dropped.folder("ab12").unwrap(), PathBuf::from(r"C:\Dropped\ab12"));
    assert_eq!(dropped.folder("Äb").unwrap(), PathBuf::from(r"C:\Dropped\Äb"));
    for drop in ["a/b", "..", "a b", r"a\b", "a.b", "😀"] {
        assert!(dropped.folder(drop).is_err(), "{drop}");
    }
    assert_eq!(dropped.inside("d", "a/b c.txt").unwrap(), PathBuf::from(r"C:\Dropped\d\a\b c.txt"));
    for name in ["", "a//b", "../x", "a/./b", "a/..", "x:y", r"a\b", "a*", "a?", "a|b", "<a>", "a\"", "a\tb"]
    {
        assert_eq!(dropped.inside("d", name), Err(Failure("not a file's name".into())), "{name}");
    }
    assert_eq!(dropped.inside("d/", "a"), Err(Failure("not a drop's name".into())));
}

#[test]
fn a_name_parts_at_its_last_dot_as_dotnet_parts_it() {
    let parts = |name: &str| {
        let letters: Vec<u16> = name.encode_utf16().collect();
        let (stem, ending) = stem_and_ending(&letters);
        (String::from_utf16(stem).unwrap(), String::from_utf16(ending).unwrap())
    };
    assert_eq!(parts("a.b.txt"), ("a.b".into(), ".txt".into()));
    assert_eq!(parts("readme"), ("readme".into(), "".into()));
    assert_eq!(parts("a."), ("a".into(), "".into()));
    assert_eq!(parts(".profile"), ("".into(), ".profile".into()));
}

#[test]
fn files_go_to_the_desktop_by_names_free_there() {
    let root = scratch("root");
    let desktop = scratch("desktop");
    let dropped = Dropped::new(root.clone(), desktop.clone());
    fs::write(desktop.join("a.txt"), "old").unwrap();
    fs::write(desktop.join("a (2).txt"), "old").unwrap();
    assert_eq!(free_name(&desktop, OsStr::new("a.txt")), desktop.join("a (3).txt"));
    assert_eq!(free_name(&desktop, OsStr::new("b")), desktop.join("b"));

    let folder = dropped.folder("drop1").unwrap();
    fs::create_dir_all(dropped.inside("drop1", "sub").unwrap()).unwrap();
    fs::write(dropped.inside("drop1", "sub/inner").unwrap(), "inner").unwrap();
    fs::write(dropped.inside("drop1", "a.txt").unwrap(), "new").unwrap();
    dropped.move_to_desktop(&folder).unwrap();
    assert!(!folder.exists());
    assert_eq!(fs::read_to_string(desktop.join("a (3).txt")).unwrap(), "new");
    assert_eq!(fs::read_to_string(desktop.join("sub").join("inner")).unwrap(), "inner");
    assert_eq!(fs::read_to_string(desktop.join("a.txt")).unwrap(), "old");
    assert!(dropped.move_to_desktop(&folder).is_err());

    // A drop a day old goes at the start; a new one stays.
    let made = dropped.folder("made").unwrap();
    fs::create_dir_all(&made).unwrap();
    fs::write(root.join("not a drop"), "").unwrap();
    dropped.remove_old();
    assert!(made.exists());
    dropped.remove_made_before(std::time::SystemTime::now() + Duration::from_secs(60));
    assert!(!made.exists());
    assert!(root.join("not a drop").exists());
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(desktop);
}

#[test]
fn a_paths_leaf_is_its_last_part() {
    assert_eq!(leaf(OsStr::new(r"C:\Users\me\file.txt")), "file.txt");
    assert_eq!(leaf(OsStr::new(r"C:\Users\me\folder\\")), "folder");
    assert_eq!(leaf(OsStr::new(r"C:\")), "");
    assert_eq!(leaf(OsStr::new("C:x")), "x");
    assert_eq!(leaf(OsStr::new("plain")), "plain");
}

#[test]
fn an_offer_lists_what_a_drag_carries() {
    let one = scratch("one");
    let two = scratch("two");
    fs::write(one.join("same"), "12345").unwrap();
    fs::create_dir_all(two.join("same").join("in")).unwrap();
    fs::write(two.join("same").join("in").join("f"), "xy").unwrap();
    let offer = Offer::new(&[one.join("same"), two.join("same"), one.join("missing")]);
    let lines: Vec<&str> = offer.listing().lines().collect();
    assert_eq!(
        lines,
        [
            format!("file 5 {}", wire::pack("same")),
            format!("folder 0 {}", wire::pack("same (2)")),
            format!("folder 0 {}", wire::pack("same (2)/in")),
            format!("file 2 {}", wire::pack("same (2)/in/f")),
        ]
    );
    assert_eq!(offer.path_of("same (2)/in/f"), Some(two.join("same").join("in").join("f")));
    assert_eq!(offer.path_of("missing"), None);
    let _ = fs::remove_dir_all(one);
    let _ = fs::remove_dir_all(two);
}

#[test]
fn a_drag_of_files_carries_them_as_windows_forms_does() {
    let paths = [PathBuf::from(r"C:\a"), PathBuf::from(r"D:\bé")];
    let bytes = drop_files_bytes(&paths);
    assert_eq!(&bytes[..4], &20u32.to_le_bytes());
    assert_eq!(&bytes[4..16], &[0; 12]);
    assert_eq!(&bytes[16..20], &1u32.to_le_bytes());
    let names: Vec<u16> = bytes[20..].chunks(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
    assert_eq!(names, "C:\\a\0D:\\bé\0\0".encode_utf16().collect::<Vec<_>>());
    let first: Vec<u16> =
        file_name_bytes(&paths).chunks(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
    assert_eq!(first, "C:\\a\0".encode_utf16().collect::<Vec<_>>());
}

/// The screen, as far as the requests see it.
#[derive(Default)]
struct StandIn {
    state: AtomicU8,
    abandoned: AtomicBool,
    offered: Mutex<Option<PathBuf>>,
    caught: Mutex<Option<Vec<PathBuf>>>,
    shown_catcher: AtomicU32,
    hidden_catcher: AtomicU32,
    clip_seq: AtomicU32,
    clip_files: Mutex<Option<Vec<PathBuf>>>,
    clip_busy: AtomicBool,
}

use std::sync::atomic::AtomicBool;

impl Desk for StandIn {
    fn state(&self) -> DragState {
        DragState::ALL[self.state.load(Ordering::SeqCst) as usize]
    }
    fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
    }
    fn pointer(&self) -> (i32, i32) {
        (10, 20)
    }
    fn set_pointer(&self, _: i32, _: i32) {}
    fn window_is_being_moved(&self) -> bool {
        false
    }
    fn offer(&self, folder: &Path) -> io::Result<bool> {
        *self.offered.lock().unwrap() = Some(folder.to_owned());
        self.state.store(DragState::Shown as u8, Ordering::SeqCst);
        Ok(true)
    }
    fn take_back(&self) {
        self.state.store(DragState::Idle as u8, Ordering::SeqCst);
    }
    fn show_catcher(&self) {
        self.shown_catcher.fetch_add(1, Ordering::SeqCst);
    }
    fn hide_catcher(&self) {
        self.hidden_catcher.fetch_add(1, Ordering::SeqCst);
    }
    fn caught(&self) -> Option<Vec<PathBuf>> {
        self.caught.lock().unwrap().clone()
    }
    fn forget_caught(&self) {}
    fn clipboard_seq(&self) -> u32 {
        self.clip_seq.load(Ordering::SeqCst)
    }
    fn clipboard_files(&self) -> Option<(u32, Vec<PathBuf>)> {
        if self.clip_busy.load(Ordering::SeqCst) {
            return None;
        }
        let seq = self.clip_seq.load(Ordering::SeqCst);
        let files = self.clip_files.lock().unwrap().clone().unwrap_or_default();
        Some((seq, files))
    }
    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Option<u32> {
        if self.clip_busy.load(Ordering::SeqCst) {
            return None;
        }
        *self.clip_files.lock().unwrap() = Some(paths.to_vec());
        let next = self.clip_seq.fetch_add(1, Ordering::SeqCst) + 1;
        Some(next)
    }
}

struct Running {
    port: u16,
    desk: Arc<StandIn>,
    root: PathBuf,
    desktop: PathBuf,
}

fn start(host: IpAddr) -> Running {
    let root = scratch("served-root");
    let desktop = scratch("served-desktop");
    let desk = Arc::new(StandIn::default());
    let dropped = Arc::new(Dropped::new(root.clone(), desktop.clone()));
    let helper = Arc::new(Helper::new(KEY.to_owned(), host, dropped, desk.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || helper.listen(listener));
    Running { port, desk, root, desktop }
}

/// The host's end, as the app's guest_files asks: everything the helper said after its proof, or
/// None where it gave none.
fn ask(port: u16, key: &str, request: &[u8]) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let theirs = wire::read_line(&mut stream).ok()?;
    if theirs.len() != 32 {
        return None;
    }
    let mine = format!("{MINE} {}\n", proof(key, &format!("caller {theirs} {MINE}")));
    stream.write_all(mine.as_bytes()).ok()?;
    let answer = wire::read_line(&mut stream).ok()?;
    if !proof_holds(key, &format!("helper {MINE} {theirs}"), &answer) {
        return None;
    }
    stream.write_all(request).ok()?;
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).ok()?;
    Some(rest)
}

fn ask_text(port: u16, request: &str) -> String {
    String::from_utf8(ask(port, KEY, request.as_bytes()).unwrap()).unwrap()
}

#[test]
fn the_host_puts_files_into_a_drop_and_drags_them() {
    let helper = start(IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(ask_text(helper.port, "hello\n"), "files 1\n");
    assert_eq!(ask_text(helper.port, "drag d1\n"), "empty\n");

    let name = wire::pack("in folder/file one.txt");
    let mut put = format!("put d1 {name} 5\n").into_bytes();
    put.extend(b"hello");
    assert_eq!(ask(helper.port, KEY, &put).unwrap(), b"ok\n");
    let file = helper.root.join("d1").join("in folder").join("file one.txt");
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello");
    assert_eq!(ask_text(helper.port, &format!("folder d1 {}\n", wire::pack("empty"))), "ok\n");
    assert!(helper.root.join("d1").join("empty").is_dir());

    assert_eq!(ask_text(helper.port, "drag d1\n"), "shown\n");
    assert_eq!(*helper.desk.offered.lock().unwrap(), Some(helper.root.join("d1")));
    assert_eq!(ask_text(helper.port, "wait started 50\n"), "shown\n");
    helper.desk.state.store(DragState::Dragging as u8, Ordering::SeqCst);
    assert_eq!(ask_text(helper.port, "drag d1\n"), "busy\n");
    assert_eq!(ask_text(helper.port, "wait started 5000\n"), "dragging\n");
    assert_eq!(ask_text(helper.port, "cancel d1\n"), "ok\n");
    assert!(helper.desk.abandoned.load(Ordering::SeqCst));
    helper.desk.state.store(DragState::Taken as u8, Ordering::SeqCst);
    assert_eq!(ask_text(helper.port, "wait ended 5000\n"), "taken\n");

    helper.desk.state.store(DragState::Shown as u8, Ordering::SeqCst);
    assert_eq!(ask_text(helper.port, "keep d1\n"), "desktop\n");
    assert_eq!(helper.desk.state(), DragState::Idle);
    assert_eq!(fs::read_to_string(helper.desktop.join("in folder").join("file one.txt")).unwrap(), "hello");
    assert!(!helper.root.join("d1").exists());

    assert_eq!(ask_text(helper.port, "cancel d2\n"), "ok\n");
    let _ = fs::remove_dir_all(&helper.root);
    let _ = fs::remove_dir_all(&helper.desktop);
}

#[test]
fn the_host_gets_the_files_of_a_drag_it_caught_and_no_others() {
    let helper = start(IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(ask_text(helper.port, &format!("get {}\n", wire::pack("a.txt"))), "gone\n");
    assert_eq!(ask_text(helper.port, "catch 60\n"), "none\n");
    assert_eq!(helper.desk.hidden_catcher.load(Ordering::SeqCst), 1);

    let dragged = scratch("dragged");
    fs::write(dragged.join("a.txt"), "the contents").unwrap();
    *helper.desk.caught.lock().unwrap() = Some(vec![dragged.join("a.txt")]);
    assert_eq!(ask_text(helper.port, "catch 1000\n"), format!("files\nfile 12 {}\n", wire::pack("a.txt")));
    assert_eq!(ask_text(helper.port, &format!("get {}\n", wire::pack("a.txt"))), "ok 12\nthe contents");
    assert_eq!(ask_text(helper.port, &format!("get {}\n", wire::pack("b.txt"))), "gone\n");
    thread::sleep(STAYS_AFTER_CATCH + Duration::from_millis(300));
    assert_eq!(helper.desk.hidden_catcher.load(Ordering::SeqCst), 2);
    assert_eq!(helper.desk.shown_catcher.load(Ordering::SeqCst), 2);
    let _ = fs::remove_dir_all(dragged);
}

#[test]
fn what_goes_wrong_is_said() {
    let helper = start(IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(ask_text(helper.port, "dance\n"), "unknown\n");
    assert_eq!(ask_text(helper.port, "\n"), "unknown\n");
    assert_eq!(ask_text(helper.port, "put d1\n"), "failed Index was outside the bounds of the array.\n");
    assert_eq!(ask_text(helper.port, "drag ../x\n"), "failed not a drop's name\n");
    assert_eq!(
        ask_text(helper.port, &format!("folder d {}\n", wire::pack("../x"))),
        "failed not a file's name\n"
    );
    assert_eq!(
        ask_text(helper.port, "wait started soon\n"),
        "failed Input string was not in a correct format.\n"
    );
    assert!(ask_text(helper.port, "keep nothere\n").starts_with("failed "));
    // A file shorter than it was said to be.
    let mut put = format!("put d1 {} 10\n", wire::pack("short")).into_bytes();
    put.extend(b"abc");
    let mut stream = TcpStream::connect(("127.0.0.1", helper.port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let theirs = wire::read_line(&mut stream).unwrap();
    stream
        .write_all(format!("{MINE} {}\n", proof(KEY, &format!("caller {theirs} {MINE}"))).as_bytes())
        .unwrap();
    wire::read_line(&mut stream).unwrap();
    stream.write_all(&put).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert_eq!(answer, "failed Unable to read beyond the end of the stream.\n");
    let _ = fs::remove_dir_all(&helper.root);
    let _ = fs::remove_dir_all(&helper.desktop);
}

#[test]
fn only_the_host_with_the_key_is_answered() {
    let helper = start(IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(ask(helper.port, "fedcba9876543210fedcba9876543210", b"hello\n"), None);
    // A nonce of the wrong length.
    let mut stream = TcpStream::connect(("127.0.0.1", helper.port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let theirs = wire::read_line(&mut stream).unwrap();
    stream.write_all(format!("abc {}\n", proof(KEY, &format!("caller {theirs} abc"))).as_bytes()).unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
    // More words after the proof are passed over, as helper-proof.cs does.
    let mut stream = TcpStream::connect(("127.0.0.1", helper.port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let theirs = wire::read_line(&mut stream).unwrap();
    stream
        .write_all(format!("{MINE} {} more\n", proof(KEY, &format!("caller {theirs} {MINE}"))).as_bytes())
        .unwrap();
    assert!(proof_holds(KEY, &format!("helper {MINE} {theirs}"), &wire::read_line(&mut stream).unwrap()));

    // Anyone but the host is let go before a word.
    let elsewhere = start(IpAddr::V4(HOST));
    let mut stream = TcpStream::connect(("127.0.0.1", elsewhere.port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
    for running in [helper, elsewhere] {
        let _ = fs::remove_dir_all(&running.root);
        let _ = fs::remove_dir_all(&running.desktop);
    }
}

#[test]
fn clipboard_files_poll_fetch_and_set() {
    let helper = start(IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(ask_text(helper.port, "clip-files 0\n"), "none 0\n");

    let src = scratch("clip-src");
    fs::write(src.join("note.txt"), "copied").unwrap();
    *helper.desk.clip_files.lock().unwrap() = Some(vec![src.join("note.txt")]);
    helper.desk.clip_seq.store(7, Ordering::SeqCst);
    assert_eq!(ask_text(helper.port, "clip-files 7\n"), "same 7\n");
    assert_eq!(
        ask_text(helper.port, "clip-files 6\n"),
        format!("files 7\nfile 6 {}\n", wire::pack("note.txt"))
    );
    assert_eq!(ask_text(helper.port, &format!("get-clip {}\n", wire::pack("note.txt"))), "ok 6\ncopied");
    assert_eq!(ask_text(helper.port, &format!("get-clip {}\n", wire::pack("other.txt"))), "gone\n");

    helper.desk.clip_busy.store(true, Ordering::SeqCst);
    assert_eq!(ask_text(helper.port, "clip-files 0\n"), "busy\n");
    assert_eq!(ask_text(helper.port, "clip-set c1\n"), "empty\n");

    let name = wire::pack("sent.txt");
    let mut put = format!("put c1 {name} 4\n").into_bytes();
    put.extend(b"data");
    assert_eq!(ask(helper.port, KEY, &put).unwrap(), b"ok\n");
    assert_eq!(ask_text(helper.port, "clip-set c1\n"), "busy\n");
    helper.desk.clip_busy.store(false, Ordering::SeqCst);
    assert_eq!(ask_text(helper.port, "clip-set c1\n"), "ok 8\n");
    let stored = helper.desk.clip_files.lock().unwrap().clone().unwrap();
    assert_eq!(stored, vec![helper.root.join("c1").join("sent.txt")]);

    let _ = fs::remove_dir_all(src);
    let _ = fs::remove_dir_all(&helper.root);
    let _ = fs::remove_dir_all(&helper.desktop);
}
