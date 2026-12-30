// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for `TpmCrb` + `BuiltinTpm2Backend`, covering persistent NV indexes,
//! core TPM 2.0 command handling, malformed packets, narrow/unaligned MMIO, async cancellation,
//! busy-reinvoke (`TPM_RC_RETRY`), and mid-command resets.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use guesthouse_vmm::devices::tpm_crb::{Answer, BuiltinTpm2Backend, TPM_CRB_DATA_BUFFER_SIZE, TpmBackend};
use guesthouse_vmm::devices::{TpmCrb, TpmDevice};
use guesthouse_vmm::traits::MmioDevice;

use crate::{Rng, WORKER_TIMEOUT};

const TPM_BASE: u64 = 0xfed4_0000;
const REG_LOC_CTRL: u64 = 0x08;
const REG_INTF_ID: u64 = 0x30;
const REG_CTRL_REQ: u64 = 0x40;
const REG_CTRL_STS: u64 = 0x44;
const REG_CTRL_CANCEL: u64 = 0x48;
const REG_CTRL_START: u64 = 0x4c;
const REG_CTRL_CMD_PA_LOW: u64 = 0x5c;
const REG_CTRL_CMD_PA_HIGH: u64 = 0x60;
const REG_DATA_BUFFER: u64 = 0x80;

const CRB_CTRL_STS_TPM_STS: u64 = 1 << 0;
const CRB_CTRL_STS_TPM_IDLE: u64 = 1 << 1;

const TPM_ST_NO_SESSIONS: u16 = 0x8001;
const TPM_ST_SESSIONS: u16 = 0x8002;
const TPM_RS_PW: u32 = 0x4000_0009;
const TPM_RH_OWNER: u32 = 0x4000_0001;
const TPM_ALG_SHA256: u16 = 0x000b;
const TPM_ALG_NULL: u16 = 0x0010;
const TPM_ALG_ECC: u16 = 0x0023;
const TPM_ECC_NIST_P256: u16 = 0x0003;

const CC_NV_UNDEFINE_SPACE: u32 = 0x0122;
const CC_NV_DEFINE_SPACE: u32 = 0x012a;
const CC_NV_WRITE: u32 = 0x0137;
const CC_SELF_TEST: u32 = 0x0143;
const CC_STARTUP: u32 = 0x0144;
const CC_NV_READ: u32 = 0x014e;
const CC_FLUSH_CONTEXT: u32 = 0x0165;
const CC_NV_READ_PUBLIC: u32 = 0x0169;
const CC_START_AUTH_SESSION: u32 = 0x0176;
const CC_GET_CAPABILITY: u32 = 0x017a;
const CC_GET_RANDOM: u32 = 0x017b;
const CC_PCR_READ: u32 = 0x017e;
const CC_READ_CLOCK: u32 = 0x0181;
const CC_PCR_EXTEND: u32 = 0x0182;
const CC_TEST_PARMS: u32 = 0x018a;

const TPM_RC_SUCCESS: u32 = 0x0000_0000;
const TPM_RC_RETRY: u32 = 0x0000_0922;

const NV_OWNER_RW: u32 = 0x0002_0002;
const NV_NO_DA: u32 = 1 << 25;

// SHA-256([0x00; 32] || [0x42; 32]) for post-reset PCR 7 verification.
const EXPECTED_PCR7_EXTEND_42: [u8; 32] = [
    233, 196, 3, 231, 186, 13, 114, 79, 243, 66, 203, 58, 124, 167, 210, 132, 27, 253, 236, 222, 216, 165,
    91, 40, 72, 238, 100, 36, 196, 86, 2, 111,
];

struct AsyncGate {
    hold: bool,
    in_flight: bool,
    completed: u64,
}

type AsyncJob = (Vec<u8>, Answer);

