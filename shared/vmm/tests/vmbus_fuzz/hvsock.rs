// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for Hyper-V dynamic sockets (`HvSocket`) over `VmbusBridge`.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use guesthouse_vmm::devices::hvsock::{HvSocket, Service, Stream as HvStream, Work as HvWork};
use guesthouse_vmm::devices::vmbus::{
    HV_X64_MSR_EOM, HVCALL_POST_MESSAGE, HypercallInfo, MAX_DYNAMIC_CHANNELS, SocketProvider, SynicBackend,
    SynicMsrUpdate, VMBUS_VERSION_WIN10, VMBUS_VERSION_WIN10_V4_1, VMBUS_VERSION_WIN10_V5,
    VMBUS_VERSION_WIN10_V5_3, VmbusBridge, VmbusDevice, VmbusExitHandler, VmbusGuid,
};
use guesthouse_vmm::mem::GuestMemory;

use crate::{
    DEFAULT_ROUNDS, DEFAULT_SEED, FuzzSynic, MutatorControl, POST_GPA, RX_GPA, Rng, TX_GPA, drain_rx_ring,
    post_msg, setting, signal_relid, spawn_controlled_mutator, try_push_tx_packet, write_valid_inband_packet,
};

struct MemStream {
    input: VecDeque<u8>,
    eof: bool,
    output: Vec<u8>,
    tx_bytes: Arc<AtomicU64>,
    rx_bytes: Arc<AtomicU64>,
}

impl MemStream {
    fn new(tx_bytes: Arc<AtomicU64>, rx_bytes: Arc<AtomicU64>) -> Self {
        Self { input: VecDeque::new(), eof: false, output: Vec::new(), tx_bytes, rx_bytes }
    }
}

impl Read for MemStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.input.is_empty() && !self.eof {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = self.input.read(buf)?;
        if n > 0 {
            self.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(n)
    }
}

