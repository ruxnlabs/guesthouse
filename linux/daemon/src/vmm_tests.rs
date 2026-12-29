//! Both ends of the sockets against each other: this daemon, and the relays of Guesthouse's own VMM.
//! Each end stops reading at times. Neither may do so while the other can only go on once it reads.

use crate::ports::{Connection, Port, write_or_close};
use crate::router::{Channel, Router};
use crate::server::Server;
use guesthouse_backend::{Backend, WINDOW_SIZE};
use guesthouse_backend_standin::{SparseMemory, StandIn};
use guesthouse_core::{Config, GUEST_RANGE_GRAIN, MemoryLimits, Session, WINDOW_RESTORED_EVENT};
use guesthouse_messages::Command;
use guesthouse_messages::wire::set_u32;
use guesthouse_transport::{FrameFlags, FrameHeader, FrameKind, HEADER_SIZE};
use guesthouse_vmm::FakeStage2Mapper;
use guesthouse_vmm::devices::gpupv::{GpupvChannelConfig, GpupvChannelDevice, GpupvIomemWindow};
use guesthouse_vmm::devices::vmbus::{InMemoryVmbusChannel, VmbusDevice, VmbusPacket, VmbusPacketKind};
use std::io::Read;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{env, fs, process};

const WANTS_ANSWER: u16 = 1;
/// The window restore event, whose number the core keeps to itself.
const WINDOW_RESTORE_EVENT: u16 = 0xf012;
/// Far longer than any of this takes, and what a test that hangs waits for.
const LONG: Duration = Duration::from_secs(60);
/// Long enough for both ends to take all they will while the guest takes nothing.
const FILLED: Duration = Duration::from_millis(500);

