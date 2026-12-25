// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared test helpers and unit tests for CRB MMIO registers and basic TPM 2.0 commands.

use std::sync::Arc;

use super::crypto::sha256;
use super::proto::*;
use super::storage::{
    FIXED_TPM_PROPERTIES, SUPPORTED_ALGS, SUPPORTED_COMMANDS, SUPPORTED_ECC_CURVES, VAR_TPM_PROPERTIES,
};

use super::*;
use crate::layout::TPM_CRB_DATA_BUFFER_IPA;
use crate::traits::MmioDevice;

pub(in crate::devices) fn build_tpm2_cmd(tag: u16, cc: u32, body: &[u8]) -> Vec<u8> {
    let size = (TPM2_HEADER_SIZE + body.len()) as u32;
    let mut cmd = Vec::with_capacity(size as usize);
    cmd.extend_from_slice(&tag.to_be_bytes());
    cmd.extend_from_slice(&size.to_be_bytes());
    cmd.extend_from_slice(&cc.to_be_bytes());
    cmd.extend_from_slice(body);
    cmd
}

pub(super) fn parse_rsp_header(rsp: &[u8]) -> (u16, u32, u32) {
    assert!(rsp.len() >= TPM2_HEADER_SIZE, "response shorter than TPM2 header");
    let tag = u16::from_be_bytes([rsp[0], rsp[1]]);
    let size = u32::from_be_bytes([rsp[2], rsp[3], rsp[4], rsp[5]]);
    let rc = u32::from_be_bytes([rsp[6], rsp[7], rsp[8], rsp[9]]);
    assert_eq!(size as usize, rsp.len(), "header size mismatch");
    (tag, size, rc)
}