impl Write for MemStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx_bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
        if self.output.len() < 4096 {
            let take = buf.len().min(4096 - self.output.len());
            self.output.extend_from_slice(&buf[..take]);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl HvStream for MemStream {
    fn shutdown_write(&self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct FuzzSocketProvider {
    live: Mutex<Vec<(Arc<HvSocket>, MemStream)>>,
    connect_offers: AtomicU64,
    tx_bytes: Arc<AtomicU64>,
    rx_bytes: Arc<AtomicU64>,
}

impl FuzzSocketProvider {
    fn add_host_offer(&self, service: Service, endpoint: VmbusGuid) -> Option<Arc<HvSocket>> {
        let mut live = self.live.lock().unwrap();
        live.retain(|(dev, _)| !dev.is_closed());
        if live.len() >= MAX_DYNAMIC_CHANNELS {
            return None;
        }
        let dev = Arc::new(HvSocket::new(service, endpoint, || {}));
        live.push((Arc::clone(&dev), MemStream::new(Arc::clone(&self.tx_bytes), Arc::clone(&self.rx_bytes))));
        Some(dev)
    }

    fn service_all(&self, bridge: &VmbusBridge, rng: &mut Rng, allow_eof: bool) {
        let mut rescinded = Vec::new();
        {
            let mut live = self.live.lock().unwrap();
            live.retain_mut(|(dev, stream)| {
                if dev.is_closed() {
                    return false;
                }
                if stream.input.len() < 64 && rng.range(2) == 0 {
                    for _ in 0..8 {
                        stream.input.push_back(rng.next() as u8);
                    }
                }
                if allow_eof && rng.range(128) == 0 {
                    stream.eof = true;
                }
                match dev.service(stream) {
                    Ok(HvWork::Closed | HvWork::Truncated) | Err(_) => {
                        rescinded.push(Arc::clone(dev) as Arc<dyn VmbusDevice>);
                        false
                    }
                    Ok(_) => true,
                }
            });
            assert!(live.len() <= MAX_DYNAMIC_CHANNELS);
        }
        for dev in rescinded {
            bridge.rescind_dynamic(&dev);
        }
    }
}

impl SocketProvider for FuzzSocketProvider {
    fn connect(&self, service: VmbusGuid, endpoint: VmbusGuid) -> Option<Arc<dyn VmbusDevice>> {
        if service != Service::Share.id() {
            return None;
        }
        let mut live = self.live.lock().unwrap();
        live.retain(|(dev, _)| !dev.is_closed());
        if live.len() >= MAX_DYNAMIC_CHANNELS {
            return None;
        }
        let dev = Arc::new(HvSocket::new(Service::Share, endpoint, || {}));
        live.push((Arc::clone(&dev), MemStream::new(Arc::clone(&self.tx_bytes), Arc::clone(&self.rx_bytes))));
        self.connect_offers.fetch_add(1, Ordering::Relaxed);
        Some(dev)
    }

    fn disconnect(&self) {
        let mut live = self.live.lock().unwrap();
        for (dev, _) in live.drain(..) {
            dev.on_reset();
        }
    }
}

fn post_raw(bridge: &VmbusBridge, mem: &GuestMemory, kind: u32, payload: &[u8]) -> u64 {
    let size = (8 + payload.len()) as u32;
    let mut bytes = Vec::with_capacity(24 + payload.len());
    for w in [1u32, 0, 1, size, kind, 0] {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes.extend_from_slice(payload);
    let _ = mem.write_bytes(POST_GPA, &bytes);
    bridge.on_hypercall(HypercallInfo {
        input: u64::from(HVCALL_POST_MESSAGE),
        params: [POST_GPA, 0],
        longmode: true,
        ..Default::default()
    })
}

fn hvsock_pipe_packet(payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(8 + payload.len().next_multiple_of(8));
    pkt.extend_from_slice(&1u32.to_le_bytes());
    pkt.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    pkt.extend_from_slice(payload);
    pkt.resize(pkt.len().next_multiple_of(8), 0);
    pkt
}

#[test]
fn hvsock_vmbus_survives_random_control_messages_and_ring_mutation() {
    let _panics = crate::panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4856_534b;
    let mut rng = Rng::new(seed);

    let mem = Arc::new(GuestMemory::new_shm(0, 16 * 4096).unwrap());
    let synic = Arc::new(FuzzSynic::default());
    let bridge =
        VmbusBridge::new(Arc::clone(&mem), Arc::clone(&synic) as Arc<dyn SynicBackend>, 7, 0x1000_0000, 4096)
            .unwrap();
    let provider = Arc::new(FuzzSocketProvider::default());
    bridge.register_socket_provider(Arc::clone(&provider) as Arc<dyn SocketProvider>).unwrap();

    let mut_ctrl = MutatorControl::new();
    let mutator = spawn_controlled_mutator(
        Arc::clone(&mem),
        Arc::clone(&mut_ctrl),
        seed ^ 0x9966,
        vec![RX_GPA + 4096],
        vec![TX_GPA, TX_GPA + 4096, RX_GPA],
    );

    let dynamic_base = 256u32;
    let mut relids: Vec<u32> = (dynamic_base..dynamic_base + MAX_DYNAMIC_CHANNELS as u32).collect();
    relids.extend_from_slice(&[0, 1, 255, dynamic_base + MAX_DYNAMIC_CHANNELS as u32, u32::MAX]);
    let versions =
        [VMBUS_VERSION_WIN10, VMBUS_VERSION_WIN10_V4_1, VMBUS_VERSION_WIN10_V5, VMBUS_VERSION_WIN10_V5_3];
    let services = [Service::Agent, Service::Clipboard, Service::Session, Service::Share];

    let mut tx_idx = 0u32;
    let mut active_relid = dynamic_base;
    let mut corrupt_rings = false;

    for round in 0..rounds {
        if round % 1024 == 0 {
            mut_ctrl.pause();
            synic.slot_busy.store(false, Ordering::Release);
            bridge.reset();
            synic.take_messages();
            mem.write_bytes(TX_GPA, &[0u8; 4 * 4096]).unwrap();
            tx_idx = 0;
            corrupt_rings = ((round / 1024) % 4) == 3;
            let ver = if corrupt_rings { rng.pick(&versions) } else { VMBUS_VERSION_WIN10_V5_3 };
            let _ = post_msg(&bridge, &mem, 14, &[ver, 0, 0, 0, 0x3000, 0, 0x4000, 0]);
            let _ = post_msg(&bridge, &mem, 3, &[]);
            synic.take_messages();
            if !corrupt_rings {
                let mut req = Vec::with_capacity(32);
                req.extend_from_slice(&((round as u128).wrapping_add(1).to_le_bytes()));
                req.extend_from_slice(&Service::Share.id().0);
                assert_eq!(post_raw(&bridge, &mem, 21, &req), 0);
                let offer = synic
                    .take_messages()
                    .into_iter()
                    .find(|m| m.len() >= 188 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 1)
                    .expect("missing dynamic OFFER_CHANNEL on clean hvsock epoch");
                active_relid = u32::from_le_bytes(offer[184..188].try_into().unwrap());
                assert_eq!(
                    post_msg(
                        &bridge,
                        &mem,
                        8,
                        &[active_relid, 1, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0],
                    ),
                    0
                );
                synic.take_messages();
                let mut open = [0u32; 35];
                open[..5].copy_from_slice(&[active_relid, 1, 1, 0, 2]);
                assert_eq!(post_msg(&bridge, &mem, 5, &open), 0);
                let open_reply = synic
                    .take_messages()
                    .into_iter()
                    .find(|m| m.len() >= 20 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 6)
                    .expect("missing OPEN_RESULT on clean hvsock epoch");
                assert_eq!(u32::from_le_bytes(open_reply[16..20].try_into().unwrap()), 0);
            }
            mut_ctrl.resume(corrupt_rings);
        }

        match rng.range(12) {
            0..=2 => {
                // Push valid hvsock stream data on the open Share channel and service both directions.
                let mut payload = [0u8; 32];
                let plen = 8 + rng.range(25);
                for b in &mut payload[..plen] {
                    *b = rng.next() as u8;
                }
                let pkt = hvsock_pipe_packet(&payload[..plen]);
                let _ = try_push_tx_packet(&mem, &mut tx_idx, 0x0006, 0, 0, &pkt);
                let _ = signal_relid(&bridge, active_relid);
                provider.service_all(&bridge, &mut rng, corrupt_rings);
                drain_rx_ring(&mem);
            }
            3 => {
                let service = match rng.range(4) {
                    0 => Service::Share.id().0,
                    1 => rng.pick(&services).id().0,
                    2 => {
                        let mut g = Service::Share.id().0;
                        g[rng.range(16)] ^= 1;
                        g
                    }
                    _ => [rng.next() as u8; 16],
                };
                let endpoint = match rng.range(4) {
                    0 => [0u8; 16],
                    1 => [7u8; 16],
                    _ => {
                        let a = rng.next().to_le_bytes();
                        let b = rng.next().to_le_bytes();
                        let mut g = [0u8; 16];
                        g[..8].copy_from_slice(&a);
                        g[8..].copy_from_slice(&b);
                        g
                    }
                };
                let mut payload = Vec::with_capacity(64);
                payload.extend_from_slice(&endpoint);
                payload.extend_from_slice(&service);
                match rng.range(4) {
                    0 => payload.truncate(rng.range(32)),
                    1 => {}
                    2 => payload.extend_from_slice(&[0u8; 16]),
                    _ => payload.extend_from_slice(&[rng.next() as u8; 16]),
                }
                let _ = post_raw(&bridge, &mem, 21, &payload);
            }
            4 => {
                if let Some(contact) = bridge.socket_contact()
                    && (rng.bool() || !corrupt_rings)
                {
                    let svc = rng.pick(&[Service::Agent, Service::Clipboard, Service::Session]);
                    let mut ep = [0u8; 16];
                    ep[..8].copy_from_slice(&rng.next().to_le_bytes());
                    ep[8..].copy_from_slice(&rng.next().to_le_bytes());
                    if let Some(dev) = provider.add_host_offer(svc, VmbusGuid(ep)) {
                        let _ = bridge.offer_dynamic(contact, dev);
                    }
                } else {
                    let target = provider.live.lock().unwrap().last().map(|(d, _)| Arc::clone(d));
                    if let Some(dev) = target {
                        bridge.rescind_dynamic(&(dev as Arc<dyn VmbusDevice>));
                    }
                }
            }
            5 => {
                let relid = rng.pick(&relids);
                if corrupt_rings || relid != active_relid {
                    let gpadl = (rng.range(4) as u32) + 1;
                    match rng.range(6) {
                        0 => {
                            let _ = post_msg(
                                &bridge,
                                &mem,
                                8,
                                &[relid, gpadl, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0],
                            );
                        }
                        1 => {
                            let mut open = [0u32; 35];
                            open[..5].copy_from_slice(&[relid, (round as u32).wrapping_add(1), gpadl, 0, 2]);
                            let _ = post_msg(&bridge, &mem, 5, &open);
                        }
                        2 => {
                            let _ = post_msg(&bridge, &mem, 7, &[relid]);
                        }
                        3 => {
                            let _ = post_msg(&bridge, &mem, 13, &[relid]);
                        }
                        4 => {
                            let _ = post_msg(&bridge, &mem, 2, &[relid]);
                        }
                        _ => {
                            let _ = post_msg(&bridge, &mem, 22, &[relid, rng.range(4) as u32]);
                        }
                    }
                }
            }
            6..=7 => {
                let relid = rng.pick(&relids);
                let _ = signal_relid(&bridge, relid);
                drain_rx_ring(&mem);
            }
            8 => {
                provider.service_all(&bridge, &mut rng, corrupt_rings);
                drain_rx_ring(&mem);
            }
            9 => {
                if rng.bool() {
                    synic.slot_busy.store(rng.bool(), Ordering::Release);
                }
                bridge.on_synic_msr(SynicMsrUpdate {
                    vcpu_idx: rng.range(2) as u32,
                    msr: HV_X64_MSR_EOM,
                    control: 0,
                    evt_page: 0,
                    msg_page: 0,
                });
                let _ = synic.take_messages();
            }
            10 => {
                let kind = if corrupt_rings {
                    rng.pick(&[2u32, 3, 5, 7, 8, 9, 11, 13, 14, 16, 21, 22, 99])
                } else {
                    rng.pick(&[2u32, 3, 9, 13, 21, 22, 99])
                };
                let len = rng.range(20);
                let words: Vec<u32> = (0..len)
                    .map(|i| if i == 0 && rng.bool() { rng.pick(&relids) } else { rng.next() as u32 })
                    .collect();
                let _ = post_msg(&bridge, &mem, kind, &words);
            }
            _ => {
                if corrupt_rings && rng.range(32) == 0 {
                    bridge.reset();
                } else {
                    drain_rx_ring(&mem);
                }
            }
        }
    }

    mut_ctrl.stop();
    mutator.join().unwrap();

    let offers = provider.connect_offers.load(Ordering::Relaxed);
    let tx_bytes = provider.tx_bytes.load(Ordering::Relaxed);
    let rx_bytes = provider.rx_bytes.load(Ordering::Relaxed);
    println!("vmbus_fuzz[hvsock](rounds={rounds}): offers={offers} tx_bytes={tx_bytes} rx_bytes={rx_bytes}");
    let min_offers = (rounds / 2000).max(5);
    let min_bytes = (rounds / 40).max(64);
    assert!(
        offers >= min_offers,
        "HvSocket accepted only {offers} dynamic Share connects during fuzzing (min {min_offers})"
    );
    assert!(
        tx_bytes >= min_bytes && rx_bytes >= min_bytes,
        "HvSocket transferred too few bytes during fuzzing: tx={tx_bytes} rx={rx_bytes} (min {min_bytes})"
    );

    // Post-fuzz verification: clean Share connect, bidirectional hvsock data + FIN, and release.
    synic.slot_busy.store(false, Ordering::Release);
    bridge.reset();
    synic.take_messages();
    mem.write_bytes(TX_GPA, &[0u8; 4 * 4096]).unwrap();

    assert_eq!(post_msg(&bridge, &mem, 14, &[VMBUS_VERSION_WIN10_V5_3, 0, 0, 0, 0x3000, 0, 0x4000, 0]), 0);
    assert_eq!(post_msg(&bridge, &mem, 3, &[]), 0);
    synic.take_messages();

    let mut bad_req = Vec::with_capacity(32);
    bad_req.extend_from_slice(&[0x55u8; 16]);
    bad_req.extend_from_slice(&Service::Agent.id().0);
    assert_eq!(post_raw(&bridge, &mem, 21, &bad_req), 0);
    let refusal = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 44 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 23)
        .expect("missing TL_CONNECT_RESULT for disallowed service");
    assert_eq!(u32::from_le_bytes(refusal[40..44].try_into().unwrap()), 0xc000_0236);

    let mut share_req = Vec::with_capacity(32);
    share_req.extend_from_slice(&[0x77u8; 16]);
    share_req.extend_from_slice(&Service::Share.id().0);
    assert_eq!(post_raw(&bridge, &mem, 21, &share_req), 0);
    let offer = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 188 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 1)
        .expect("missing dynamic OFFER_CHANNEL for Share");
    let relid = u32::from_le_bytes(offer[184..188].try_into().unwrap());
    assert!(relid >= dynamic_base, "expected dynamic relid >= 256, got {relid}");

    assert_eq!(
        post_msg(&bridge, &mem, 8, &[relid, 1, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0]),
        0
    );
    synic.take_messages();
    let mut open = [0u32; 35];
    open[..5].copy_from_slice(&[relid, 1, 1, 0, 2]);
    assert_eq!(post_msg(&bridge, &mem, 5, &open), 0);
    let open_reply = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 20 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 6)
        .expect("missing OPEN_RESULT for dynamic hvsock channel");
    assert_eq!(u32::from_le_bytes(open_reply[16..20].try_into().unwrap()), 0);

    write_valid_inband_packet(&mem, TX_GPA, 0, &hvsock_pipe_packet(b"HVSOCKOK"));
    mem.write_bytes(TX_GPA + 4096 + 6, &0u16.to_le_bytes()).unwrap();
    {
        let mut live = provider.live.lock().unwrap();
        let (dev, stream) = live.last_mut().expect("missing Share HvSocket");
        stream.input.extend(b"HOSTBACK");
        stream.eof = true;
        let _ = dev.service(stream).unwrap();
        assert_eq!(&stream.output, b"HVSOCKOK");
    }
    let rx_write = mem.read_u32_le(RX_GPA).unwrap();
    assert!(rx_write >= 40, "expected host->guest hvsock packet in RX ring, write_index={rx_write}");
    let mut got = [0u8; 8];
    mem.read_bytes(RX_GPA + 4096 + 16 + 8, &mut got).unwrap();
    assert_eq!(&got, b"HOSTBACK");

    assert_eq!(post_msg(&bridge, &mem, 7, &[relid]), 0);
    let rescind = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 12 && u32::from_le_bytes(m[0..4].try_into().unwrap()) == 2)
        .expect("missing RESCIND on dynamic channel close");
    assert_eq!(u32::from_le_bytes(rescind[8..12].try_into().unwrap()), relid);
    assert_eq!(post_msg(&bridge, &mem, 13, &[relid]), 0);

    bridge.shutdown();
}
