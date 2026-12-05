//! Machines started from this PC's own partitions: only administrators, never a mounted partition,
//! and nothing done to them that needs a disk of their own.

use super::*;
use guesthouse_control::DriveSource;

struct Admin {
    answers: Sender<Answer>,
    administrator: bool,
}

impl Connection for Admin {
    fn send(&mut self, answer: &Answer) -> io::Result<()> {
        self.answers.send(answer.clone()).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
    fn gone(&mut self) -> bool {
        false
    }
    fn may_read(&mut self, path: &Path) -> Result<(PathBuf, Held), String> {
        Ok((path.to_owned(), Box::new(())))
    }
    fn may_share(&mut self, _: &Path, _: bool) -> Result<Held, String> {
        Ok(Box::new(()))
    }
    fn may_place(&mut self, _: &Path) -> Result<Held, String> {
        Ok(Box::new(()))
    }
    fn asker(&self) -> Asker {
        Asker { user: USER.into(), administrator: self.administrator }
    }
}

pub(super) fn ask_admin(
    service: &Arc<Service<Pretend>>,
    administrator: bool,
    request: Request,
) -> Vec<Answer> {
    let (answers, received) = channel();
    service.answer(request, &mut Admin { answers, administrator });
    received.try_iter().collect()
}

pub(super) fn from_drive(setup: &Setup, name: &str, partitions: &[u32]) -> Request {
    let machine = NewMachine {
        drive: Some(DriveSource { drive: 1, partitions: partitions.to_vec() }),
        ..new_machine(setup, name)
    };
    Request::Create { machine }
}

pub(super) fn refused(answers: &[Answer]) -> String {
    match answers {
        [Answer::Refused { reason }] => reason.clone(),
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn only_an_administrator_lists_drives_or_makes_a_machine_from_one() {
    let setup = setup("drive-admin", Pretend::default());
    assert!(refused(&ask_admin(&setup.service, false, Request::Drives)).contains("administrator"));
    assert!(
        matches!(ask_admin(&setup.service, true, Request::Drives).as_slice(), [Answer::Drives { drives }] if drives.len() == 2)
    );
    let asked = ask_admin(&setup.service, false, from_drive(&setup, "arch", &[1, 2]));
    assert!(refused(&asked).contains("administrator"));
    assert!(!setup.root.join("machines").join("arch").exists());
}

#[test]
fn a_machine_from_a_drive_is_made_with_no_disk_and_starts_only_for_an_administrator() {
    let setup = setup("drive-make", Pretend::default());
    let made = ask_admin(&setup.service, true, from_drive(&setup, "arch", &[1, 2]));
    assert!(matches!(made.as_slice(), [Answer::Done { reason: None }]), "{made:?}");
    let disk = setup.service.machines.store.disk("arch");
    assert!(!disk.exists());
    let record = Record::load(&disk).unwrap();
    assert_eq!((record.guest, record.installed), (Guest::Linux, true));
    match ask_admin(&setup.service, true, Request::Status).as_slice() {
        [Answer::Status { machines, .. }] => {
            assert_eq!(machines[0].drive, Some(DriveSource { drive: 1, partitions: vec![1, 2] }));
        }
        other => panic!("{other:?}"),
    }
    let started = ask_admin(&setup.service, false, Request::Start { name: "arch".into() });
    assert!(refused(&started).contains("administrator"));
    for request in [
        Request::Grow { name: "arch".into(), size_gb: 256 },
        Request::Snapshot { name: "arch".into(), label: "a".into() },
    ] {
        assert!(refused(&ask_admin(&setup.service, true, request)).contains("no disk of its own"));
    }
}

#[test]
fn a_mounted_missing_or_taken_partition_is_refused() {
    let setup = setup("drive-refused", Pretend::default());
    assert!(
        refused(&ask_admin(&setup.service, true, from_drive(&setup, "a", &[2, 3]))).contains("mounted at X:")
    );
    assert!(
        refused(&ask_admin(&setup.service, true, from_drive(&setup, "a", &[9]))).contains("no partition 9")
    );
    assert!(refused(&ask_admin(&setup.service, true, from_drive(&setup, "a", &[]))).contains("Choose"));
    let windows_efi =
        NewMachine { drive: Some(DriveSource { drive: 0, partitions: vec![1] }), ..new_machine(&setup, "a") };
    let asked = ask_admin(&setup.service, true, Request::Create { machine: windows_efi });
    assert!(refused(&asked).contains("Windows runs from"));
    assert!(matches!(
        ask_admin(&setup.service, true, from_drive(&setup, "a", &[1, 2])).as_slice(),
        [Answer::Done { reason: None }]
    ));
    assert!(
        refused(&ask_admin(&setup.service, true, from_drive(&setup, "b", &[2]))).contains("a starts from")
    );
}
