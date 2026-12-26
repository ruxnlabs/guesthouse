//! One look at how each card with a running machine is shared. It runs on the window's refresh
//! thread each second. Engine shares need the look before, which the caller keeps and hands back.
//!
//! Each machine's figures come from its own processes. Its daemon's books give the video memory it
//! holds against its cap, on any maker's card, and the card clients its daemon and QEMU hold give the
//! time each engine spent on it, where the driver counts that per client, as amdgpu and xe do.
//! NVIDIA's driver counts per process instead, and the card's daemon publishes those figures in a
//! table, where its daemon and QEMU are looked up.

use super::engine_time::{Look, shares};
use super::fdinfo::{Client, clients_of, parse as parse_fdinfo};
use super::process_table::{machine_part, read_table};
use super::whole_card::{self, WholeCard};
use crate::context::Context;
use crate::daemon::is_own_daemon;
use crate::gpu_maker::GpuMaker;
use crate::host_sensors::sensors_file;
use crate::linux::amd::linux_maker;
use crate::machine::{Machine, sorted_names};
use crate::native_vmm::{NVFWD_PID_FILE, VIRGL_PID_FILE, VIRGL_STATS_SOCKET};
use crate::own_socket;
use crate::process_stat;
use crate::processes::verified_noted_pid;
use crate::render_cards::render_card;
use crate::settings::read_setup;
use crate::setup::cards::normal_address;
use crate::slots;
use guesthouse_jail::launch::start_time;
use guesthouse_sensors::card_processes::ProcessTable;
use guesthouse_sensors::guest_use::{GuestUse, SharedGuestUse};
use guesthouse_sensors::{SharedSnapshot, SnapshotReader};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

const MAX_WORKER_DESCENDANTS: usize = 64;
const MAX_VIRGL_STATS_BYTES: u64 = 64 * 1024;
const VIRGL_STATS_TIMEOUT: Duration = Duration::from_millis(200);

/// The card a machine's GPU is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnCard {
    pub maker: GpuMaker,
    /// Its PCI address, where it's known. An NVIDIA card is setup's when the machine names none.
    pub pci: Option<String>,
}

/// A machine that is running, and the processes it runs in.
#[derive(Debug, Clone)]
pub struct Running {
    pub machine: Machine,
    pub slot: u8,
    pub qemu: Option<u32>,
}

/// What each machine's clients and each Intel `xe` card's idle residency were at the last look.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Looks {
    pub machines: BTreeMap<String, Look>,
    /// Whole-card `(at, idle_residency_ms)` keyed by PCI address.
    pub card_idle: BTreeMap<String, (Duration, u64)>,
}

impl Looks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.machines.is_empty() && self.card_idle.is_empty()
    }

    pub fn clear(&mut self) {
        self.machines.clear();
        self.card_idle.clear();
    }
}