/// Wraps `BuiltinTpm2Backend` so selected commands execute asynchronously on a background
/// worker thread with an explicit hold gate, exercising `TpmCrb`'s `Next::BeingWritten`,
/// `Next::Started` (`TPM_RC_RETRY`), `CRB_CTRL_CANCEL`, and mid-command reset handling.
struct AsyncTpmBackend {
    inner: Arc<BuiltinTpm2Backend>,
    async_mode: AtomicBool,
    cancel_calls: AtomicU64,
    gate: Arc<(Mutex<AsyncGate>, Condvar)>,
    tx: Mutex<Option<mpsc::Sender<AsyncJob>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AsyncTpmBackend {
    fn new(inner: Arc<BuiltinTpm2Backend>) -> Self {
        let gate =
            Arc::new((Mutex::new(AsyncGate { hold: false, in_flight: false, completed: 0 }), Condvar::new()));
        let (tx, rx) = mpsc::channel::<(Vec<u8>, Answer)>();
        let worker_inner = Arc::clone(&inner);
        let worker_gate = Arc::clone(&gate);
        let handle = thread::Builder::new()
            .name("tpm-fuzz-async".into())
            .spawn(move || {
                while let Ok((cmd, answer)) = rx.recv() {
                    {
                        let mut g = worker_gate.0.lock().unwrap();
                        g.in_flight = true;
                        worker_gate.1.notify_all();
                        while g.hold {
                            g = worker_gate.1.wait(g).unwrap();
                        }
                    }
                    let rsp = worker_inner.execute(&cmd);
                    answer(rsp);
                    let mut g = worker_gate.0.lock().unwrap();
                    g.in_flight = false;
                    g.completed += 1;
                    worker_gate.1.notify_all();
                }
            })
            .unwrap();
        Self {
            inner,
            async_mode: AtomicBool::new(false),
            cancel_calls: AtomicU64::new(0),
            gate,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
        }
    }

    fn arm_async_hold(&self) -> u64 {
        let mut g = self.gate.0.lock().unwrap();
        g.hold = true;
        let before = g.completed;
        drop(g);
        self.async_mode.store(true, Ordering::Release);
        before
    }

    fn wait_in_flight(&self) {
        let deadline = Instant::now() + WORKER_TIMEOUT;
        let mut g = self.gate.0.lock().unwrap();
        while !g.in_flight {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for async TPM command to enter worker");
            let (next, _) = self.gate.1.wait_timeout(g, rem).unwrap();
            g = next;
        }
    }

    fn release_and_wait(&self, target_completed: u64) {
        self.async_mode.store(false, Ordering::Release);
        let deadline = Instant::now() + WORKER_TIMEOUT;
        let mut g = self.gate.0.lock().unwrap();
        g.hold = false;
        self.gate.1.notify_all();
        while g.completed < target_completed {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for async TPM worker completion");
            let (next, _) = self.gate.1.wait_timeout(g, rem).unwrap();
            g = next;
        }
    }
}

impl Drop for AsyncTpmBackend {
    fn drop(&mut self) {
        {
            let mut g = self.gate.0.lock().unwrap();
            g.hold = false;
            self.gate.1.notify_all();
        }
        self.tx.lock().unwrap().take();
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl TpmBackend for AsyncTpmBackend {
    fn execute(&self, cmd: &[u8]) -> Vec<u8> {
        self.inner.execute(cmd)
    }

    fn execute_then(&self, cmd: &[u8], answer: Answer) {
        if self.async_mode.load(Ordering::Acquire)
            && let Some(tx) = self.tx.lock().unwrap().as_ref()
        {
            tx.send((cmd.to_vec(), answer)).unwrap();
            return;
        }
        answer(self.inner.execute(cmd));
    }

    fn cancel(&self) {
        self.cancel_calls.fetch_add(1, Ordering::Relaxed);
    }

    fn set_locality(&self, locality: u8) {
        self.inner.set_locality(locality);
    }

    fn shutdown(&self) {
        self.inner.shutdown();
    }

    fn saved(&self) -> bool {
        self.inner.saved()
    }

    fn reset(&self) -> io::Result<()> {
        self.inner.reset()
    }

    fn backend_name(&self) -> &'static str {
        "async-builtin-tpm2"
    }
}

fn push_tpm2b(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn build_cmd(tag: u16, cc: u32, body: &[u8]) -> Vec<u8> {
    let size = (10 + body.len()) as u32;
    let mut cmd = Vec::with_capacity(size as usize);
    cmd.extend_from_slice(&tag.to_be_bytes());
    cmd.extend_from_slice(&size.to_be_bytes());
    cmd.extend_from_slice(&cc.to_be_bytes());
    cmd.extend_from_slice(body);
    cmd
}

fn build_pw_cmd(cc: u32, handles: &[u32], params: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    for h in handles {
        body.extend_from_slice(&h.to_be_bytes());
    }
    // Single empty-password TPM_RS_PW authorization area (9 bytes).
    body.extend_from_slice(&9u32.to_be_bytes());
    body.extend_from_slice(&TPM_RS_PW.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes()); // nonceCaller
    body.push(0); // sessionAttributes
    body.extend_from_slice(&0u16.to_be_bytes()); // empty password
    body.extend_from_slice(params);
    build_cmd(TPM_ST_SESSIONS, cc, &body)
}

fn cmd_startup(su: u16) -> Vec<u8> {
    build_cmd(TPM_ST_NO_SESSIONS, CC_STARTUP, &su.to_be_bytes())
}

fn cmd_self_test(full: bool) -> Vec<u8> {
    build_cmd(TPM_ST_NO_SESSIONS, CC_SELF_TEST, &[u8::from(full)])
}

fn cmd_get_random(len: u16) -> Vec<u8> {
    build_cmd(TPM_ST_NO_SESSIONS, CC_GET_RANDOM, &len.to_be_bytes())
}

fn cmd_get_capability(cap: u32, prop: u32, count: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(12);
    body.extend_from_slice(&cap.to_be_bytes());
    body.extend_from_slice(&prop.to_be_bytes());
    body.extend_from_slice(&count.to_be_bytes());
    build_cmd(TPM_ST_NO_SESSIONS, CC_GET_CAPABILITY, &body)
}

fn cmd_pcr_read(pcr: u8) -> Vec<u8> {
    let mut mask = [0u8; 3];
    mask[(pcr / 8) as usize] = 1u8 << (pcr % 8);
    let mut body = Vec::with_capacity(10);
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    body.push(3);
    body.extend_from_slice(&mask);
    build_cmd(TPM_ST_NO_SESSIONS, CC_PCR_READ, &body)
}

fn cmd_pcr_extend(pcr: u32, digest: &[u8; 32]) -> Vec<u8> {
    let mut params = Vec::with_capacity(38);
    params.extend_from_slice(&1u32.to_be_bytes());
    params.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    params.extend_from_slice(digest);
    build_pw_cmd(CC_PCR_EXTEND, &[pcr], &params)
}

fn cmd_start_auth_session(rng: &mut Rng) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&0x4000_0007u32.to_be_bytes()); // tpmKey = TPM_RH_NULL
    body.extend_from_slice(&0x4000_0007u32.to_be_bytes()); // bind = TPM_RH_NULL
    let mut nonce = [0u8; 16];
    rng.fill(&mut nonce);
    push_tpm2b(&mut body, &nonce);
    push_tpm2b(&mut body, &[]); // encryptedSalt
    body.push(0x00); // TPM_SE_HMAC
    body.extend_from_slice(&TPM_ALG_NULL.to_be_bytes()); // symmetric = NULL
    body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes()); // authHash = SHA256
    build_cmd(TPM_ST_NO_SESSIONS, CC_START_AUTH_SESSION, &body)
}

