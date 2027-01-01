use super::*;
use std::os::fd::AsRawFd;
use std::sync::mpsc;

/// Set where the tests run in a cgroup of their own, so that none of those that need one is left out:
/// `systemd-run --user --scope -p Delegate=yes env GUESTHOUSE_TEST_CGROUPS=1 cargo test ...`
const REQUIRED: &str = "GUESTHOUSE_TEST_CGROUPS";

/// Whether commands can run here, which a container or a CI machine mostly doesn't allow.
pub fn can_make_groups() -> bool {
    match Root::find(None).and_then(|root| root.create(0)) {
        Ok(_) => true,
        Err(why) if std::env::var_os(REQUIRED).is_some() => panic!("{REQUIRED} is set, but {why}"),
        Err(why) => {
            eprintln!("left out, as {why}");
            false
        }
    }
}

/// A folder with a cgroup's files, that says of itself whether a process is in it. Nothing in it is ever
/// killed, so it can be one whose processes the kernel doesn't let go of. It needs no cgroups.
pub struct Pretend(PathBuf);

impl Pretend {
    pub fn new(populated: bool) -> Self {
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        let folder = std::env::temp_dir().join(format!("exec-agent-{}-group-{number}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        for file in ["cgroup.procs", "cgroup.kill"] {
            fs::write(folder.join(file), "").unwrap();
        }
        let pretend = Self(folder);
        pretend.set_populated(populated);
        pretend
    }

    /// For the agent's threads, which can outlive the test and must not keep the folder.
    pub fn opener(&self) -> impl Fn() -> Group + Send + Sync + use<> {
        let folder = self.0.clone();
        move || Group::open(&folder).unwrap()
    }

    pub fn set_populated(&self, populated: bool) {
        // The first line is for what processes write that join one whose files are one, see below.
        let text = format!("joined by\npopulated {}\nfrozen 0\n", u8::from(populated));
        fs::write(self.0.join("cgroup.events"), text).unwrap();
    }

    /// Empty until a second process joins, and then not before it is said to be. Both of its files are one,
    /// and what a process writes to join spoils the line that says that there is none. The first only
    /// spoils the line before.
    pub fn stuck_from_the_second_on() -> Self {
        let pretend = Self::new(false);
        let [procs, events] = ["cgroup.procs", "cgroup.events"].map(|file| pretend.0.join(file));
        fs::write(&events, "x\npopulated 0\n").unwrap();
        fs::remove_file(&procs).unwrap();
        fs::hard_link(events, procs).unwrap();
        pretend
    }

    /// Whether a new process got as far as its first step.
    pub fn was_joined(&self) -> bool {
        !fs::read(self.0.join("cgroup.procs")).unwrap().is_empty()
    }
}

impl Drop for Pretend {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_group_isnt_gone_before_its_processes_are() {
    let pretend = Pretend::new(true);
    let group = pretend.opener()();
    let (gone, is_gone) = mpsc::channel();
    thread::spawn(move || {
        drop(group);
        gone.send(()).unwrap();
    });
    assert!(is_gone.recv_timeout(KILL_FOR + Duration::from_secs(1)).is_err());
    pretend.set_populated(false);
    is_gone.recv_timeout(KILL_FOR).unwrap();
}

#[test]
fn a_tree_that_goes_late_is_waited_for_and_one_that_stays_is_told() {
    let pretend = Pretend::new(true);
    let group = pretend.opener()();
    assert!(!group.end_all_for_good(|| false));
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(KILL_FOR + Duration::from_millis(200));
            pretend.set_populated(false);
        });
        assert!(group.end_all_for_good(|| false));
    });
}

#[test]
fn a_pretend_group_gets_stuck_with_its_second_process() {
    let pretend = Pretend::stuck_from_the_second_on();
    let group = pretend.opener()();
    for is_populated in [false, true] {
        group.door().unwrap().write_all(JOIN).unwrap();
        assert_eq!(group.is_populated(), is_populated);
    }
    pretend.set_populated(false);
    assert!(!group.is_populated());
}

#[test]
fn a_removed_group_is_empty() {
    if !can_make_groups() {
        return;
    }
    let group = Root::find(None).unwrap().create(1).unwrap();
    fs::remove_dir(&group.folder).unwrap();
    assert!(!group.is_populated());
}