fn crb_write_buffer(crb: &TpmCrb, data: &[u8]) {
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

fn crb_read_response(crb: &TpmCrb) -> Vec<u8> {
    let hdr_lo = crb.read(REG_DATA_BUFFER, 8).to_le_bytes();
    let size = u32::from_be_bytes([hdr_lo[2], hdr_lo[3], hdr_lo[4], hdr_lo[5]]) as usize;
    assert!((TPM2_HEADER_SIZE..=TPM_CRB_DATA_BUFFER_SIZE).contains(&size));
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
    out
}

pub(super) fn crb_transact(crb: &TpmCrb, cmd: &[u8]) -> Vec<u8> {
    crb_write_buffer(crb, cmd);
    crb.write(REG_CTRL_START, 4, u64::from(CRB_CTRL_START_INVOKE));
    assert_eq!(crb.read(REG_CTRL_START, 4), 0, "CRB_CTRL_START must clear synchronously");
    assert_eq!(crb.read(REG_CTRL_STS, 4) & u64::from(CRB_CTRL_STS_TPM_STS), 0);
    crb_read_response(crb)
}

pub(super) fn hex_to_bytes32(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64);
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

#[test]
fn sha256_matches_fips_180_4_vectors() {
    assert_eq!(
        sha256(b""),
        hex_to_bytes32("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
    assert_eq!(
        sha256(b"abc"),
        hex_to_bytes32("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
}

#[test]
fn capability_tables_are_strictly_sorted() {
    for pair in FIXED_TPM_PROPERTIES.windows(2) {
        assert!(pair[0].0 < pair[1].0, "FIXED_TPM_PROPERTIES not sorted at 0x{:x}", pair[0].0);
    }
    for pair in VAR_TPM_PROPERTIES.windows(2) {
        assert!(pair[0].0 < pair[1].0, "VAR_TPM_PROPERTIES not sorted at 0x{:x}", pair[0].0);
    }
    for pair in SUPPORTED_COMMANDS.windows(2) {
        assert!((pair[0] & 0xFFFF) < (pair[1] & 0xFFFF), "SUPPORTED_COMMANDS not sorted at 0x{:x}", pair[0]);
    }
    for pair in SUPPORTED_ALGS.windows(2) {
        assert!(pair[0].0 < pair[1].0, "SUPPORTED_ALGS not sorted at 0x{:x}", pair[0].0);
    }
    for pair in SUPPORTED_ECC_CURVES.windows(2) {
        assert!(pair[0] < pair[1], "SUPPORTED_ECC_CURVES not sorted at 0x{:x}", pair[0]);
    }
}

#[test]
fn crb_registers_handshake_widths_and_command_execution() {
    let backend = Arc::new(BuiltinTpm2Backend::new());
    let crb = TpmCrb::new(backend);
    assert_eq!(crb.name(), "tpm-crb");
    assert_eq!(crb.backend_name(), "builtin-tpm2");

    // Verify CRB_INTF_ID via 4-byte, 8-byte, and 2-byte reads.
    assert_eq!(crb.read(REG_INTF_ID, 4), u64::from(CRB_INTF_ID_LOW));
    assert_eq!(crb.read(REG_INTF_ID2, 4), u64::from(CRB_INTF_ID_HIGH));
    let expected_intf64 = (u64::from(CRB_INTF_ID_HIGH) << 32) | u64::from(CRB_INTF_ID_LOW);
    assert_eq!(crb.read(REG_INTF_ID, 8), expected_intf64);
    assert_eq!(crb.read(REG_INTF_ID2, 2), 0x1014);

    // Verify command/response buffer size and physical addresses (4-byte and 8-byte reads).
    assert_eq!(crb.read(REG_CTRL_CMD_SIZE, 4), TPM_CRB_DATA_BUFFER_SIZE as u64);
    assert_eq!(crb.read(REG_CTRL_CMD_PA_LOW, 4), TPM_CRB_DATA_BUFFER_IPA);
    assert_eq!(crb.read(REG_CTRL_CMD_PA_HIGH, 4), 0);
    assert_eq!(crb.read(REG_CTRL_RSP_SIZE, 4), TPM_CRB_DATA_BUFFER_SIZE as u64);
    assert_eq!(crb.read(REG_CTRL_RSP_PA_LOW, 4), TPM_CRB_DATA_BUFFER_IPA);
    assert_eq!(crb.read(REG_CTRL_RSP_PA_HIGH, 4), 0);
    assert_eq!(crb.read(REG_CTRL_RSP_PA_LOW, 8), TPM_CRB_DATA_BUFFER_IPA);

    // Initial locality state: tpmEstablished=1, tpmRegValidSts=1, locAssigned=0.
    assert_eq!(
        crb.read(REG_LOC_STATE, 4),
        u64::from(CRB_LOC_STATE_TPM_ESTABLISHED | CRB_LOC_STATE_TPM_REG_VALID_STS)
    );
    assert_eq!(crb.read(REG_LOC_STS, 4), 0);

    // Request locality 0 access.
    crb.write(REG_LOC_CTRL, 4, u64::from(CRB_LOC_CTRL_REQUEST_ACCESS));
    assert_eq!(
        crb.read(REG_LOC_STATE, 4),
        u64::from(
            CRB_LOC_STATE_TPM_ESTABLISHED | CRB_LOC_STATE_LOC_ASSIGNED | CRB_LOC_STATE_TPM_REG_VALID_STS
        )
    );
    assert_eq!(crb.read(REG_LOC_STS, 4), u64::from(CRB_LOC_STS_GRANTED));

    // Initial power state is idle (`tpmIdle = 1`), cmdReady clears it, goIdle sets it.
    assert_eq!(crb.read(REG_CTRL_STS, 4), u64::from(CRB_CTRL_STS_TPM_IDLE));
    crb.write(REG_CTRL_REQ, 4, u64::from(CRB_CTRL_REQ_CMD_READY));
    assert_eq!(crb.read(REG_CTRL_REQ, 4), 0);
    assert_eq!(crb.read(REG_CTRL_STS, 4), 0);

    // Data buffer 1/2/4/8-byte read/write verification.
    crb.write(REG_DATA_BUFFER, 1, 0xAA);
    crb.write(REG_DATA_BUFFER + 1, 1, 0xBB);
    assert_eq!(crb.read(REG_DATA_BUFFER, 2), 0xBBAA);
    crb.write(REG_DATA_BUFFER + 4, 2, 0x1234);
    assert_eq!(crb.read(REG_DATA_BUFFER + 4, 2), 0x1234);
    crb.write(REG_DATA_BUFFER + 8, 4, 0xDEAD_BEEF);
    assert_eq!(crb.read(REG_DATA_BUFFER + 8, 4), 0xDEAD_BEEF);
    crb.write(REG_DATA_BUFFER + 16, 8, 0x0102_0304_0506_0708);
    assert_eq!(crb.read(REG_DATA_BUFFER + 16, 8), 0x0102_0304_0506_0708);

    // Execute TPM2_Startup(CLEAR) via CRB MMIO.
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    let rsp = crb_transact(&crb, &startup);
    assert_eq!(parse_rsp_header(&rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    // Verify cancel, int_enable, and read-only immutability.
    crb.write(REG_CTRL_CANCEL, 4, 1);
    assert_eq!(crb.read(REG_CTRL_CANCEL, 4), 1);
    crb.write(REG_CTRL_CANCEL, 4, 0);
    assert_eq!(crb.read(REG_CTRL_CANCEL, 4), 0);
    crb.write(REG_CTRL_INT_ENABLE, 4, 0x8000_0001);
    assert_eq!(crb.read(REG_CTRL_INT_ENABLE, 4), 0x8000_0001);
    crb.write(REG_CTRL_CMD_SIZE, 4, 123);
    assert_eq!(crb.read(REG_CTRL_CMD_SIZE, 4), TPM_CRB_DATA_BUFFER_SIZE as u64);

    // Malformed command length (< 10 bytes) returns TPM_RC_COMMAND_SIZE without panicking.
    let malformed = [0x80u8, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x01, 0x44];
    let bad_len_rsp = crb_transact(&crb, &malformed);
    assert_eq!(parse_rsp_header(&bad_len_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_COMMAND_SIZE));

    // Transition back to idle and relinquish locality.
    crb.write(REG_CTRL_REQ, 4, u64::from(CRB_CTRL_REQ_GO_IDLE));
    assert_eq!(crb.read(REG_CTRL_STS, 4), u64::from(CRB_CTRL_STS_TPM_IDLE));
    crb.write(REG_LOC_CTRL, 4, u64::from(CRB_LOC_CTRL_RELINQUISH));
    assert_eq!(crb.read(REG_LOC_STS, 4), 0);
    assert_eq!(crb.read(REG_LOC_STATE, 4) & u64::from(CRB_LOC_STATE_LOC_ASSIGNED), 0);

    crb.shutdown();
}

#[test]
fn builtin_tpm2_commands_capabilities_random_and_pcr_extend_vector() {
    let tpm = BuiltinTpm2Backend::new();

    // 1. Startup(CLEAR) succeeds first time, returns TPM_RC_INITIALIZE on repeat.
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_INITIALIZE));

    // 2. SelfTest(full=1).
    let selftest = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_SELF_TEST, &[1]);
    assert_eq!(parse_rsp_header(&tpm.execute(&selftest)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    // 3. GetCapability(PT_FIXED): pagination (`moreData`) & exact property values.
    let mut cap_req = Vec::new();
    cap_req.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
    cap_req.extend_from_slice(&0x100u32.to_be_bytes()); // PT_FIXED start
    cap_req.extend_from_slice(&2u32.to_be_bytes()); // request 2 properties
    let rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &cap_req));
    let (tag, _, rc) = parse_rsp_header(&rsp);
    assert_eq!((tag, rc), (TPM_ST_NO_SESSIONS, TPM_RC_SUCCESS));
    assert_eq!(rsp[10], 1, "moreData must be 1 when requesting subset of PT_FIXED");
    assert_eq!(u32::from_be_bytes(rsp[11..15].try_into().unwrap()), TPM_CAP_TPM_PROPERTIES);
    assert_eq!(u32::from_be_bytes(rsp[15..19].try_into().unwrap()), 2);
    assert_eq!(u32::from_be_bytes(rsp[19..23].try_into().unwrap()), 0x100);
    assert_eq!(u32::from_be_bytes(rsp[23..27].try_into().unwrap()), 0x322E_3000); // "2.0\0"

    // Query PT_MANUFACTURER (0x105) and PT_MAX_COMMAND_SIZE (0x11E).
    let query_prop = |prop: u32| -> u32 {
        let mut b = Vec::new();
        b.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
        b.extend_from_slice(&prop.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        let r = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &b));
        assert_eq!(parse_rsp_header(&r).2, TPM_RC_SUCCESS);
        assert_eq!(u32::from_be_bytes(r[15..19].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(r[19..23].try_into().unwrap()), prop);
        u32::from_be_bytes(r[23..27].try_into().unwrap())
    };
    assert_eq!(query_prop(0x105), 0x4748_5354); // "GHST"
    assert_eq!(query_prop(0x112), 24); // PCR_COUNT
    assert_eq!(query_prop(0x11E), TPM_CRB_DATA_BUFFER_SIZE as u32);
    assert_eq!(query_prop(0x11F), TPM_CRB_DATA_BUFFER_SIZE as u32);
    assert_eq!(query_prop(0x201), 0x07); // PT_STARTUP_CLEAR (PT_VAR)
    assert_eq!(query_prop(0x207), 3); // PT_HR_TRANSIENT_AVAIL (PT_VAR)

    // 4. GetCapability(TPM_CAP_PCRS): SHA-256 bank with 24 PCRs.
    let mut pcrs_req = Vec::new();
    pcrs_req.extend_from_slice(&TPM_CAP_PCRS.to_be_bytes());
    pcrs_req.extend_from_slice(&0u32.to_be_bytes());
    pcrs_req.extend_from_slice(&1u32.to_be_bytes());
    let rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &pcrs_req));
    assert_eq!(parse_rsp_header(&rsp).2, TPM_RC_SUCCESS);
    assert_eq!(rsp[10], 0);
    assert_eq!(u32::from_be_bytes(rsp[15..19].try_into().unwrap()), 1); // 1 bank
    assert_eq!(u16::from_be_bytes(rsp[19..21].try_into().unwrap()), TPM_ALG_SHA256);
    assert_eq!(rsp[21], 3);
    assert_eq!(&rsp[22..25], &[0xFF, 0xFF, 0xFF]);

    // 5. GetCapability(TPM_CAP_COMMANDS): matches PT_TOTAL_COMMANDS.
    let total_cmds = query_prop(0x129);
    let mut cmds_req = Vec::new();
    cmds_req.extend_from_slice(&TPM_CAP_COMMANDS.to_be_bytes());
    cmds_req.extend_from_slice(&0x11Fu32.to_be_bytes());
    cmds_req.extend_from_slice(&total_cmds.to_be_bytes());
    let rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &cmds_req));
    assert_eq!(parse_rsp_header(&rsp).2, TPM_RC_SUCCESS);
    assert_eq!(rsp[10], 0);
    assert_eq!(u32::from_be_bytes(rsp[15..19].try_into().unwrap()), total_cmds);

    // 6. GetRandom(64) -> capped to 48 bytes, non-zero entropy.
    let rnd_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_RANDOM, &64u16.to_be_bytes()));
    assert_eq!(parse_rsp_header(&rnd_rsp), (TPM_ST_NO_SESSIONS, 12 + 48, TPM_RC_SUCCESS));
    assert_eq!(u16::from_be_bytes([rnd_rsp[10], rnd_rsp[11]]), 48);
    assert!(rnd_rsp[12..60].iter().any(|&b| b != 0), "random output unexpectedly all zeros");

    // 7. PCR_Read(PCR 0) initially all zeroes.
    let read_pcr0 = || -> (u32, [u8; 32]) {
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_be_bytes()); // count=1
        body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        body.push(3);
        body.extend_from_slice(&[0x01, 0x00, 0x00]); // PCR 0
        let r = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_PCR_READ, &body));
        assert_eq!(parse_rsp_header(&r), (TPM_ST_NO_SESSIONS, 62, TPM_RC_SUCCESS));
        let update_ctr = u32::from_be_bytes(r[10..14].try_into().unwrap());
        assert_eq!(u32::from_be_bytes(r[24..28].try_into().unwrap()), 1); // 1 digest
        assert_eq!(u16::from_be_bytes(r[28..30].try_into().unwrap()), 32);
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&r[30..62]);
        (update_ctr, digest)
    };
    assert_eq!(read_pcr0(), (0, [0u8; 32]));

    // 8. PCR_Extend(PCR 0) with `TPM_ST_SESSIONS` + standard PWAP auth + SHA-256("abc").
    let digest_abc = sha256(b"abc");
    let mut ext_body = Vec::new();
    ext_body.extend_from_slice(&0u32.to_be_bytes()); // pcrHandle = 0
    ext_body.extend_from_slice(&9u32.to_be_bytes()); // authSize = 9 (PWAP)
    ext_body.extend_from_slice(&0x4000_0009u32.to_be_bytes()); // TPM_RS_PW
    ext_body.extend_from_slice(&0u16.to_be_bytes()); // nonce = empty
    ext_body.push(0); // sessionAttributes = 0
    ext_body.extend_from_slice(&0u16.to_be_bytes()); // hmac = empty
    ext_body.extend_from_slice(&2u32.to_be_bytes()); // 2 digests (SHA-1 + SHA-256)
    ext_body.extend_from_slice(&TPM_ALG_SHA1.to_be_bytes());
    ext_body.extend_from_slice(&[0x11u8; 20]); // SHA-1 skipped cleanly
    ext_body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    ext_body.extend_from_slice(&digest_abc);
    let ext_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_PCR_EXTEND, &ext_body));
    assert_eq!(parse_rsp_header(&ext_rsp), (TPM_ST_SESSIONS, 19, TPM_RC_SUCCESS));

    let expected_after1 = hex_to_bytes32("589f9ffed4c477966bfb8d41f37895b08c69047df8f911d6f3b57fbe08faee8d");
    assert_eq!(read_pcr0(), (1, expected_after1));

    // Second extend with 0x5a * 32 -> verify chaining vector.
    let mut ext2 = Vec::new();
    ext2.extend_from_slice(&0u32.to_be_bytes());
    ext2.extend_from_slice(&1u32.to_be_bytes());
    ext2.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    ext2.extend_from_slice(&[0x5Au8; 32]);
    let ext2_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_PCR_EXTEND, &ext2));
    assert_eq!(parse_rsp_header(&ext2_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    let expected_after2 = hex_to_bytes32("95072dfccc2af5c28278bf4ef5f78d8530167e7d32f23eaef518db9fbb13cb55");
    assert_eq!(read_pcr0(), (2, expected_after2));

    // 9. ReadClock & TestParms & unsupported command code.
    let clk_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_READ_CLOCK, &[]));
    assert_eq!(parse_rsp_header(&clk_rsp), (TPM_ST_NO_SESSIONS, 35, TPM_RC_SUCCESS));
    assert_eq!(clk_rsp[34], 1); // safe == YES

    let tp_rsp =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_TEST_PARMS, &TPM_ALG_SHA256.to_be_bytes()));
    assert_eq!(parse_rsp_header(&tp_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    let bad_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, 0x0000_01FF, &[]));
    assert_eq!(parse_rsp_header(&bad_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_COMMAND_CODE));

    // 10. Verify TPM_CAP_ALGS, TPM_CAP_ECC_CURVES, PT_VAR pagination, and multi-PCR read.
    let mut algs_req = Vec::new();
    algs_req.extend_from_slice(&TPM_CAP_ALGS.to_be_bytes());
    algs_req.extend_from_slice(&0u32.to_be_bytes());
    algs_req.extend_from_slice(&16u32.to_be_bytes());
    let algs_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &algs_req));
    assert_eq!(parse_rsp_header(&algs_rsp).2, TPM_RC_SUCCESS);
    assert_eq!(algs_rsp[10], 0);
    assert_eq!(u32::from_be_bytes(algs_rsp[15..19].try_into().unwrap()) as usize, SUPPORTED_ALGS.len());
    for (i, &(expected_alg, expected_attrs)) in SUPPORTED_ALGS.iter().enumerate() {
        let off = 19 + i * 6;
        assert_eq!(u16::from_be_bytes(algs_rsp[off..off + 2].try_into().unwrap()), expected_alg);
        assert_eq!(u32::from_be_bytes(algs_rsp[off + 2..off + 6].try_into().unwrap()), expected_attrs);
    }

    let mut curves_req = Vec::new();
    curves_req.extend_from_slice(&TPM_CAP_ECC_CURVES.to_be_bytes());
    curves_req.extend_from_slice(&0u32.to_be_bytes());
    curves_req.extend_from_slice(&8u32.to_be_bytes());
    let curves_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &curves_req));
    assert_eq!(parse_rsp_header(&curves_rsp).2, TPM_RC_SUCCESS);
    assert_eq!(curves_rsp[10], 0);
    assert_eq!(u32::from_be_bytes(curves_rsp[15..19].try_into().unwrap()), 1);
    assert_eq!(u16::from_be_bytes(curves_rsp[19..21].try_into().unwrap()), TPM_ECC_NIST_P256);

    // Walk all PT_VAR entries in chunks of 5 to verify pagination termination.
    let mut next_prop = 0x200u32;
    let mut collected = Vec::new();
    loop {
        let mut req = Vec::new();
        req.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
        req.extend_from_slice(&next_prop.to_be_bytes());
        req.extend_from_slice(&5u32.to_be_bytes());
        let r = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &req));
        assert_eq!(parse_rsp_header(&r).2, TPM_RC_SUCCESS);
        let more = r[10];
        let cnt = u32::from_be_bytes(r[15..19].try_into().unwrap()) as usize;
        for i in 0..cnt {
            let off = 19 + i * 8;
            let id = u32::from_be_bytes(r[off..off + 4].try_into().unwrap());
            let val = u32::from_be_bytes(r[off + 4..off + 8].try_into().unwrap());
            collected.push((id, val));
            next_prop = id + 1;
        }
        if more == 0 {
            break;
        }
    }
    assert_eq!(collected.as_slice(), VAR_TPM_PROPERTIES);

    // Multi-PCR read across all 3 select bytes: PCR 0, PCR 7, PCR 23.
    let mut multi_read = Vec::new();
    multi_read.extend_from_slice(&1u32.to_be_bytes());
    multi_read.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    multi_read.push(3);
    multi_read.extend_from_slice(&[0x81, 0x00, 0x80]); // PCRs 0, 7, 23
    let mr_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_PCR_READ, &multi_read));
    assert_eq!(parse_rsp_header(&mr_rsp).2, TPM_RC_SUCCESS);
    assert_eq!(&mr_rsp[21..24], &[0x81, 0x00, 0x80]);
    assert_eq!(u32::from_be_bytes(mr_rsp[24..28].try_into().unwrap()), 3);
    assert_eq!(&mr_rsp[30..62], &expected_after2);
    assert_eq!(&mr_rsp[64..96], &[0u8; 32]);
    assert_eq!(&mr_rsp[98..130], &[0u8; 32]);

    // TestParms with KEYEDHASH + HMAC(SHA256) succeeds; KEYEDHASH + HMAC(SHA1) returns RC_HASH.
    let kh_sha256 =
        [TPM_ALG_KEYEDHASH.to_be_bytes(), TPM_ALG_HMAC.to_be_bytes(), TPM_ALG_SHA256.to_be_bytes()].concat();
    assert_eq!(
        parse_rsp_header(&tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_TEST_PARMS, &kh_sha256))),
        (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS)
    );
    let kh_sha1 =
        [TPM_ALG_KEYEDHASH.to_be_bytes(), TPM_ALG_HMAC.to_be_bytes(), TPM_ALG_SHA1.to_be_bytes()].concat();
    assert_eq!(
        parse_rsp_header(&tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_TEST_PARMS, &kh_sha1))),
        (TPM_ST_NO_SESSIONS, 10, TPM_RC_HASH)
    );

    // 11. Shutdown(STATE) + Startup(STATE) preserves PCRs; Shutdown(CLEAR) + Startup(CLEAR) resets them.
    let shut_state = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_SHUTDOWN, &TPM_SU_STATE.to_be_bytes());
    let start_state = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_STATE.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&shut_state)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(parse_rsp_header(&tpm.execute(&start_state)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(read_pcr0(), (2, expected_after2));

    let shut = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_SHUTDOWN, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&shut)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(read_pcr0(), (0, [0u8; 32]));
}