fn folder(name: &str) -> PathBuf {
    let folder = env::temp_dir().join(format!("guesthouse-vmm-tests-{}-{name}", process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn message(command: Command, size: usize) -> Vec<u8> {
    let mut bytes = vec![0; size];
    set_u32(&mut bytes, 16, command.to_wire());
    bytes
}

/// One channel as the guest has it.
struct Guest {
    device: Arc<GpupvChannelDevice>,
    ring: Arc<InMemoryVmbusChannel>,
}

impl Guest {
    fn new(device: Arc<GpupvChannelDevice>) -> Self {
        Self { device, ring: InMemoryVmbusChannel::new(1, 1 << 20) }
    }

    fn open(&mut self) {
        self.ring = InMemoryVmbusChannel::new(1, 1 << 20);
        self.device.on_open(self.ring.handle(), &[0; 120]).unwrap();
    }

    fn send(&self, flags: u16, transaction_id: u64, payload: &[u8]) {
        let kind = VmbusPacketKind::Inband;
        self.ring.push_from_guest(VmbusPacket {
            kind,
            flags,
            transaction_id,
            ranges: vec![],
            payload: payload.to_vec(),
        });
    }

    fn kick(&self) {
        self.device.on_notify(&self.ring.handle());
    }

    fn receive(&self) -> VmbusPacket {
        let started = Instant::now();
        loop {
            if let Some(packet) = self.ring.pop_to_guest() {
                self.kick();
                return packet;
            }
            assert!(started.elapsed() < LONG, "nothing comes any more");
            thread::sleep(Duration::from_micros(50));
        }
    }

    fn take_answers(&self, transactions: std::ops::Range<u64>) {
        for transaction in transactions {
            let packet = self.receive();
            assert_eq!((packet.kind, packet.transaction_id), (VmbusPacketKind::Completion, transaction));
        }
    }
}

/// The daemon on its thread, with both relays connected to it.
struct Machine {
    global: Guest,
    vgpu: Guest,
    stop: Arc<AtomicBool>,
    daemon: Option<JoinHandle<()>>,
    folder: PathBuf,
}

impl Machine {
    fn start(name: &str) -> Self {
        let folder = folder(name);
        let stop = Arc::new(AtomicBool::new(false));
        let (run_folder, ended) = (folder.clone(), stop.clone());
        let daemon = thread::spawn(move || {
            let backend = StandIn::new();
            let limits = MemoryLimits::new(backend.facts(), None, 1 << 30);
            let session = Session::new(backend, SparseMemory::new(1 << 41), Config::new(limits));
            let mut server = Server::bind(&run_folder, Router::new(session)).unwrap();
            while !ended.load(Ordering::Relaxed) {
                server.step(Some(Duration::from_millis(5))).unwrap();
            }
        });
        let connect = |config| {
            let device = GpupvChannelDevice::connect_deferred(config, None).unwrap();
            device.start_worker().unwrap();
            Guest::new(device)
        };
        let global = connect(GpupvChannelConfig::global(folder.join("global.sock")));
        let vgpu = connect(GpupvChannelConfig::vgpu(folder.join("vgpu.sock")));
        Self { global, vgpu, stop, daemon: Some(daemon), folder }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        // The daemon may be in a send, which ends with the connections.
        self.stop.store(true, Ordering::Relaxed);
        self.global.device.shutdown();
        self.vgpu.device.shutdown();
        let ended = self.daemon.take().unwrap().join();
        let _ = fs::remove_dir_all(&self.folder);
        if !thread::panicking() {
            ended.unwrap();
        }
    }
}

/// The second channel opens only once the daemon waits for room on the first, so it hears of that
/// after all the second one sends.
#[test]
fn a_guest_that_takes_its_answers_late_gets_every_one_on_both_channels() {
    const REQUESTS: u64 = 300;
    let mut machine = Machine::start("late");
    let request = message(Command::CreateContext, 256 << 10);
    for channel in [&mut machine.global, &mut machine.vgpu] {
        channel.open();
        (0..REQUESTS).for_each(|transaction| channel.send(WANTS_ANSWER, transaction, &request));
        channel.kick();
        thread::sleep(FILLED);
    }
    thread::scope(|scope| {
        for channel in [&machine.global, &machine.vgpu] {
            scope.spawn(move || channel.take_answers(0..REQUESTS));
        }
    });
}

/// The daemon answers all it was sent before it hears of the reset, with far more than it was sent.
#[test]
fn a_reset_with_every_buffer_full_comes_to_rest_and_the_next_guest_is_served() {
    const ENTRIES: usize = 1800;
    const REQUESTS: u64 = 1500;
    let mut machine = Machine::start("reset");
    let mut request = message(Command::CreateAllocation, 0x40 + 12 * ENTRIES);
    set_u32(&mut request, 0x28, ENTRIES as u32);
    for channel in [&mut machine.global, &mut machine.vgpu] {
        channel.open();
        (0..REQUESTS).for_each(|transaction| channel.send(WANTS_ANSWER, transaction, &request));
        channel.kick();
    }
    thread::sleep(FILLED);
    for channel in [&machine.global, &machine.vgpu] {
        channel.device.on_reset();
    }
    for channel in [&machine.global, &machine.vgpu] {
        channel.device.wait_at_rest(Instant::now() + LONG, || false).unwrap();
    }
    for channel in [&mut machine.global, &mut machine.vgpu] {
        channel.open();
        channel.send(WANTS_ANSWER, 7, &message(Command::OpenAdapter, 0x20));
        channel.kick();
        channel.take_answers(7..8);
    }
}

/// The daemon gives back every range of the window in one go, while the VMM's queue for it is as full
/// as the guest can make it and it reads nothing.
#[test]
fn the_daemon_can_ask_for_every_range_of_the_window_with_all_buffers_full() {
    const PACKETS: usize = 8;
    const PACKET: usize = 4 << 20;
    // The stand-in for the machine's mapping has 40 bits of addresses.
    const BASE: u64 = 4 << 30;
    let ranges = WINDOW_SIZE / GUEST_RANGE_GRAIN;
    let folder = folder("ranges");
    let file = guesthouse_vmm::os::create_guest_ram_fd(WINDOW_SIZE as usize).unwrap();
    let mapper = Arc::new(FakeStage2Mapper::new());
    let window = GpupvIomemWindow::from_sealed_memfd(file, BASE, WINDOW_SIZE as usize, mapper).unwrap();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let config = GpupvChannelConfig::vgpu("vgpu.sock".into());
    let device = GpupvChannelDevice::from_stream_deferred(theirs, config, Some(window)).unwrap();
    device.start_worker().unwrap();
    let mut guest = Guest::new(device);
    guest.open();
    (0..PACKETS).for_each(|_| guest.send(0, 0, &[7; PACKET]));
    guest.kick();
    thread::sleep(FILLED);

    let listener = UnixListener::bind(folder.join("port.sock")).unwrap();
    let mut connection = Connection::new(ours);
    connection.never_waits = true;
    let mut port = Port::new(Channel::Vgpu, listener);
    port.connection = Some(connection);
    let (done, sent) = mpsc::channel();
    thread::spawn(move || {
        let mut ports = [port];
        let mut restore = FrameHeader {
            payload_len: 16,
            kind: FrameKind::Other(WINDOW_RESTORE_EVENT),
            flags: FrameFlags::default(),
            transaction: 0,
        }
        .encode()
        .to_vec();
        restore.extend([0; 8]);
        restore.extend(GUEST_RANGE_GRAIN.to_le_bytes());
        for range in 0..ranges {
            let address = BASE + range * GUEST_RANGE_GRAIN;
            restore[HEADER_SIZE..HEADER_SIZE + 8].copy_from_slice(&address.to_le_bytes());
            write_or_close(&mut ports, 0, &restore, None);
        }
        let last = [&FrameHeader::host_message(4).encode()[..], b"last"].concat();
        write_or_close(&mut ports, 0, &last, None);
        let [port] = ports;
        done.send(port.connection.expect("the connection holds").stream).unwrap();
    });
    let mut daemon = sent.recv_timeout(LONG).expect("the daemon gets all of it out");
    assert_eq!(guest.receive().payload, b"last");

    // Now the daemon reads, and finds all the packets and an answer for each range.
    daemon.set_read_timeout(Some(LONG)).unwrap();
    let mut frames = guesthouse_transport::FrameStream::new();
    let (mut packets, mut answers) = (0, 0);
    while packets < PACKETS || answers < ranges {
        assert_ne!(frames.fill_from(&mut daemon.by_ref()).unwrap(), 0);
        while let Some(frame) = frames.next_frame() {
            match frame.header.kind {
                FrameKind::Inband => packets += 1,
                FrameKind::Other(WINDOW_RESTORED_EVENT) => {
                    let address = BASE + answers * GUEST_RANGE_GRAIN;
                    assert_eq!(frame.payload, address.to_le_bytes(), "in order");
                    answers += 1;
                }
                kind => assert_eq!(kind, FrameKind::ChannelOpened),
            }
        }
    }
    fs::remove_dir_all(folder).unwrap();
}

/// What the session's limit on them counts with (`window_locks_within`): two mappings for each.
#[test]
fn a_range_that_holds_video_memory_takes_the_vmm_two_mappings_at_most() {
    const LOCKS: u64 = 64;
    const BASE: u64 = 4 << 30;
    const PAGE: u64 = 4096;
    let size = (LOCKS + 1) * GUEST_RANGE_GRAIN;
    let memory = |size: u64| guesthouse_vmm::os::create_guest_ram_fd(size as usize).unwrap();
    let mapper = Arc::new(FakeStage2Mapper::new());
    let window = GpupvIomemWindow::from_sealed_memfd(memory(size), BASE, size as usize, mapper.clone());
    let window = window.unwrap();
    let start = mapper.mappings()[0].0 as u64;
    let mappings = || {
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        let starts =
            maps.lines().map(|line| u64::from_str_radix(line.split('-').next().unwrap(), 16).unwrap());
        starts.filter(|at| (start..start + size).contains(at)).count() as u64
    };
    // The smallest there are, which leave the most of the window between them.
    let places: Vec<u64> = (0..LOCKS).map(|lock| BASE + lock * GUEST_RANGE_GRAIN).collect();
    let before = mappings();
    for &at in &places {
        window.map_dmabuf(at, PAGE, &memory(PAGE)).unwrap();
    }
    let taken = mappings() - before;
    assert!((LOCKS..=2 * LOCKS).contains(&taken), "{taken} mappings for {LOCKS}");
    for &at in &places {
        window.restore_window(at, PAGE).unwrap();
    }
    assert_eq!(mappings(), before, "and gives them back");
}