fn cmd_flush_context(handle: u32) -> Vec<u8> {
    build_cmd(TPM_ST_NO_SESSIONS, CC_FLUSH_CONTEXT, &handle.to_be_bytes())
}

fn cmd_test_parms_ecc() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&TPM_ALG_ECC.to_be_bytes());
    body.extend_from_slice(&TPM_ALG_NULL.to_be_bytes()); // symmetric
    body.extend_from_slice(&TPM_ALG_NULL.to_be_bytes()); // scheme
    body.extend_from_slice(&TPM_ECC_NIST_P256.to_be_bytes());
    body.extend_from_slice(&TPM_ALG_NULL.to_be_bytes()); // kdf
    build_cmd(TPM_ST_NO_SESSIONS, CC_TEST_PARMS, &body)
}

fn cmd_nv_define(index: u32, size: u16) -> Vec<u8> {
    let mut pub_area = Vec::new();
    pub_area.extend_from_slice(&index.to_be_bytes());
    pub_area.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    pub_area.extend_from_slice(&(NV_OWNER_RW | NV_NO_DA).to_be_bytes());
    push_tpm2b(&mut pub_area, &[]);
    pub_area.extend_from_slice(&size.to_be_bytes());
    let mut params = Vec::new();
    push_tpm2b(&mut params, &[]); // auth
    push_tpm2b(&mut params, &pub_area);
    build_pw_cmd(CC_NV_DEFINE_SPACE, &[TPM_RH_OWNER], &params)
}