#[test]
fn tpm_crb_routes_cleanly_at_layout_base_ipa() {
    use crate::layout::{TPM_CRB_BASE, TPM_CRB_CTRL_AREA_IPA, TPM_CRB_SIZE};
    use crate::mmio::MmioRouter;

    let crb = Arc::new(TpmCrb::new(Arc::new(BuiltinTpm2Backend::new())));
    let mut builder = MmioRouter::builder();
    builder.register(TPM_CRB_BASE, TPM_CRB_SIZE, crb);
    let router = builder.build().unwrap();

    assert_eq!(
        router.read(TPM_CRB_BASE + REG_INTF_ID, 8),
        Some((u64::from(CRB_INTF_ID_HIGH) << 32) | u64::from(CRB_INTF_ID_LOW))
    );
    assert_eq!(router.read(TPM_CRB_CTRL_AREA_IPA + 0x04, 4), Some(u64::from(CRB_CTRL_STS_TPM_IDLE)));
    assert_eq!(router.read(TPM_CRB_BASE + REG_CTRL_RSP_PA_LOW, 8), Some(TPM_CRB_DATA_BUFFER_IPA));
}

#[test]
fn tpm_crb_new_at_reports_configurable_x86_and_64bit_data_buffer_gpa() {
    // Standard x86_64 Q35 TPM CRB base GPA (`0xFED4_0000` -> data buffer at `0xFED4_0080`).
    const X86_BASE: u64 = 0xFED4_0000;
    const X86_DATA_BUF: u64 = X86_BASE + REG_DATA_BUFFER;
    let crb_x86 = TpmCrb::new_at(Arc::new(BuiltinTpm2Backend::new()), X86_BASE);
    assert_eq!(crb_x86.read(REG_CTRL_CMD_PA_LOW, 4), X86_DATA_BUF);
    assert_eq!(crb_x86.read(REG_CTRL_CMD_PA_HIGH, 4), 0);
    assert_eq!(crb_x86.read(REG_CTRL_CMD_PA_LOW, 8), X86_DATA_BUF);
    assert_eq!(crb_x86.read(REG_CTRL_RSP_PA_LOW, 4), X86_DATA_BUF);
    assert_eq!(crb_x86.read(REG_CTRL_RSP_PA_HIGH, 4), 0);
    assert_eq!(crb_x86.read(REG_CTRL_RSP_PA_LOW, 8), X86_DATA_BUF);

    // High 64-bit base GPA exercises non-zero `PA_HIGH` registers too.
    const HIGH_BASE: u64 = 0x0000_0002_FED4_0000;
    const HIGH_DATA_BUF: u64 = HIGH_BASE + REG_DATA_BUFFER;
    let crb_hi = TpmCrb::new_at(Arc::new(BuiltinTpm2Backend::new()), HIGH_BASE);
    assert_eq!(crb_hi.read(REG_CTRL_CMD_PA_LOW, 4), 0xFED4_0080);
    assert_eq!(crb_hi.read(REG_CTRL_CMD_PA_HIGH, 4), 0x0000_0002);
    assert_eq!(crb_hi.read(REG_CTRL_CMD_PA_LOW, 8), HIGH_DATA_BUF);
    assert_eq!(crb_hi.read(REG_CTRL_RSP_PA_LOW, 4), 0xFED4_0080);
    assert_eq!(crb_hi.read(REG_CTRL_RSP_PA_HIGH, 4), 0x0000_0002);
    assert_eq!(crb_hi.read(REG_CTRL_RSP_PA_LOW, 8), HIGH_DATA_BUF);
}