#[test]
fn the_agents_own_cgroup_is_read_from_its_line_for_version_2() {
    let found = |text| own_folder(text);
    assert_eq!(found("0::/system.slice/x.service\n"), Some("/sys/fs/cgroup/system.slice/x.service".into()));
    assert_eq!(found("4:memory:/x\n0::/y\n"), Some("/sys/fs/cgroup/y".into()));
    assert_eq!(found("4:memory:/x\n"), None);
    assert_eq!(found("0::/../../x\n"), None);
    assert_eq!(found("0::/x (deleted)\n"), None);
    assert_eq!(found(""), None);
}

#[test]
fn a_folder_that_holds_no_cgroups_is_refused() {
    for folder in ["/no/such/folder", "/tmp", "/proc", "/sys/fs/cgroup/no-such-group"] {
        assert!(Root::find(Some(Path::new(folder))).is_err(), "{folder}");
    }
}

#[test]
fn a_new_group_is_empty_and_gone_after() {
    if !can_make_groups() {
        return;
    }
    let group = Root::find(None).unwrap().create(7).unwrap();
    let folder = group.folder.clone();
    assert!(folder.file_name().unwrap().to_str().unwrap().starts_with("gh-exec-7-"));
    assert!(!group.is_populated() && !group.holds_others(None) && !group.has_leftovers(None));
    // One that the command made below its own, as an admin's can.
    fs::create_dir_all(folder.join("inner/most")).unwrap();
    assert!(group.end_all(|| false));
    drop(group);
    assert!(!folder.exists());
}

#[test]
fn no_program_gets_the_door_to_its_cgroup() {
    if !can_make_groups() {
        return;
    }
    let group = Root::find(None).unwrap().create(1).unwrap();
    for file in [&group.door().unwrap(), &group.procs, &group.kill, &group.events] {
        // SAFETY: the file is open, and this only reads its flags.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }
}

#[test]
fn collect_pids_discards_truncated_trailing_line_and_caps_count() {
    let mut pids = Vec::new();
    parse_cgroup_pids_bytes(b"101\n202\n0\n+55\nbad\n987", true, MAX_CGROUP_PIDS, &mut pids);
    assert_eq!(pids, vec![101, 202]);

    let mut uncapped = Vec::new();
    parse_cgroup_pids_bytes(b"101\n202\n987", false, MAX_CGROUP_PIDS, &mut uncapped);
    assert_eq!(uncapped, vec![101, 202, 987]);

    let mut capped = Vec::new();
    let many: String = (1..=1200u32).map(|p| format!("{p}\n")).collect();
    parse_cgroup_pids_bytes(many.as_bytes(), false, MAX_CGROUP_PIDS, &mut capped);
    assert_eq!(capped.len(), MAX_CGROUP_PIDS);
    assert_eq!(capped[0], 1);
    assert_eq!(capped[MAX_CGROUP_PIDS - 1], MAX_CGROUP_PIDS as u32);

    // Build a real file spanning MOST_SHORT_FILE_BYTES mid-PID and verify the partial PID is dropped.
    // Use 10-digit PIDs (11 bytes/line) so all complete lines stay well under MAX_CGROUP_PIDS.
    let pretend = Pretend::new(false);
    let mut text = String::new();
    let mut n = 1_000_000_000u32;
    while text.len() + 11 < MOST_SHORT_FILE_BYTES as usize {
        text.push_str(&format!("{n}\n"));
        n += 1;
    }
    let last_complete = n - 1;
    while text.len() + 1 < MOST_SHORT_FILE_BYTES as usize {
        text.push('\n');
    }
    text.push_str("123456");
    assert!(text.len() > MOST_SHORT_FILE_BYTES as usize);
    let procs_path = pretend.0.join("cgroup.procs");
    fs::write(&procs_path, &text).unwrap();
    let mut read_back = Vec::new();
    read_cgroup_pids(&procs_path, &mut read_back);
    assert!(read_back.len() < MAX_CGROUP_PIDS);
    assert_eq!(read_back.last().copied(), Some(last_complete));
    assert!(!read_back.contains(&123456));
    assert!(!read_back.contains(&1));
}