/// The time a card's engines spent on a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuTime {
    /// Each engine's share, by the driver's name for it.
    Engines(BTreeMap<String, u32>),
    /// The driver keeps a sample only of a process that used the card, and had none of this
    /// machine's from the last moment, though it lists its processes on the card.
    NoneSeen,
    NotRead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineShare {
    pub name: String,
    pub time: GpuTime,
    /// The video memory by its daemon's books, which the cap is held to. `None` is no reading.
    pub video: Option<GuestUse>,
    /// The video memory the card's driver charges its processes with, the daemon's own work
    /// included, for per-process drivers (NVIDIA) or Linux guests without a daemon (`fdinfo`).
    /// `None` is no reading.
    pub card_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardShare {
    pub card: OnCard,
    pub name: String,
    pub whole: WholeCard,
    /// The card's daemon published its table of each process's part of the card, with the driver's
    /// samples in it, for a card whose driver counts per process.
    pub per_process: bool,
    pub machines: Vec<MachineShare>,
}

fn setup_card(context: &Context) -> Option<String> {
    let setup = read_setup(context);
    let pci = setup.get("card").and_then(|card| card.get("pci")).and_then(Value::as_str)?;
    Some(pci).filter(|pci| !pci.trim().is_empty()).map(normal_address)
}

/// The card a machine's GPU is on, if it has one.
pub fn card_of(context: &Context, machine: &Machine) -> Option<OnCard> {
    if let Some(maker) = machine.windows_maker().filter(|_| machine.has_gpu()) {
        let pci = machine.windows_card_address().map(normal_address);
        let pci = pci.or_else(|| (maker == GpuMaker::Nvidia).then(|| setup_card(context)).flatten());
        return Some(OnCard { maker, pci });
    }
    if !machine.wants_forwarded_gpu() && !machine.own_linux_gpu() {
        return None;
    }
    Some(match machine.amd_card() {
        Some(pci) => OnCard { maker: linux_maker(context, pci), pci: Some(normal_address(pci)) },
        None => OnCard { maker: GpuMaker::Nvidia, pci: setup_card(context) },
    })
}

/// The record the slot's daemon keeps, if the daemon running in that slot is ours and wrote it.
fn guest_use(context: &Context, slot: u8) -> Option<GuestUse> {
    let slot = slots::number(slot);
    let file = SharedGuestUse::open_to_read(&context.paths.run_folder(slot)).ok()?;
    file.read().filter(|used| is_own_daemon(context, &used.daemon.to_string(), slot))
}

fn client_on_card(client: &Client, card: &OnCard) -> bool {
    match (&client.card, &card.pci) {
        (Some(theirs), Some(ours)) => theirs == ours,
        _ => true,
    }
}

/// The clients of `card` its processes hold. A client that names no card is the card's, as a
/// process here only opens the one it was given.
fn clients(context: &Context, pids: &[u32], card: &OnCard) -> Vec<Client> {
    pids.iter()
        .flat_map(|pid| clients_of(&context.processes, *pid))
        .filter(|client| client_on_card(client, card))
        .collect()
}

/// DRM clients reported directly by the slot's non-dumpable `guesthouse-virgl-worker` over its
/// private `<run>/virgl-stats.sock`, verified by `SO_PEERCRED` against `virgl_pid`.
fn virgl_stats_clients(context: &Context, slot: u8, virgl_pid: u32, card: &OnCard) -> Vec<Client> {
    let Some(slot) = slots::all().find(|known| known.number() == slot) else {
        return Vec::new();
    };
    let path = context.paths.run_folder(slot).join(VIRGL_STATS_SOCKET);
    let Ok((stream, peer_pid)) = own_socket::connect(&path, own_socket::Full::Refuse) else {
        return Vec::new();
    };
    if peer_pid != virgl_pid {
        return Vec::new();
    }
    let _ = stream.set_read_timeout(Some(VIRGL_STATS_TIMEOUT));
    let mut raw = Vec::new();
    if stream.take(MAX_VIRGL_STATS_BYTES).read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    String::from_utf8_lossy(&raw)
        .split("\n\n")
        .filter_map(parse_fdinfo)
        .filter(|client| client_on_card(client, card))
        .collect()
}

fn ppid_of(stat: &str) -> Option<u32> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

fn process_uid(processes: &Path, pid: u32) -> Option<u32> {
    let folder = processes.join(pid.to_string());
    // `/proc/<pid>/status` stays readable and reports the real/effective UID even when a worker
    // marked itself non-dumpable (`PR_SET_DUMPABLE=0`), where `/proc/<pid>` is owned by root.
    if let Ok(status) = fs::read_to_string(folder.join("status"))
        && let Some(line) = status.lines().find(|line| line.starts_with("Uid:"))
        && let Some(euid) = line.split_whitespace().nth(2).and_then(|value| value.parse::<u32>().ok())
    {
        return Some(euid);
    }
    fs::metadata(folder).ok().map(|meta| meta.uid())
}

/// Verified out-of-process Linux GPU workers (`guesthouse-virgl-worker`, `guesthouse-nvfwd-worker`)
/// noted for `slot`, plus live same-UID descendants (including Venus's `virgl_render_server` and
/// its per-context worker grandchildren). Returns `(verified_virgl_pid, all_worker_pids)`.
fn gpu_worker_pids(context: &Context, slot: u8) -> (Option<u32>, Vec<u32>) {
    let Some(slot) = slots::all().find(|known| known.number() == slot) else {
        return (None, Vec::new());
    };
    let notes = context.paths.notes_folder(slot);
    let virgl_pid = verified_noted_pid(&context.processes, &notes.join(VIRGL_PID_FILE));
    let nvfwd_pid = verified_noted_pid(&context.processes, &notes.join(NVFWD_PID_FILE));
    let mut found = Vec::new();
    for pid in virgl_pid.into_iter().chain(nvfwd_pid) {
        if !found.contains(&pid) {
            found.push(pid);
        }
    }
    if found.is_empty() {
        return (virgl_pid, found);
    }

    let mut queue: VecDeque<(u32, Option<u32>, Option<u64>)> = found
        .iter()
        .map(|&pid| {
            let uid = process_uid(&context.processes, pid);
            let started = process_stat::read(context, pid).and_then(|stat| start_time(&stat));
            (pid, uid, started)
        })
        .collect();

    let live: Vec<(u32, u32, Option<u32>, Option<u64>)> = sorted_names(&context.processes)
        .into_iter()
        .filter_map(|name| {
            let pid = name.parse::<u32>().ok()?;
            let stat = process_stat::read(context, pid)?;
            if process_stat::has_ended(Some(&stat)) {
                return None;
            }
            let ppid = ppid_of(&stat)?;
            let uid = process_uid(&context.processes, pid);
            let started = start_time(&stat);
            Some((pid, ppid, uid, started))
        })
        .collect();

    while let Some((parent_pid, parent_uid, parent_started)) = queue.pop_front() {
        for &(pid, ppid, child_uid, child_started) in &live {
            if ppid != parent_pid || found.contains(&pid) {
                continue;
            }
            if parent_uid.is_none() || child_uid != parent_uid {
                continue;
            }
            if let (Some(p_start), Some(c_start)) = (parent_started, child_started)
                && c_start < p_start
            {
                continue;
            }
            if found.len() >= MAX_WORKER_DESCENDANTS {
                return (virgl_pid, found);
            }
            found.push(pid);
            queue.push_back((pid, child_uid, child_started));
        }
    }
    (virgl_pid, found)
}

fn whole(
    context: &Context,
    card: &OnCard,
    machine: &Machine,
    xe_node: Option<&std::path::Path>,
    before_idle_ms: Option<u64>,
    now_idle_ms: Option<u64>,
    elapsed_ms: Option<u64>,
) -> WholeCard {
    match (card.maker, &card.pci) {
        (GpuMaker::Amd, Some(pci)) => whole_card::amd(&context.pci_devices.join(pci)),
        (GpuMaker::Intel, Some(_)) => {
            if xe_node.is_some() {
                whole_card::intel(xe_node, before_idle_ms, now_idle_ms, elapsed_ms)
            } else {
                WholeCard::default()
            }
        }
        (GpuMaker::Nvidia, _) => {
            let snapshot = SharedSnapshot::open_to_read(&sensors_file(context, machine)).ok();
            whole_card::nvidia(snapshot.and_then(|snapshot| snapshot.latest()).as_ref())
        }
        _ => WholeCard::default(),
    }
}

fn card_name(context: &Context, card: &OnCard) -> String {
    let named = card.pci.as_deref().and_then(|pci| render_card(context, card.maker, pci));
    named.map_or_else(|| format!("{} card", card.maker.name()), |found| found.name)
}

/// Looks at each running machine with a GPU, grouped by card. `at` is when, on a clock that only goes
/// forward, and `before` the looks the last call gave back.
pub fn look(context: &Context, running: &[Running], before: &Looks, at: Duration) -> (Vec<CardShare>, Looks) {
    look_with(context, running, before, at, |card| read_table(card.pci.as_deref()))
}

fn client_vram_bytes(clients: &[Client]) -> Option<u64> {
    let unique: BTreeMap<_, _> = clients.iter().map(|client| (client.key(), client.vram_bytes)).collect();
    unique.into_values().flatten().reduce(u64::saturating_add)
}

/// [`look`], with `table` giving the per-process table of a card whose driver counts per process.
/// It's asked once for each such card.
fn look_with(
    context: &Context,
    running: &[Running],
    before: &Looks,
    at: Duration,
    mut table: impl FnMut(&OnCard) -> Option<ProcessTable>,
) -> (Vec<CardShare>, Looks) {
    let mut cards: Vec<CardShare> = Vec::new();
    let mut tables: Vec<(OnCard, Option<ProcessTable>)> = Vec::new();
    let mut looks = Looks::new();
    for one in running {
        let Some(card) = card_of(context, &one.machine) else { continue };
        let video = guest_use(context, one.slot);
        let mut pids: Vec<u32> = video.map(|used| used.daemon).into_iter().chain(one.qemu).collect();
        let (virgl_pid, worker_pids) = gpu_worker_pids(context, one.slot);
        for pid in worker_pids {
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        let mut found_clients = clients(context, &pids, &card);
        if let Some(virgl_pid) = virgl_pid {
            found_clients.extend(virgl_stats_clients(context, one.slot, virgl_pid, &card));
        }
        let now = Look { at, clients: found_clients };
        let engines = before.machines.get(&one.machine.id).and_then(|earlier| shares(earlier, &now));
        let fdinfo_vram = video.is_none().then(|| client_vram_bytes(&now.clients)).flatten();
        looks.machines.insert(one.machine.id.clone(), now);
        let per_process = if card.maker == GpuMaker::Nvidia {
            if !tables.iter().any(|(found, _)| *found == card) {
                tables.push((card.clone(), table(&card)));
            }
            tables.iter().find(|(found, _)| *found == card).map(|(_, table)| table.as_ref())
        } else {
            None
        };
        let (time, card_bytes) = match per_process {
            Some(table) => machine_part(table, &pids),
            None => (engines.map_or(GpuTime::NotRead, GpuTime::Engines), fdinfo_vram),
        };
        let share = MachineShare { name: one.machine.name.clone(), time, video, card_bytes };
        match cards.iter_mut().find(|found| found.card == card) {
            Some(found) => found.machines.push(share),
            None => {
                let (xe_node, before_idle_ms, card_idle_ms, elapsed_ms) = match (card.maker, &card.pci) {
                    (GpuMaker::Intel, Some(pci)) => {
                        if let Some(found) = crate::linux::xe::xe_card(context, pci) {
                            let now_idle_ms = whole_card::intel_idle_ms(&context.pci_devices.join(pci));
                            if let Some(idle_ms) = now_idle_ms {
                                looks.card_idle.insert(pci.clone(), (at, idle_ms));
                            }
                            let earlier = before.card_idle.get(pci);
                            let elapsed =
                                earlier.and_then(|(t, _)| at.checked_sub(*t)).map(|d| d.as_millis() as u64);
                            (Some(found.render_node), earlier.map(|(_, ms)| *ms), now_idle_ms, elapsed)
                        } else {
                            (None, None, None, None)
                        }
                    }
                    _ => (None, None, None, None),
                };
                cards.push(CardShare {
                    name: card_name(context, &card),
                    whole: whole(
                        context,
                        &card,
                        &one.machine,
                        xe_node.as_deref(),
                        before_idle_ms,
                        card_idle_ms,
                        elapsed_ms,
                    ),
                    per_process: per_process.flatten().is_some_and(|table| table.samples_read),
                    card,
                    machines: vec![share],
                });
            }
        }
    }
    (cards, looks)
}

#[cfg(test)]
mod tests {
    use super::super::fdinfo::tests::AMDGPU;
    use super::*;
    use crate::machine::Kind;
    use crate::processes::stand_in::fake_process;
    use crate::testing::{Scratch, scratch_context};
    use std::fs;

    const CARD: &str = "0000:14:00.0";
    const DAEMON: u32 = 700;
    const QEMU: u32 = 600;

    fn amd_machine() -> Machine {
        let mut machine = Machine::new("w", "Work", "/d", "/v");
        machine.kind = Kind::Windows;
        machine.use_windows_card(GpuMaker::Amd, CARD);
        machine
    }

    /// A daemon of ours in slot 0 with one client, and its record.
    fn running_daemon(context: &Context, client: &str, video: u64) {
        let program = context.paths.binary("guesthouse-daemon").display().to_string();
        let base = context.paths.runtime.display().to_string();
        fake_process(
            context,
            DAEMON,
            &[&program, &base],
            &["GUESTHOUSE_SLOT=0"],
            "/memfd:gpupv-ram (deleted)",
        );
        let descriptors = context.processes.join(DAEMON.to_string()).join("fdinfo");
        fs::create_dir_all(&descriptors).unwrap();
        fs::write(descriptors.join("12"), client).unwrap();
        let run = context.paths.run_folder(slots::first());
        fs::create_dir_all(&run).unwrap();
        let used =
            GuestUse { daemon: DAEMON, video_bytes: video, spilled_bytes: 0, cap_bytes: Some(4 << 30) };
        SharedGuestUse::open(&run).unwrap().publish(&used);
    }

    fn running(machine: Machine) -> Vec<Running> {
        vec![Running { machine, slot: 0, qemu: Some(QEMU) }]
    }

    #[test]
    fn a_machine_on_an_amd_card_has_its_engines_and_its_books() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        scratch.write(&format!("pci/{CARD}/gpu_busy_percent"), "99\n");
        running_daemon(&context, AMDGPU, 1 << 30);
        let at = Duration::from_secs(10);
        let (first, looks) = look(&context, &running(amd_machine()), &Looks::new(), at);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].whole.load_percent, Some(99));
        assert_eq!(first[0].machines[0].time, GpuTime::NotRead, "one look is no share yet");
        assert_eq!(first[0].machines[0].video.unwrap().video_bytes, 1 << 30);
        let busier = AMDGPU.replace("4671345800 ns", "5171345800 ns");
        running_daemon(&context, &busier, 1 << 30);
        let (second, _) = look(&context, &running(amd_machine()), &looks, at + Duration::from_secs(1));
        let GpuTime::Engines(engines) = &second[0].machines[0].time else { panic!("no engines") };
        assert_eq!((engines["gfx"], engines["dma"]), (50, 0));
        assert!(!second[0].per_process && second[0].machines[0].card_bytes.is_none());
    }

    #[test]
    fn a_record_left_by_a_daemon_that_has_gone_is_no_reading() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        running_daemon(&context, AMDGPU, 1 << 30);
        fs::remove_dir_all(context.processes.join(DAEMON.to_string())).unwrap();
        let (cards, _) = look(&context, &running(amd_machine()), &Looks::new(), Duration::ZERO);
        assert_eq!(cards[0].machines[0].video, None);
    }

    #[test]
    fn a_client_of_another_card_is_not_this_ones() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        running_daemon(&context, &AMDGPU.replace(CARD, "0000:03:00.0"), 0);
        let card = card_of(&context, &amd_machine()).unwrap();
        assert!(clients(&context, &[DAEMON], &card).is_empty());
    }

    #[test]
    fn a_machine_without_a_gpu_is_not_on_a_card() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut plain = Machine::new("p", "Plain", "/d", "/v");
        plain.kind = Kind::Plain;
        assert_eq!(card_of(&context, &plain), None);
        let (cards, looks) = look(&context, &running(plain), &Looks::new(), Duration::ZERO);
        assert!(cards.is_empty() && looks.is_empty());
    }

    #[test]
    fn an_nvidia_machine_with_no_address_is_on_setups_card() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut machine = Machine::new("n", "Games", "/d", "/v");
        machine.kind = Kind::Windows;
        let card = serde_json::json!({"card": {"pci": "0000:01:00.0"}});
        crate::settings::write_setup(&context, card.as_object().cloned().unwrap()).unwrap();
        assert_eq!(
            card_of(&context, &machine),
            Some(OnCard { maker: GpuMaker::Nvidia, pci: Some("0000:01:00.0".to_owned()) })
        );
    }

    fn nvidia_machines(context: &Context) -> (Machine, Machine) {
        let card = serde_json::json!({"card": {"pci": "0000:01:00.0"}});
        crate::settings::write_setup(context, card.as_object().cloned().unwrap()).unwrap();
        let mut windows = Machine::new("n", "Games", "/d", "/v");
        windows.kind = Kind::Windows;
        let mut ubuntu = Machine::new("u", "Ubuntu", "/d", "/v");
        ubuntu.kind = Kind::Linux;
        ubuntu.gpu_preview = true;
        (windows, ubuntu)
    }

    /// The measured table, with this test's daemon in place of the real one, and a Linux guest's QEMU.
    fn nvidia_table() -> ProcessTable {
        use guesthouse_sensors::card_processes::{Process, Use};
        let mut table = super::super::process_table::tests::measured(false);
        table.processes[0].pid = DAEMON;
        let used = Some(Use { sm: 30, encoder: 0, decoder: 4 });
        table.processes.push(Process { pid: LINUX_QEMU, used, bytes: Some(1 << 30) });
        table
    }

    const LINUX_QEMU: u32 = 601;

    #[test]
    fn machines_on_an_nvidia_card_are_their_processes_in_its_table() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (windows, ubuntu) = nvidia_machines(&context);
        running_daemon(&context, AMDGPU, 778_764_288);
        let running = vec![
            Running { machine: windows, slot: 0, qemu: Some(QEMU) },
            Running { machine: ubuntu, slot: 1, qemu: Some(LINUX_QEMU) },
        ];
        let mut asked = 0;
        let table = |card: &OnCard| {
            asked += 1;
            assert_eq!(card.pci.as_deref(), Some("0000:01:00.0"));
            Some(nvidia_table())
        };
        let (cards, _) = look_with(&context, &running, &Looks::new(), Duration::ZERO, table);
        assert_eq!(asked, 1, "one table for the card");
        assert_eq!(cards.len(), 1);
        assert!(cards[0].per_process);
        let (games, linux) = (&cards[0].machines[0], &cards[0].machines[1]);
        let GpuTime::Engines(engines) = &games.time else { panic!("no time") };
        assert_eq!((engines["sm"], engines["enc"], engines["dec"]), (12, 0, 0), "from the first look");
        assert_eq!(games.video.unwrap().video_bytes, 778_764_288);
        assert_eq!(games.card_bytes, Some(1848 << 20));
        let GpuTime::Engines(engines) = &linux.time else { panic!("no time") };
        assert_eq!((engines["sm"], engines["dec"]), (30, 4));
        assert_eq!((linux.video, linux.card_bytes), (None, Some(1 << 30)));
    }

    #[test]
    fn an_nvidia_card_with_no_table_reads_no_machines_time() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (windows, _) = nvidia_machines(&context);
        running_daemon(&context, AMDGPU, 1 << 30);
        let (cards, _) =
            look_with(&context, &running(windows.clone()), &Looks::new(), Duration::ZERO, |_| None);
        assert!(!cards[0].per_process);
        assert_eq!(cards[0].machines[0].time, GpuTime::NotRead);
        assert_eq!(cards[0].machines[0].card_bytes, None);
        assert_eq!(cards[0].machines[0].video.unwrap().video_bytes, 1 << 30, "its books still count");
        // A table whose samples couldn't be read still has the driver's count, but no time.
        let unread = ProcessTable { samples_read: false, ..nvidia_table() };
        let (cards, _) =
            look_with(&context, &running(windows), &Looks::new(), Duration::ZERO, |_| Some(unread.clone()));
        assert!(!cards[0].per_process, "the card's note doesn't claim a sample");
        assert_eq!(cards[0].machines[0].time, GpuTime::NotRead);
        assert_eq!(cards[0].machines[0].card_bytes, Some(1848 << 20));
    }

    #[test]
    fn an_intel_linux_guest_reads_gt_load_and_fdinfo_vram() {
        use super::super::fdinfo::tests::XE;
        use crate::linux::amd::stand_in::fake_render_node;
        use crate::linux::xe::stand_in::fake_driver;
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.drm_class = scratch.path("drm");
        let pci = "0000:03:00.0";
        fake_render_node(&scratch, 128, pci, "0x8086", 0xe20b);
        fake_driver(&scratch, pci, "xe");
        scratch.write(&format!("pci/{pci}/tile0/gt0/gtidle/idle_residency_ms"), "1000\n");

        let mut machine = Machine::new("u", "Ubuntu", "/d", "/v");
        machine.kind = Kind::Linux;
        machine.amd_gpu = pci.to_owned();

        let descriptors = context.processes.join(QEMU.to_string()).join("fdinfo");
        fs::create_dir_all(&descriptors).unwrap();
        fs::write(descriptors.join("12"), XE).unwrap();

        let at = Duration::from_secs(10);
        let run = vec![Running { machine: machine.clone(), slot: 0, qemu: Some(QEMU) }];
        let (first, looks) = look(&context, &run, &Looks::new(), at);
        assert_eq!(first[0].whole.load_percent, None, "first look has no idle delta yet");
        assert_eq!(first[0].machines[0].card_bytes, Some(40_960 << 10));

        // 200 ms idle in 1000 ms elapsed => 80% busy; rcs cycles grew by 250M / 1000M = 25%.
        scratch.write(&format!("pci/{pci}/tile0/gt0/gtidle/idle_residency_ms"), "1200\n");
        let busier = XE.replace("28257900", "278257900").replace("7655183225", "8655183225");
        fs::write(descriptors.join("12"), busier).unwrap();
        let (second, looks) = look(&context, &run, &looks, at + Duration::from_secs(1));
        assert_eq!(second[0].whole.load_percent, Some(80));
        let GpuTime::Engines(engines) = &second[0].machines[0].time else { panic!("no engines") };
        assert_eq!(engines["rcs"], 25);
        assert_eq!(second[0].machines[0].card_bytes, Some(40_960 << 10));

        // A newly started second VM listed first on the same card keeps the card's load continuous.
        let mut second_vm = Machine::new("w2", "Windows", "/d", "/v");
        second_vm.kind = Kind::Windows;
        second_vm.use_windows_card(GpuMaker::Intel, pci);
        scratch.write(&format!("pci/{pci}/tile0/gt0/gtidle/idle_residency_ms"), "1400\n");
        let two_vms = vec![
            Running { machine: second_vm, slot: 1, qemu: Some(601) },
            Running { machine, slot: 0, qemu: Some(QEMU) },
        ];
        let (third, _) = look(&context, &two_vms, &looks, at + Duration::from_secs(2));
        assert_eq!(third[0].whole.load_percent, Some(80));
    }

    #[test]
    fn an_amd_linux_guest_reads_fdinfo_vram() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        scratch.write(&format!("pci/{CARD}/gpu_busy_percent"), "40\n");
        let mut machine = Machine::new("u", "Ubuntu", "/d", "/v");
        machine.kind = Kind::Linux;
        machine.amd_gpu = CARD.to_owned();
        let descriptors = context.processes.join(QEMU.to_string()).join("fdinfo");
        fs::create_dir_all(&descriptors).unwrap();
        fs::write(descriptors.join("12"), AMDGPU).unwrap();
        let (cards, _) = look(&context, &running(machine), &Looks::new(), Duration::from_secs(1));
        assert_eq!(cards[0].machines[0].video, None);
        assert_eq!(cards[0].machines[0].card_bytes, Some(110_504 << 10));
    }

    #[test]
    fn an_i915_intel_card_does_not_read_xe_idle_or_vram() {
        use crate::linux::amd::stand_in::fake_render_node;
        use crate::linux::xe::stand_in::fake_driver;
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.drm_class = scratch.path("drm");
        let pci = "0000:00:02.0";
        fake_render_node(&scratch, 128, pci, "0x8086", 0x9a49);
        fake_driver(&scratch, pci, "i915");
        scratch.write(&format!("pci/{pci}/tile0/gt0/gtidle/idle_residency_ms"), "1000\n");
        let mut machine = Machine::new("w", "Windows", "/d", "/v");
        machine.kind = Kind::Windows;
        machine.use_windows_card(GpuMaker::Intel, pci);
        let (first, looks) = look(&context, &running(machine.clone()), &Looks::new(), Duration::from_secs(1));
        assert!(looks.card_idle.is_empty());
        assert_eq!(first[0].whole, WholeCard::default());
        scratch.write(&format!("pci/{pci}/tile0/gt0/gtidle/idle_residency_ms"), "1200\n");
        let (second, looks) = look(&context, &running(machine), &looks, Duration::from_secs(2));
        assert!(looks.card_idle.is_empty());
        assert_eq!(second[0].whole, WholeCard::default());
    }

    fn write_proc_with_ppid(context: &Context, pid: u32, ppid: u32, started: u64, uid: u32) {
        let folder = context.processes.join(pid.to_string());
        fs::create_dir_all(&folder).unwrap();
        let stat =
            format!("{pid} (worker) S {ppid} {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {started} 1 2");
        fs::write(folder.join("stat"), stat).unwrap();
        fs::write(folder.join("status"), format!("Name:\tworker\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"))
            .unwrap();
    }

    #[test]
    fn native_virgl_worker_and_its_venus_child_supply_fdinfo_load_and_vram() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        scratch.write(&format!("pci/{CARD}/gpu_busy_percent"), "55\n");

        let mut machine = Machine::new("lin-amd", "Linux AMD", "/d", "/v");
        machine.kind = Kind::Plain;
        machine.linux_gpu = true;
        machine.amd_gpu = CARD.to_owned();

        let virgl_pid = 810;
        let venus_child = 811;
        let other_uid_child = 812;
        write_proc_with_ppid(&context, virgl_pid, 1, 500, 1000);
        write_proc_with_ppid(&context, venus_child, virgl_pid, 505, 1000);
        write_proc_with_ppid(&context, other_uid_child, virgl_pid, 506, 2000);

        let notes = context.paths.notes_folder(slots::first());
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join(VIRGL_PID_FILE), format!("{virgl_pid} 500\n")).unwrap();

        // The VMM itself (`QEMU`) opens no DRM node; the Venus child holds the amdgpu client.
        let child_fdinfo = context.processes.join(venus_child.to_string()).join("fdinfo");
        fs::create_dir_all(&child_fdinfo).unwrap();
        fs::write(child_fdinfo.join("9"), AMDGPU).unwrap();
        // A child of another UID must be ignored.
        let foreign_fdinfo = context.processes.join(other_uid_child.to_string()).join("fdinfo");
        fs::create_dir_all(&foreign_fdinfo).unwrap();
        fs::write(foreign_fdinfo.join("9"), AMDGPU.replace("3162", "9999")).unwrap();

        let at = Duration::from_secs(10);
        let (first, looks) = look(&context, &running(machine.clone()), &Looks::new(), at);
        assert_eq!(first[0].machines[0].card_bytes, Some(110_504 << 10));

        let busier = AMDGPU.replace("4671345800 ns", "5171345800 ns");
        fs::write(child_fdinfo.join("9"), busier).unwrap();
        let (second, _) = look(&context, &running(machine), &looks, at + Duration::from_secs(1));
        let GpuTime::Engines(engines) = &second[0].machines[0].time else { panic!("expected engines") };
        assert_eq!(engines["gfx"], 50);
        assert_eq!(second[0].machines[0].card_bytes, Some(110_504 << 10));
    }

    #[test]
    fn native_nvfwd_worker_is_matched_in_nvidia_process_table() {
        use guesthouse_sensors::card_processes::{Process, Use};

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (_, ubuntu) = nvidia_machines(&context);

        let nvfwd_pid = 910;
        write_proc_with_ppid(&context, nvfwd_pid, 1, 700, 1000);
        let notes = context.paths.notes_folder(slots::number(1));
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join(NVFWD_PID_FILE), format!("{nvfwd_pid} 700\n")).unwrap();

        let mut table = super::super::process_table::tests::measured(false);
        table.processes.push(Process {
            pid: nvfwd_pid,
            used: Some(Use { sm: 42, encoder: 5, decoder: 0 }),
            bytes: Some(2 << 30),
        });

        let run = vec![Running { machine: ubuntu, slot: 1, qemu: Some(QEMU) }];
        let (cards, _) = look_with(&context, &run, &Looks::new(), Duration::ZERO, |_| Some(table.clone()));
        let GpuTime::Engines(engines) = &cards[0].machines[0].time else { panic!("expected engines") };
        assert_eq!((engines["sm"], engines["enc"]), (42, 5));
        assert_eq!(cards[0].machines[0].card_bytes, Some(2 << 30));
    }

    #[test]
    fn native_virgl_stats_socket_and_venus_grandchild_supply_load_and_vram() {
        use crate::native_vmm::VIRGL_STATS_SOCKET;
        use std::io::Write;
        use std::os::unix::net::UnixListener;

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        scratch.write(&format!("pci/{CARD}/gpu_busy_percent"), "60\n");

        let mut machine = Machine::new("lin-amd-stats", "Linux AMD Stats", "/d", "/v");
        machine.kind = Kind::Plain;
        machine.linux_gpu = true;
        machine.amd_gpu = CARD.to_owned();

        // 1. Worker whose `/proc/<pid>/fdinfo` is missing/unreadable (non-dumpable) serves fdinfo
        //    over `<run>/virgl-stats.sock`. Use this test's own PID so `SO_PEERCRED` matches.
        let worker_pid = std::process::id();
        write_proc_with_ppid(&context, worker_pid, 1, 500, 1000);
        let notes = context.paths.notes_folder(slots::first());
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join(VIRGL_PID_FILE), format!("{worker_pid} 500\n")).unwrap();

        let run_dir = context.paths.run_folder(slots::first());
        fs::create_dir_all(&run_dir).unwrap();
        let listener = UnixListener::bind(run_dir.join(VIRGL_STATS_SOCKET)).unwrap();
        let busier = AMDGPU.replace("4671345800 ns", "5171345800 ns");
        let server = std::thread::spawn(move || {
            for payload in [AMDGPU.to_owned(), busier] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.write_all(payload.as_bytes()).unwrap();
            }
        });

        let at = Duration::from_secs(10);
        let (first, looks) = look(&context, &running(machine.clone()), &Looks::new(), at);
        assert_eq!(first[0].machines[0].card_bytes, Some(110_504 << 10));
        let (second, _) = look(&context, &running(machine.clone()), &looks, at + Duration::from_secs(1));
        let GpuTime::Engines(engines) = &second[0].machines[0].time else {
            panic!("expected engines from virgl stats socket, got: {:?}", second[0].machines[0].time);
        };
        assert_eq!(engines["gfx"], 50);
        assert_eq!(second[0].machines[0].card_bytes, Some(110_504 << 10));
        server.join().unwrap();

        // 2. Venus grandchild under `virgl_render_server` holds the card while worker and server do not.
        let _ = fs::remove_file(run_dir.join(VIRGL_STATS_SOCKET));
        let virgl_pid = 820;
        let render_server = 821;
        let venus_worker = 822;
        let foreign_grandchild = 823;
        let stale_grandchild = 824;
        write_proc_with_ppid(&context, virgl_pid, 1, 500, 1000);
        write_proc_with_ppid(&context, render_server, virgl_pid, 505, 1000);
        write_proc_with_ppid(&context, venus_worker, render_server, 510, 1000);
        write_proc_with_ppid(&context, foreign_grandchild, render_server, 511, 2000);
        write_proc_with_ppid(&context, stale_grandchild, render_server, 504, 1000);
        fs::write(notes.join(VIRGL_PID_FILE), format!("{virgl_pid} 500\n")).unwrap();

        let worker_fdinfo = context.processes.join(venus_worker.to_string()).join("fdinfo");
        fs::create_dir_all(&worker_fdinfo).unwrap();
        fs::write(worker_fdinfo.join("11"), AMDGPU).unwrap();
        for bad in [foreign_grandchild, stale_grandchild] {
            let dir = context.processes.join(bad.to_string()).join("fdinfo");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("11"), AMDGPU.replace("3162", &bad.to_string())).unwrap();
        }

        let (first, looks) = look(&context, &running(machine.clone()), &Looks::new(), at);
        assert_eq!(first[0].machines[0].card_bytes, Some(110_504 << 10));
        let busier = AMDGPU.replace("4671345800 ns", "5171345800 ns");
        fs::write(worker_fdinfo.join("11"), busier).unwrap();
        let (second, _) = look(&context, &running(machine), &looks, at + Duration::from_secs(1));
        let GpuTime::Engines(engines) = &second[0].machines[0].time else {
            panic!("expected engines from Venus grandchild, got: {:?}", second[0].machines[0].time);
        };
        assert_eq!(engines["gfx"], 50);
        assert_eq!(second[0].machines[0].card_bytes, Some(110_504 << 10));
    }
}