#[test]
fn builtin_tpm2_rng_fails_closed_without_fallback_on_getentropy_error() {
    let mut buf = [0xAAu8; 32];
    let res = super::builtin::fill_random_with(&mut buf, |_| -1);
    assert_eq!(res, Err(TPM_RC_FAILURE));
    assert_eq!(buf, [0xAAu8; 32], "failed CSPRNG must not synthesize fallback output");

    let mut ok_buf = [0u8; 32];
    let ok = super::builtin::fill_random_with(&mut ok_buf, |chunk| {
        chunk.fill(0x55);
        0
    });
    assert_eq!(ok, Ok(()));
    assert_eq!(ok_buf, [0x55u8; 32]);
}

/// Answers when the test says so.
#[derive(Default)]
pub(in crate::devices) struct Held(Mutex<Option<(Vec<u8>, Answer)>>);

impl Held {
    pub(in crate::devices) fn answer(&self, code: u32) -> Vec<u8> {
        let (command, answer) = self.0.lock().unwrap().take().unwrap();
        answer(tpm2_simple_response(code));
        command
    }
}

impl TpmBackend for Held {
    fn execute(&self, _: &[u8]) -> Vec<u8> {
        unreachable!("the registers don't wait")
    }

    fn execute_then(&self, cmd: &[u8], answer: Answer) {
        assert!(self.0.lock().unwrap().replace((cmd.to_vec(), answer)).is_none());
    }