fn cmd_nv_write(index: u32, data: &[u8], offset: u16) -> Vec<u8> {
    let mut params = Vec::new();
    push_tpm2b(&mut params, data);
    params.extend_from_slice(&offset.to_be_bytes());
    build_pw_cmd(CC_NV_WRITE, &[TPM_RH_OWNER, index], &params)
}

fn cmd_nv_read(index: u32, size: u16, offset: u16) -> Vec<u8> {
    let mut params = Vec::with_capacity(4);
    params.extend_from_slice(&size.to_be_bytes());
    params.extend_from_slice(&offset.to_be_bytes());
    build_pw_cmd(CC_NV_READ, &[TPM_RH_OWNER, index], &params)
}

fn cmd_nv_read_public(index: u32) -> Vec<u8> {
    build_cmd(TPM_ST_NO_SESSIONS, CC_NV_READ_PUBLIC, &index.to_be_bytes())
}

fn cmd_nv_undefine(index: u32) -> Vec<u8> {
    build_pw_cmd(CC_NV_UNDEFINE_SPACE, &[TPM_RH_OWNER, index], &[])
}

fn crb_write_buf(crb: &TpmCrb, data: &[u8]) {
    let mut off = 0usize;
    while off + 8 <= data.len() {
        let v = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        crb.write(REG_DATA_BUFFER + off as u64, 8, v);
        off += 8;
    }
    while off < data.len() {
        crb.write(REG_DATA_BUFFER + off as u64, 1, u64::from(data[off]));
        off += 1;
    }
}

fn crb_read_rsp(crb: &TpmCrb) -> (u16, u32, Vec<u8>) {
    let hdr_lo = crb.read(REG_DATA_BUFFER, 8).to_le_bytes();
    let hdr_hi = (crb.read(REG_DATA_BUFFER + 8, 2) as u16).to_le_bytes();
    let tag = u16::from_be_bytes([hdr_lo[0], hdr_lo[1]]);
    let size = u32::from_be_bytes([hdr_lo[2], hdr_lo[3], hdr_lo[4], hdr_lo[5]]) as usize;
    let rc = u32::from_be_bytes([hdr_lo[6], hdr_lo[7], hdr_hi[0], hdr_hi[1]]);
    assert!(
        (10..=TPM_CRB_DATA_BUFFER_SIZE).contains(&size),
        "invalid TPM CRB response size {size} (tag=0x{tag:04x}, rc=0x{rc:08x})"
    );
    let mut out = vec![0u8; size];
    let mut off = 0usize;
    while off + 4 <= size {
        let v = (crb.read(REG_DATA_BUFFER + off as u64, 4) as u32).to_le_bytes();
        out[off..off + 4].copy_from_slice(&v);
        off += 4;
    }
    while off < size {
        out[off] = crb.read(REG_DATA_BUFFER + off as u64, 1) as u8;
        off += 1;
    }
    (tag, rc, out)
}

fn crb_transact(crb: &TpmCrb, cmd: &[u8]) -> (u16, u32, Vec<u8>) {
    crb_write_buf(crb, cmd);
    crb.write(REG_CTRL_START, 4, 1);
    assert_eq!(crb.read(REG_CTRL_START, 4), 0, "CRB_CTRL_START stayed set after sync command");
    assert_eq!(crb.read(REG_CTRL_STS, 4) & CRB_CTRL_STS_TPM_STS, 0, "CRB fatal status bit set unexpectedly");
    crb_read_rsp(crb)
}

