//! What the VMM's jail is told, against the VMM itself and what Windows says of the files.

use super::super::keeper::{MTU, NET_HELPER};
use super::*;
use crate::native_vmm::Use;
use guesthouse_vmm::MachineConfig;
use std::process::Command;

#[test]
fn the_network_is_started_as_the_vmm_would_do_it() {
    assert_eq!(NET_HELPER, guesthouse_vmm::virtio::NET_HELPER);
    assert_eq!(MTU, u32::from(MachineConfig::default().mtu));
}

#[test]
fn a_machine_has_ids_of_128_random_bits() {
    let ids: Vec<u128> = (0..64).map(|_| new_id().unwrap().0).collect();
    let (ever, always) = ids.iter().fold((0, !0), |(ever, always), id| (ever | id, always & id));
    assert_eq!((ever, always), (!0, 0), "a bit that is the same in all of them");
}

/// Its disk goes on being let to it, and a snapshot's that it has left isn't any more.
#[test]
fn a_disk_that_is_set_aside_is_closed_to_the_machine() {
    let folder = Folder::new("aside");
    let [disk, snapshot] = ["m.vhdx", "m.snapshot.vhdx"].map(|name| folder.path(name));
    for file in [&disk, &snapshot] {
        fs::write(file, "").unwrap();
    }
    let id = new_id().unwrap();
    let let_in = |files: &[(PathBuf, Use)], set_aside: &[PathBuf]| {
        let Keeper::Jail { jail, .. } = Keeper::of(id).with(files, set_aside).unwrap() else { panic!() };
        jail.let_in().unwrap();
    };
    let container = Keeper::of(id).container().unwrap().unwrap();
    let is_let_at = |file: &Path| {
        let list = Command::new("icacls").arg(file).output().unwrap().stdout;
        String::from_utf8_lossy(&list).contains(&container)
    };
    let_in(&[(disk.clone(), Use::Changes), (snapshot.clone(), Use::Reads)], &[]);
    assert!(is_let_at(&disk) && is_let_at(&snapshot));
    let_in(&[(disk.clone(), Use::Changes)], std::slice::from_ref(&snapshot));
    assert!(is_let_at(&disk) && !is_let_at(&snapshot));
}

#[test]
fn gpu_starter_hands_off_standin_to_jailed_vmm() {
    let vmm_exe = std::env::var_os("GUESTHOUSE_TEST_VMM").map(PathBuf::from).unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/guesthouse-vmm.exe")
    });
    if !vmm_exe.is_file() {
        assert!(std::env::var_os("GUESTHOUSE_TEST_ALL").is_none(), "missing {}", vmm_exe.display());
        return;
    }
    let sink: Arc<dyn crate::events::Sink> = Arc::<Kept>::default();
    let keeper = Keeper::of(new_id().unwrap());
    let which = guesthouse_gpupv::Which {
        kernel: guesthouse_gpupv::pipe::Kernel::StandIn,
        vendor: guesthouse_gpupv::Vendor::Nvidia,
        at: None,
    };
    let mut beside = keeper.beside(&vmm_exe, (None, None), (None, Some(which)), None, None, &sink).unwrap();
    assert!(
        beside.words.windows(2).any(|w| w[0] == "--gpu-starter-handles" && !w[1].is_empty()),
        "{:?}",
        beside.words
    );
    assert!(beside.handles.len() >= 2, "expected frame memory and GPU starter handles");
    let benign = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\hostname.exe");
    let vmm = Vmm::new().unwrap();
    let (child, _errors) = keeper.start(&vmm, &benign, &[], std::mem::take(&mut beside.handles)).unwrap();
    beside.meet_gpu(&child).unwrap();
}