    fn backend_name(&self) -> &'static str {
        "held"
    }
}

/// The guest gave up on the first command, and is anywhere in its next one when the answer comes.
#[test]
fn a_late_answer_is_never_the_next_commands_and_leaves_that_one_whole() {
    let first = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_RANDOM, &[0, 8]);
    let next = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &[0, 1, 2, 3, 4]);
    let another = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &[6; 12]);
    for (written, given_up_on_another) in (1..=next.len()).flat_map(|n| [(n, false), (n, true)]) {
        let held = Arc::new(Held::default());
        let crb = TpmCrb::new(Arc::clone(&held) as Arc<dyn TpmBackend>);
        crb_write_buffer(&crb, &first);
        crb.write(REG_CTRL_START, 4, 1);
        if given_up_on_another {
            crb_write_buffer(&crb, &another);
            crb.write(REG_CTRL_START, 4, 1);
        }

        crb_write_buffer(&crb, &next[..written]);
        assert_eq!(held.answer(7), first);
        for (at, byte) in next.iter().enumerate().skip(written) {
            crb.write(REG_DATA_BUFFER + at as u64, 1, u64::from(*byte));
        }
        assert_eq!(crb.read(REG_CTRL_START, 4), 0);
        crb.write(REG_CTRL_START, 4, 1);
        assert_eq!(held.answer(8), next, "{written} bytes of it were there, {given_up_on_another}");
        assert_eq!(parse_rsp_header(&crb_read_response(&crb)).2, 8);
    }

    let held = Arc::new(Held::default());
    let crb = TpmCrb::new(Arc::clone(&held) as Arc<dyn TpmBackend>);
    for command in [&first, &next] {
        crb_write_buffer(&crb, command);
        crb.write(REG_CTRL_START, 4, 1);
    }
    assert_eq!(held.answer(7), first);
    assert_eq!(crb.read(REG_CTRL_START, 4), 0);
    assert_eq!(parse_rsp_header(&crb_read_response(&crb)).2, TPM_RC_RETRY);
    crb_write_buffer(&crb, &next);
    crb.write(REG_CTRL_START, 4, 1);
    assert_eq!(held.answer(8), next);
    assert_eq!(parse_rsp_header(&crb_read_response(&crb)).2, 8);
}