fn crb_prepare_locality(crb: &TpmCrb) {
    crb.write(REG_LOC_CTRL, 4, 1); // requestAccess
    crb.write(REG_CTRL_REQ, 4, 1); // cmdReady
}

pub fn run(rounds: u64, seed: u64) {
    let mut rng = Rng::new(seed);
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("tpm.state");
    BuiltinTpm2Backend::make_state(&state_path).unwrap();
    let inner = Arc::new(BuiltinTpm2Backend::open(&state_path).unwrap());
    let async_backend = Arc::new(AsyncTpmBackend::new(Arc::clone(&inner)));
    let crb = TpmCrb::new_at(Arc::clone(&async_backend) as Arc<dyn TpmBackend>, TPM_BASE);

    crb_prepare_locality(&crb);
    let (_, rc, _) = crb_transact(&crb, &cmd_startup(0));
    assert_eq!(rc, TPM_RC_SUCCESS, "initial TPM2_Startup failed: 0x{rc:08x}");

    let mut successful_cmds = 0u64;
    let mut rejected_cmds = 0u64;
    let mut nv_ops = 0u64;
    let mut async_retry_hits = 0u64;
    let mut async_cancel_hits = 0u64;
    let mut mid_cmd_resets = 0u64;
    let mut active_sessions: Vec<u32> = Vec::new();
    let mut nv_defined = false;
    let nv_index = 0x0150_0001u32;

    // Limit disk-syncing NV mutations to keep total fuzz runtime fast while still covering
    // define, write, read, read-public, and undefine across resets.
    let nv_write_budget = 20u64;
    let mut nv_writes_done = 0u64;

    // The TPM slows writes to its state down on purpose, so many more rounds would take minutes.
    let work_rounds = (rounds / 5).clamp(100, 6_000);
    for step in 0..work_rounds {
        match rng.range(20) {
            0..=3 => {
                // Valid fast TPM 2.0 command via CRB MMIO.
                let cmd = match rng.range(9) {
                    0 => cmd_get_random(rng.pick(&[1u16, 8, 16, 32, 48])),
                    1 => cmd_get_capability(
                        rng.pick(&[0u32, 1, 2, 5, 6, 7, 8]),
                        rng.pick(&[0u32, 0x100, 0x200, 0x0100_0000, 0x0200_0000]),
                        rng.pick(&[1u32, 4, 16]),
                    ),
                    2 => {
                        let mut digest = [0u8; 32];
                        rng.fill(&mut digest);
                        cmd_pcr_extend(rng.range(24) as u32, &digest)
                    }
                    3 => cmd_pcr_read(rng.range(24) as u8),
                    4 => build_cmd(TPM_ST_NO_SESSIONS, CC_READ_CLOCK, &[]),
                    5 => cmd_self_test(rng.bool()),
                    6 => cmd_test_parms_ecc(),
                    7 => {
                        if active_sessions.len() >= 12 {
                            let h = active_sessions.swap_remove(rng.range(active_sessions.len()));
                            cmd_flush_context(h)
                        } else {
                            cmd_start_auth_session(&mut rng)
                        }
                    }
                    _ => {
                        if nv_defined {
                            if rng.bool() {
                                cmd_nv_read(nv_index, 16, 0)
                            } else {
                                cmd_nv_read_public(nv_index)
                            }
                        } else {
                            cmd_get_random(16)
                        }
                    }
                };
                let (_, rc, rsp) = crb_transact(&crb, &cmd);
                if rc == TPM_RC_SUCCESS {
                    successful_cmds += 1;
                    if cmd.len() >= 10
                        && u32::from_be_bytes(cmd[6..10].try_into().unwrap()) == CC_START_AUTH_SESSION
                        && rsp.len() >= 14
                    {
                        let handle = u32::from_be_bytes(rsp[10..14].try_into().unwrap());
                        active_sessions.push(handle);
                    }
                }
            }
            4..=6 => {
                // Malformed / truncated / bad-tag / unknown-CC command through CRB.
                let len = rng.pick(&[0usize, 1, 9, 10, 11, 16, 64, 512, TPM_CRB_DATA_BUFFER_SIZE]);
                let mut junk = vec![0u8; len];
                rng.fill(&mut junk);
                if len >= 10 {
                    match rng.range(4) {
                        0 => {
                            // Bad tag
                            junk[0] = 0x99;
                            junk[1] = 0x99;
                            junk[2..6].copy_from_slice(&(len as u32).to_be_bytes());
                        }
                        1 => {
                            // Declared length larger than buffer or < 10
                            junk[0..2].copy_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
                            let bad_sz = rng.pick(&[0u32, 4, 9, 0x1000, u32::MAX]);
                            junk[2..6].copy_from_slice(&bad_sz.to_be_bytes());
                        }
                        2 => {
                            // Unknown command code
                            junk[0..2].copy_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
                            junk[2..6].copy_from_slice(&(len as u32).to_be_bytes());
                            junk[6..10].copy_from_slice(&0x0000_0fffu32.to_be_bytes());
                        }
                        _ => {
                            // Valid tag + real CC with random/truncated payload
                            let cc = rng.pick(&[
                                CC_PCR_EXTEND,
                                CC_NV_DEFINE_SPACE,
                                CC_NV_WRITE,
                                CC_NV_READ,
                                CC_START_AUTH_SESSION,
                                CC_GET_RANDOM,
                            ]);
                            junk[0..2].copy_from_slice(&TPM_ST_SESSIONS.to_be_bytes());
                            junk[2..6].copy_from_slice(&(len as u32).to_be_bytes());
                            junk[6..10].copy_from_slice(&cc.to_be_bytes());
                        }
                    }
                }
                let (_, rc, _) = crb_transact(&crb, &junk);
                if rc != TPM_RC_SUCCESS {
                    rejected_cmds += 1;
                }
            }
            7 if nv_writes_done < nv_write_budget => {
                // File-backed persistent NV lifecycle (define -> write -> read -> undefine).
                if !nv_defined {
                    let (_, rc, _) = crb_transact(&crb, &cmd_nv_define(nv_index, 32));
                    assert_eq!(rc, TPM_RC_SUCCESS, "NV_DefineSpace failed: 0x{rc:08x}");
                    let mut payload = [0u8; 32];
                    rng.fill(&mut payload);
                    let (_, rc, _) = crb_transact(&crb, &cmd_nv_write(nv_index, &payload, 0));
                    assert_eq!(rc, TPM_RC_SUCCESS, "NV_Write failed: 0x{rc:08x}");
                    let (_, rc, rsp) = crb_transact(&crb, &cmd_nv_read(nv_index, 32, 0));
                    assert_eq!(rc, TPM_RC_SUCCESS, "NV_Read failed: 0x{rc:08x}");
                    assert!(rsp.len() >= 16 + 32, "short NV_Read response");
                    assert_eq!(&rsp[16..16 + 32], &payload, "NV_Read data mismatch");
                    nv_defined = true;
                    nv_writes_done += 2;
                    nv_ops += 3;
                } else if rng.bool() {
                    let mut payload = [0u8; 16];
                    rng.fill(&mut payload);
                    let (_, rc, _) = crb_transact(&crb, &cmd_nv_write(nv_index, &payload, 0));
                    assert_eq!(rc, TPM_RC_SUCCESS, "NV_Write update failed: 0x{rc:08x}");
                    nv_writes_done += 1;
                    nv_ops += 1;
                } else {
                    let (_, rc, _) = crb_transact(&crb, &cmd_nv_undefine(nv_index));
                    assert_eq!(rc, TPM_RC_SUCCESS, "NV_UndefineSpace failed: 0x{rc:08x}");
                    nv_defined = false;
                    nv_writes_done += 1;
                    nv_ops += 1;
                }
            }
            8..=15 => {
                // Random narrow/unaligned MMIO reads & writes across registers and buffer boundary.
                let off = match rng.range(4) {
                    0 => rng.range(0x88) as u64,
                    1 => 0x7c + rng.range(16) as u64, // straddling REG_DATA_BUFFER boundary
                    2 => 0x0ff0 + rng.range(24) as u64, // near/past REG_MMIO_END
                    _ => rng.range(0x1040) as u64,
                };
                let size = rng.pick(&[0usize, 1, 2, 4, 8]);
                if rng.bool() {
                    let _ = crb.read(off, size);
                } else {
                    // Avoid accidentally leaving CRB_CTRL_START set on a sync write; sync executes inline.
                    let val = rng.next();
                    crb.write(off, size, val);
                }
            }
            _ => {
                // Async cancel / busy-reinvoke (TPM_RC_RETRY) / BeingWritten / mid-command reset.
                let scenario = step % 4;
                let completed_before = async_backend.arm_async_hold();
                crb_write_buf(&crb, &cmd_get_random(16));
                crb.write(REG_CTRL_START, 4, 1);
                assert_eq!(crb.read(REG_CTRL_START, 4), 1, "async command must leave START set");
                async_backend.wait_in_flight();

                match scenario {
                    0 => {
                        // Cancel while busy: backend.cancel() must be invoked once on 0->1 edge.
                        // Clear any stray bit left by earlier random MMIO writes first.
                        crb.write(REG_CTRL_CANCEL, 4, 0);
                        let before = async_backend.cancel_calls.load(Ordering::Relaxed);
                        crb.write(REG_CTRL_CANCEL, 4, 1);
                        let after = async_backend.cancel_calls.load(Ordering::Relaxed);
                        assert_eq!(
                            after,
                            before + 1,
                            "CRB_CTRL_CANCEL 0->1 edge did not call backend.cancel()"
                        );
                        crb.write(REG_CTRL_CANCEL, 4, 0);
                        async_backend.release_and_wait(completed_before + 1);
                        assert_eq!(crb.read(REG_CTRL_START, 4), 0);
                        async_cancel_hits += 1;
                    }
                    1 => {
                        // Guest re-invokes CRB_CTRL_START while busy -> must receive TPM_RC_RETRY.
                        crb.write(REG_CTRL_START, 4, 1);
                        async_backend.release_and_wait(completed_before + 1);
                        assert_eq!(crb.read(REG_CTRL_START, 4), 0);
                        let (_, rc, _) = crb_read_rsp(&crb);
                        assert_eq!(
                            rc, TPM_RC_RETRY,
                            "busy re-invoke must answer TPM_RC_RETRY, got 0x{rc:08x}"
                        );
                        async_retry_hits += 1;
                    }
                    2 => {
                        // Guest writes next command bytes while previous command is still in flight
                        // (`Next::BeingWritten`): late response must NOT overwrite guest's bytes.
                        let sentinel = [0xa5u8; 8];
                        crb_write_buf(&crb, &sentinel);
                        async_backend.release_and_wait(completed_before + 1);
                        assert_eq!(crb.read(REG_CTRL_START, 4), 0);
                        let got = crb.read(REG_DATA_BUFFER, 8).to_le_bytes();
                        assert_eq!(got, sentinel, "stale response overwrote command being written");
                    }
                    _ => {
                        // Platform reset while command is still in flight: stale response must be ignored.
                        MmioDevice::reset(&crb);
                        active_sessions.clear();
                        assert_eq!(crb.read(REG_CTRL_START, 4), 0);
                        async_backend.release_and_wait(completed_before + 1);
                        assert_eq!(
                            crb.read(REG_DATA_BUFFER, 8),
                            0,
                            "stale pre-reset TPM response leaked into post-reset buffer"
                        );
                        crb_prepare_locality(&crb);
                        let (_, rc, _) = crb_transact(&crb, &cmd_startup(0));
                        assert_eq!(rc, TPM_RC_SUCCESS, "TPM2_Startup after mid-cmd reset failed: 0x{rc:08x}");
                        mid_cmd_resets += 1;
                    }
                }
            }
        }
    }

    let min_ok = (work_rounds / 10).max(5);
    let min_rej = (work_rounds / 40).max(2);
    let min_nv = (work_rounds / 500).clamp(1, 8);
    let min_retry = (work_rounds / 800).max(1);
    let min_cancel = (work_rounds / 800).max(1);
    let min_mid_reset = (work_rounds / 1000).max(1);
    assert!(successful_cmds >= min_ok, "too few successful TPM commands: {successful_cmds} < {min_ok}");
    assert!(rejected_cmds >= min_rej, "too few rejected malformed TPM commands: {rejected_cmds} < {min_rej}");
    assert!(nv_ops >= min_nv, "too few persistent NV ops: {nv_ops} < {min_nv}");
    assert!(
        async_retry_hits >= min_retry,
        "too few async TPM_RC_RETRY checks: {async_retry_hits} < {min_retry}"
    );
    assert!(
        async_cancel_hits >= min_cancel,
        "too few async CRB_CTRL_CANCEL checks: {async_cancel_hits} < {min_cancel}"
    );
    assert!(
        mid_cmd_resets >= min_mid_reset,
        "too few mid-command reset checks: {mid_cmd_resets} < {min_mid_reset}"
    );

    // Plant a known non-zero measurement in PCR 7 right before reset so post-reset
    // zeroing is verified deterministically regardless of random seed.
    let (_, rc, _) = crb_transact(&crb, &cmd_pcr_extend(7, &[0x99u8; 32]));
    assert_eq!(rc, TPM_RC_SUCCESS, "pre-reset PCR 7 extend failed: 0x{rc:08x}");

    // Deterministic post-reset verification.
    MmioDevice::reset(&crb);
    assert_eq!(crb.read(REG_CTRL_START, 4), 0);
    assert_eq!(
        crb.read(REG_CTRL_STS, 4) & (CRB_CTRL_STS_TPM_IDLE | CRB_CTRL_STS_TPM_STS),
        CRB_CTRL_STS_TPM_IDLE
    );
    assert_ne!(crb.read(REG_INTF_ID, 4), 0);
    let cmd_pa = (crb.read(REG_CTRL_CMD_PA_HIGH, 4) << 32) | crb.read(REG_CTRL_CMD_PA_LOW, 4);
    assert_eq!(cmd_pa, TPM_BASE + REG_DATA_BUFFER);

    crb_prepare_locality(&crb);
    let (_, rc, _) = crb_transact(&crb, &cmd_startup(0));
    assert_eq!(rc, TPM_RC_SUCCESS, "post-reset TPM2_Startup failed: 0x{rc:08x}");

    // Reset must have cleared all prior PCR extensions.
    let (_, rc, pcr_rsp) = crb_transact(&crb, &cmd_pcr_read(7));
    assert_eq!(rc, TPM_RC_SUCCESS);
    assert_eq!(&pcr_rsp[pcr_rsp.len() - 32..], &[0u8; 32], "PCR 7 was not cleared by reset");

    // Extending PCR 7 with [0x42; 32] must produce exact SHA-256([0; 32] || [0x42; 32]).
    let (_, rc, _) = crb_transact(&crb, &cmd_pcr_extend(7, &[0x42u8; 32]));
    assert_eq!(rc, TPM_RC_SUCCESS);
    let (_, rc, pcr_rsp) = crb_transact(&crb, &cmd_pcr_read(7));
    assert_eq!(rc, TPM_RC_SUCCESS);
    assert_eq!(&pcr_rsp[pcr_rsp.len() - 32..], &EXPECTED_PCR7_EXTEND_42, "post-reset PCR 7 digest mismatch");

    // Fresh NV index roundtrip after reset.
    let verify_nv = 0x0150_0099u32;
    let (_, rc, _) = crb_transact(&crb, &cmd_nv_define(verify_nv, 16));
    assert_eq!(rc, TPM_RC_SUCCESS);
    let tag = *b"POST-RESET-TPM2!";
    let (_, rc, _) = crb_transact(&crb, &cmd_nv_write(verify_nv, &tag, 0));
    assert_eq!(rc, TPM_RC_SUCCESS);
    let (_, rc, nv_rsp) = crb_transact(&crb, &cmd_nv_read(verify_nv, 16, 0));
    assert_eq!(rc, TPM_RC_SUCCESS);
    assert_eq!(&nv_rsp[16..32], &tag);
    assert!(TpmDevice::shutdown(&crb), "TPM backend reported unsaved state on shutdown");
    eprintln!(
        "platform_fuzz/tpm_crb: ok_cmds={successful_cmds} rej_cmds={rejected_cmds} nv_ops={nv_ops} \
         retry={async_retry_hits} cancel={async_cancel_hits} mid_resets={mid_cmd_resets}"
    );
}