#[test]
fn a_narrow_register_write_leaves_the_bytes_beside_it_alone() {
    let crb = TpmCrb::new(Arc::new(BuiltinTpm2Backend::new()));
    for reg in [REG_CTRL_INT_ENABLE, REG_CTRL_EXT_LO, REG_CTRL_EXT_HI] {
        crb.write(reg, 4, 0x4433_2211);
        crb.write(reg + 1, 1, 0xaa);
        assert_eq!(crb.read(reg, 4), 0x4433_aa11, "{reg:#x}");
        crb.write(reg + 2, 2, 0xbbcc);
        assert_eq!(crb.read(reg, 4), 0xbbcc_aa11, "{reg:#x}");
    }
    // Over the edge of two registers.
    crb.write(REG_CTRL_EXT_LO + 2, 4, 0x0403_0201);
    assert_eq!(crb.read(REG_CTRL_EXT_LO, 8), 0xbbcc_0403_0201_aa11);
    // Bits that a 1 clears are not cleared by a write beside them.
    crb.state.lock().unwrap().ctrl_int_sts = 0x0101;
    crb.write(REG_CTRL_INT_STS + 1, 1, 1);
    assert_eq!(crb.read(REG_CTRL_INT_STS, 4), 0x01);
}

#[test]
fn a_write_beside_the_start_bit_starts_nothing_again() {
    let crb = TpmCrb::new(Arc::new(BuiltinTpm2Backend::new()));
    crb.state.lock().unwrap().ctrl_start = CRB_CTRL_START_INVOKE;
    crb.write(REG_CTRL_START + 1, 1, 0);
    let st = crb.state.lock().unwrap();
    assert!(matches!(st.next, Next::Nothing));
    assert_eq!((st.ctrl_start, st.command), (CRB_CTRL_START_INVOKE, 0));
}

#[test]
fn a_write_over_the_end_of_the_registers_reaches_the_buffer() {
    let crb = TpmCrb::new(Arc::new(BuiltinTpm2Backend::new()));
    crb.write(REG_DATA_BUFFER, 8, 0x1111_1111_1111_1111);
    crb.write(0x7c, 8, 0x4433_2211_ffff_ffff);
    assert_eq!(crb.read(REG_DATA_BUFFER, 8), 0x1111_1111_4433_2211);
    crb.write(0x7f, 2, 0x55ff);
    assert_eq!(crb.read(REG_DATA_BUFFER, 4), 0x4433_2255);
    crb.state.lock().unwrap().ctrl_start = CRB_CTRL_START_INVOKE;
    crb.write(0x7c, 8, 0);
    assert!(matches!(crb.state.lock().unwrap().next, Next::BeingWritten), "as with any write to it");
}

#[test]
fn mixed_hmac_and_policy_sessions_paginate_cleanly_in_get_capability() {
    let backend = BuiltinTpm2Backend::new();
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&backend.execute(&startup)).2, TPM_RC_SUCCESS);

    let start_session = |session_type: u8| -> u32 {
        let mut payload = Vec::new();
        payload.extend_from_slice(&TPM_RH_NULL.to_be_bytes());
        payload.extend_from_slice(&TPM_RH_NULL.to_be_bytes());
        payload.extend_from_slice(&16u16.to_be_bytes());
        payload.extend_from_slice(&[0x42u8; 16]);
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.push(session_type);
        payload.extend_from_slice(&TPM_ALG_NULL.to_be_bytes());
        payload.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        let resp = backend.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_START_AUTH_SESSION, &payload));
        assert_eq!(parse_rsp_header(&resp).2, TPM_RC_SUCCESS);
        u32::from_be_bytes(resp[10..14].try_into().unwrap())
    };

    let h_hmac = start_session(TPM_SE_HMAC);
    let h_policy = start_session(TPM_SE_POLICY);
    assert_ne!(
        h_hmac & 0xFF_FFFF,
        h_policy & 0xFF_FFFF,
        "HMAC and policy sessions must not collide on low 24-bit slot index"
    );

    let query_loaded = |prop: u32| -> (u8, Vec<u32>) {
        let mut p = Vec::new();
        p.extend_from_slice(&TPM_CAP_HANDLES.to_be_bytes());
        p.extend_from_slice(&prop.to_be_bytes());
        p.extend_from_slice(&1u32.to_be_bytes());
        let resp = backend.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &p));
        assert_eq!(parse_rsp_header(&resp).2, TPM_RC_SUCCESS);
        let more = resp[10];
        let count = u32::from_be_bytes(resp[15..19].try_into().unwrap()) as usize;
        let handles = (0..count)
            .map(|i| u32::from_be_bytes(resp[19 + i * 4..23 + i * 4].try_into().unwrap()))
            .collect();
        (more, handles)
    };

    let (more1, page1) = query_loaded(TPM_HT_HMAC_SESSION << 24);
    assert_eq!(more1, 1);
    assert_eq!(page1, vec![h_hmac]);

    let next_prop = (TPM_HT_HMAC_SESSION << 24) | ((page1[0] & 0xFF_FFFF) + 1);
    let (more2, page2) = query_loaded(next_prop);
    assert_eq!(more2, 0);
    assert_eq!(page2, vec![h_policy]);
}
