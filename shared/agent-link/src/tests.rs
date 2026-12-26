use super::*;
use chacha20::ChaCha20;
use chacha20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use std::io::{self, ErrorKind, Read};

const K: &[u8] = b"00112233445566778899aabbccddeeff";
const H: &str = "0123456789abcdef0123456789abcdef";
const G: &str = "fedcba9876543210fedcba9876543210";

struct CountingReader<'a> {
    data: &'a [u8],
    pos: usize,
    chunk_limit: usize,
}

impl<'a> CountingReader<'a> {
    fn new(data: &'a [u8], chunk_limit: usize) -> Self {
        Self { data, pos: 0, chunk_limit }
    }
}

impl Read for CountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let rem = &self.data[self.pos..];
        let n = rem.len().min(buf.len()).min(self.chunk_limit);
        buf[..n].copy_from_slice(&rem[..n]);
        self.pos += n;
        Ok(n)
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for chunk in out.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
        out
    }

    fn nonce(&mut self) -> String {
        hex(&self.bytes(16))
    }
}

#[test]
fn hmac_matches_rfc_4231_vectors() {
    // Test Case 1
    assert_eq!(
        hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    // Test Case 2
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // Test Case 3
    assert_eq!(
        hex(&hmac_sha256(&[0xaa; 20], &[0xdd; 50])),
        "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
    );
    // Test Case 4
    let key4: Vec<u8> = (0x01u8..=0x19).collect();
    assert_eq!(
        hex(&hmac_sha256(&key4, &[0xcd; 50])),
        "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"
    );
    // Test Case 6 (key > 64-byte block size)
    assert_eq!(
        hex(&hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First")),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
    // Test Case 7 (key > 64-byte block size, data > 64-byte block size)
    assert_eq!(
        hex(&hmac_sha256(
            &[0xaa; 131],
            b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm."
        )),
        "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
    );
}

#[test]
fn chacha20_matches_rfc_8439_vectors() {
    // RFC 8439 Section 2.3.2 block function (counter = 1 -> byte offset 64).
    let key: [u8; 32] = std::array::from_fn(|i| i as u8);
    let nonce = decode_hex::<12>("000000090000004a00000000").unwrap();
    let mut block = [0u8; 64];
    let mut cipher = ChaCha20::new(&key.into(), &nonce.into());
    cipher.seek(64u32);
    cipher.apply_keystream(&mut block);
    assert_eq!(
        hex(&block),
        "10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4e\
         d2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e"
    );

    // RFC 8439 Section 2.4.2 encryption test vector (counter = 1).
    let nonce2 = decode_hex::<12>("000000000000004a00000000").unwrap();
    let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let mut ct = plaintext.to_vec();
    let mut cipher = ChaCha20::new(&key.into(), &nonce2.into());
    cipher.seek(64u32);
    cipher.apply_keystream(&mut ct);
    assert_eq!(
        hex(&ct),
        "6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0b\
         f91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d8\
         07ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab7793736\
         5af90bbf74a35be6b40b8eedf2785e42874d"
    );
}

#[test]
fn protocol_matches_reference_vectors() {
    let line1 = format_host_hello(H).unwrap();
    assert_eq!(line1, format!("gh-agent-2 {H}\n"));

    let (line2, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let expected_p = "cb13d21c263cebef3429e194a2c463e98257e4a2c1ba874bc1f63a52c0c13754";
    assert_eq!(line2, format!("gh-agent-2 {G} {expected_p}\n"));

    let host = HostSession::verify(K, H, line2.as_bytes()).unwrap();
    let (host_run, host_answer) = host.into_parts();
    let (guest_run, guest_answer) = guest.into_parts();

    let (run_enc, run_mac) = host_run.keys();
    let (ans_enc, ans_mac) = host_answer.keys();
    assert_eq!(hex(&run_enc), "7510dc021b50182e827ec07e955c7aea31ac14525128bd113bcdac7295257c77");
    assert_eq!(hex(&run_mac), "0c7fdbf7f110e790b03e3e7ec5073a67fa398bff94058fa5e662a3bf43a74466");
    assert_eq!(hex(&ans_enc), "a0441d953dbe035d78ad6c7d92ad50bdb9e59c69586222767344c8dea76c45c0");
    assert_eq!(hex(&ans_mac), "5b7b73039de98142f0949144e61d08274917f6a9235c5482443acc810e4250a7");
    assert_eq!(guest_run.keys(), (run_enc, run_mac));
    assert_eq!(guest_answer.keys(), (ans_enc, ans_mac));

    // run frame: "'up' # é" (9 bytes UTF-8)
    let mut run_wire = Vec::new();
    host_run.seal_to(&mut run_wire, WORD_RUN, "'up' # é".as_bytes()).unwrap();
    let expected_run_head = "run 9 6c0c7f3ce8d82ee749403ba57ae5d505df9fbc6634668541667970dbd79969d4\n";
    let expected_run_body = decode_hex::<9>("69641891527e3715eb").unwrap();
    let expected_run_tag =
        decode_hex::<32>("6fb6939a4628dbcf2850d72d59f693a43d2213c88f948bfa97fd51d78b6e4bd9").unwrap();
    let mut expected_run = Vec::new();
    expected_run.extend_from_slice(expected_run_head.as_bytes());
    expected_run.extend_from_slice(&expected_run_body);
    expected_run.extend_from_slice(&expected_run_tag);
    assert_eq!(run_wire, expected_run);
    let opened = guest_run.open_from(&mut run_wire.as_slice(), &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
    assert_eq!((opened.word.as_str(), opened.body.as_slice()), (WORD_RUN, "'up' # é".as_bytes()));

    // said frame: "up\r\n"
    let mut said_wire = Vec::new();
    guest_answer.seal_to(&mut said_wire, WORD_SAID, b"up\r\n").unwrap();
    let expected_said_head = "said 4 2082d82ba7fb1af993740b47a9215fb7bd6cb19e19325cc3612482d6205f7b2c\n";
    let expected_said_body = decode_hex::<4>("20a96608").unwrap();
    let expected_said_tag =
        decode_hex::<32>("0a08aecf96791c0283766b5724c16fe56c160101ff64dd5ed8ed657fc0b0cb5d").unwrap();
    let mut expected_said = Vec::new();
    expected_said.extend_from_slice(expected_said_head.as_bytes());
    expected_said.extend_from_slice(&expected_said_body);
    expected_said.extend_from_slice(&expected_said_tag);
    assert_eq!(said_wire, expected_said);
    let opened = host_answer
        .open_from(&mut said_wire.as_slice(), &[WORD_SAID, WORD_FAILED], MAX_ANSWER_BYTES)
        .unwrap();
    assert_eq!((opened.word.as_str(), opened.body.as_slice()), (WORD_SAID, b"up\r\n".as_slice()));

    // failed frame: empty
    let (_, guest2) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let host2 = HostSession::verify(K, H, line2.as_bytes()).unwrap();
    let (_, guest_answer2) = guest2.into_parts();
    let mut failed_wire = Vec::new();
    guest_answer2.seal_to(&mut failed_wire, WORD_FAILED, b"").unwrap();
    let expected_failed_head = "failed 0 ec730d6fcfe4552a93052cdb243f75f23961b8be54dbb93f7d3b769d0e143f96\n";
    let expected_failed_tag =
        decode_hex::<32>("b01a0d56ceef51a47844f7c138823439a63d8d442d0dba69f5c83249804102d8").unwrap();
    let mut expected_failed = Vec::new();
    expected_failed.extend_from_slice(expected_failed_head.as_bytes());
    expected_failed.extend_from_slice(&expected_failed_tag);
    assert_eq!(failed_wire, expected_failed);
    let opener = host2.send_run(&mut Vec::new(), b"'up'").unwrap();
    assert!(matches!(opener.open_answer(&mut failed_wire.as_slice()).unwrap(), Answer::Failed));
}

#[test]
fn every_single_flipped_bit_in_head_body_or_tag_is_rejected() {
    let line1 = format_host_hello(H).unwrap();
    let (line2, _) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let host = HostSession::verify(K, H, line2.as_bytes()).unwrap();
    let (run_sealer, _) = host.into_parts();
    let mut wire = Vec::new();
    run_sealer.seal_to(&mut wire, WORD_RUN, b"Get-Date; 'hello world'").unwrap();

    for byte_idx in 0..wire.len() {
        for bit in 0..8u8 {
            let mut mutated = wire.clone();
            mutated[byte_idx] ^= 1 << bit;
            let (_, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
            let (run_opener, _) = guest.into_parts();
            assert!(
                run_opener.open_from(&mut mutated.as_slice(), &[WORD_RUN], MAX_SCRIPT_BYTES).is_err(),
                "bit {bit} at byte {byte_idx} went undetected"
            );
        }
    }
}

#[test]
fn frames_from_another_session_or_wrong_direction_are_rejected() {
    let line1 = format_host_hello(H).unwrap();
    let (line2, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let host = HostSession::verify(K, H, line2.as_bytes()).unwrap();
    let (host_run, host_answer) = host.into_parts();
    let (guest_run, guest_answer) = guest.into_parts();

    // Seal a run frame and an answer frame in session (H, G).
    let mut run_wire = Vec::new();
    host_run.seal_to(&mut run_wire, WORD_RUN, b"'up'").unwrap();
    let mut ans_wire = Vec::new();
    guest_answer.seal_to(&mut ans_wire, WORD_SAID, b"up\r\n").unwrap();

    // Wrong direction: run frame given to answer opener, answer frame given to run opener.
    assert!(matches!(
        host_answer.open_from(&mut run_wire.as_slice(), &[WORD_RUN, WORD_SAID], MAX_ANSWER_BYTES),
        Err(Error::BadHead)
    ));
    assert!(matches!(
        guest_run.open_from(&mut ans_wire.as_slice(), &[WORD_RUN, WORD_SAID], MAX_SCRIPT_BYTES),
        Err(Error::BadHead)
    ));

    // Another session with a different guest nonce rejects the earlier answer.
    let g2 = "00000000000000000000000000000001";
    let (line2_b, _) = GuestSession::start(K, line1.as_bytes(), g2).unwrap();
    let host_b = HostSession::verify(K, H, line2_b.as_bytes()).unwrap();
    let opener_b = host_b.send_run(&mut Vec::new(), b"'up'").unwrap();
    assert!(matches!(opener_b.open_answer(&mut ans_wire.as_slice()), Err(Error::BadHead)));

    // Another session with a different host nonce rejects the earlier run frame.
    let h2 = "ffffffffffffffffffffffffffffffff";
    let line1_c = format_host_hello(h2).unwrap();
    let (_, guest_c) = GuestSession::start(K, line1_c.as_bytes(), G).unwrap();
    let (run_opener_c, _) = guest_c.into_parts();
    assert!(matches!(
        run_opener_c.open_from(&mut run_wire.as_slice(), &[WORD_RUN], MAX_SCRIPT_BYTES),
        Err(Error::BadHead)
    ));
}

#[test]
fn length_bounds_leading_zeros_nine_digits_and_failed_nonzero_are_rejected_at_head() {
    let line1 = format_host_hello(H).unwrap();
    let (line2, _) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let host = HostSession::verify(K, H, line2.as_bytes()).unwrap();
    let (run_sealer, _) = host.into_parts();
    let (_, run_mac) = run_sealer.keys();

    let make_head = |word: &str, len_str: &str| {
        let tag = hmac_sha256(&run_mac, format!("head {word} {len_str}").as_bytes());
        format!("{word} {len_str} {}\n", hex(&tag)).into_bytes()
    };

    // Syntactically malformed lengths, even with a matching MAC over the text.
    for bad_len in ["00", "01", "0123", "100000000", "999999999", "+1", "-1", "", "1a"] {
        let mut wire = make_head(WORD_RUN, bad_len);
        wire.extend_from_slice(&[0u8; 64]);
        let (_, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
        let (opener, _) = guest.into_parts();
        let mut reader = CountingReader::new(&wire, 8);
        assert!(matches!(opener.read_head(&mut reader, &[WORD_RUN], MAX_SCRIPT_BYTES), Err(Error::BadHead)));
    }

    // Valid MAC, valid syntax, but exceeds max_len: rejected without reading body bytes.
    let over = MAX_SCRIPT_BYTES + 1;
    let mut over_wire = make_head(WORD_RUN, &over.to_string());
    let head_len = over_wire.len();
    over_wire.extend_from_slice(b"body_bytes_that_must_not_be_read");
    let (_, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let (opener, _) = guest.into_parts();
    let mut reader = CountingReader::new(&over_wire, 16);
    assert!(matches!(opener.read_head(&mut reader, &[WORD_RUN], MAX_SCRIPT_BYTES), Err(Error::TooLong)));
    assert_eq!(reader.pos, head_len, "no body byte may be read after a rejected header");

    // `failed` with non-zero length is rejected at the header.
    let (_, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let (_, ans_sealer) = guest.into_parts();
    let (_, ans_mac) = ans_sealer.keys();
    let tag = hmac_sha256(&ans_mac, b"head failed 1");
    let mut bad_failed = format!("failed 1 {}\n", hex(&tag)).into_bytes();
    let failed_head_len = bad_failed.len();
    bad_failed.extend_from_slice(&[0u8; 33]);
    let host2 = HostSession::verify(K, H, line2.as_bytes()).unwrap();
    let (_, ans_opener) = host2.into_parts();
    let mut reader = CountingReader::new(&bad_failed, 8);
    assert!(matches!(
        ans_opener.read_head(&mut reader, &[WORD_SAID, WORD_FAILED], MAX_ANSWER_BYTES),
        Err(Error::TooLong)
    ));
    assert_eq!(reader.pos, failed_head_len);

    // Header longer than 128 bytes is rejected before reading past MAX_HEAD_BYTES.
    let huge = vec![b'a'; 200];
    let (_, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let (opener, _) = guest.into_parts();
    let mut reader = CountingReader::new(&huge, 16);
    assert!(matches!(opener.read_head(&mut reader, &[WORD_RUN], MAX_SCRIPT_BYTES), Err(Error::BadHead)));
    assert_eq!(reader.pos, MAX_HEAD_BYTES);
}

#[test]
fn token_length_and_handshake_format_rules_hold() {
    assert!(!token_fits(&[b'a'; 31]));
    assert!(token_fits(&[b'a'; 32]));
    assert!(token_fits(&[b'a'; 128]));
    assert!(!token_fits(&[b'a'; 129]));

    let line1 = format_host_hello(H).unwrap();
    assert!(matches!(GuestSession::start(&[b'k'; 31], line1.as_bytes(), G), Err(Error::BadToken)));
    assert!(matches!(GuestSession::start(&[b'k'; 129], line1.as_bytes(), G), Err(Error::BadToken)));
    assert!(GuestSession::start(&[b'k'; 128], line1.as_bytes(), G).is_ok());

    // CRLF, uppercase hex, extra spaces and wrong protocol are rejected.
    for bad in [
        format!("gh-agent-2 {H}\r\n"),
        format!("gh-agent-2 {}\n", H.to_uppercase()),
        format!("gh-agent-2 {H} extra\n"),
        format!("gh-agent-1 {H}\n"),
        format!("gh-agent-2 {}\n", &H[..31]),
        format!("gh-agent-2 {H}"),
    ] {
        assert!(parse_host_hello(bad.as_bytes()).is_err(), "{bad:?}");
    }

    // Wrong proof in line 2 is rejected as BadProof.
    let (line2, _) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let mut bad_line2 = line2.into_bytes();
    let flip_at = bad_line2.len() - 2;
    bad_line2[flip_at] = if bad_line2[flip_at] == b'0' { b'1' } else { b'0' };
    assert!(matches!(HostSession::verify(K, H, &bad_line2), Err(Error::BadProof)));
}

#[test]
fn read_guest_hello_tells_empty_close_apart_from_partial_or_timeout() {
    assert!(matches!(read_guest_hello(&mut &b""[..]), Err(ReadHelloError::EmptyClose)));

    struct FailOnce(ErrorKind);
    impl Read for FailOnce {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }
    }
    assert!(matches!(
        read_guest_hello(&mut FailOnce(ErrorKind::ConnectionReset)),
        Err(ReadHelloError::EmptyClose)
    ));
    assert!(matches!(read_guest_hello(&mut FailOnce(ErrorKind::TimedOut)), Err(ReadHelloError::Other(_))));

    // Partial line before EOF or reset is NOT EmptyClose.
    assert!(matches!(read_guest_hello(&mut &b"g"[..]), Err(ReadHelloError::Other(Error::UnexpectedEof))));
    struct OneThenReset(bool);
    impl Read for OneThenReset {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.0 {
                self.0 = true;
                buf[0] = b'g';
                Ok(1)
            } else {
                Err(io::Error::from(ErrorKind::ConnectionReset))
            }
        }
    }
    assert!(matches!(read_guest_hello(&mut OneThenReset(false)), Err(ReadHelloError::Other(_))));
}

#[test]
fn large_payload_round_trips_across_chunk_boundaries() {
    let line1 = format_host_hello(H).unwrap();
    let (line2, guest) = GuestSession::start(K, line1.as_bytes(), G).unwrap();
    let host = HostSession::verify(K, H, line2.as_bytes()).unwrap();
    let mut rng = XorShift64(0x1234_5678_9abc_def0);
    // Larger than two 64 KiB chunks and not aligned to 64 bytes.
    let payload = rng.bytes((128 << 10) + 137);
    let mut wire = Vec::new();
    let _opener = host.send_run(&mut wire, &payload).unwrap();
    let (run_opener, _) = guest.into_parts();
    let mut reader = CountingReader::new(&wire, 4093);
    let frame = run_opener.open_from(&mut reader, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
    assert_eq!(frame.body, payload);
}

#[test]
fn truncate_utf8_never_splits_a_character() {
    assert_eq!(truncate_utf8("hello", 5), "hello");
    assert_eq!(truncate_utf8("hello", 10), "hello");
    assert_eq!(truncate_utf8("hello", 3), "hel");
    assert_eq!(truncate_utf8("aéb", 2), "a");
    assert_eq!(truncate_utf8("aéb", 3), "aé");
    assert_eq!(truncate_utf8("a✓b", 3), "a");
    assert_eq!(truncate_utf8("a✓b", 4), "a✓");
    assert_eq!(truncate_utf8("a🦀b", 4), "a");
    assert_eq!(truncate_utf8("a🦀b", 5), "a🦀");
    assert_eq!(truncate_utf8("🦀", 3), "");
}

#[test]
fn random_frames_and_corrupted_inputs_through_both_readers() {
    let mut rng = XorShift64(0xdead_beef_cafe_babe);
    let mut accepted = 0usize;
    let mut rejected = 0usize;

    // 600 valid exchanges across both directions with fragmented reads.
    for _ in 0..300 {
        let token_len = 32 + (rng.next() as usize % (MAX_TOKEN_BYTES - MIN_TOKEN_BYTES + 1));
        let token = rng.bytes(token_len);
        let h = rng.nonce();
        let g = rng.nonce();
        let line1 = format_host_hello(&h).unwrap();
        let (line2, guest) = GuestSession::start(&token, line1.as_bytes(), &g).unwrap();
        let host = HostSession::verify(&token, &h, line2.as_bytes()).unwrap();

        let script_len = match rng.next() % 5 {
            0 => 0,
            1 => 1,
            2 => 64,
            _ => rng.next() as usize % 2048,
        };
        let script = rng.bytes(script_len);
        let mut run_wire = Vec::new();
        let answer_opener = host.send_run(&mut run_wire, &script).unwrap();

        let (run_opener, answer_sealer) = guest.into_parts();
        let chunk = 1 + (rng.next() as usize % 137);
        let opened = run_opener
            .open_from(&mut CountingReader::new(&run_wire, chunk), &[WORD_RUN], MAX_SCRIPT_BYTES)
            .unwrap();
        assert_eq!(opened.body, script);
        accepted += 1;

        let mut ans_wire = Vec::new();
        if rng.next().is_multiple_of(4) {
            answer_sealer.seal_to(&mut ans_wire, WORD_FAILED, b"").unwrap();
            let got = answer_opener.open_answer(&mut CountingReader::new(&ans_wire, chunk)).unwrap();
            assert!(matches!(got, Answer::Failed));
        } else {
            let ans_len = rng.next() as usize % 2048;
            let ans = rng.bytes(ans_len);
            answer_sealer.seal_to(&mut ans_wire, WORD_SAID, &ans).unwrap();
            let got = answer_opener.open_answer(&mut CountingReader::new(&ans_wire, chunk)).unwrap();
            match got {
                Answer::Said(bytes) => assert_eq!(bytes, ans),
                Answer::Failed => panic!("expected said"),
            }
        }
        accepted += 1;

        // Mutate the captured wire buffers in several ways and ensure both readers reject them.
        for wire in [&run_wire, &ans_wire] {
            for kind in 0..4 {
                let mut bad = wire.clone();
                match kind {
                    0 => {
                        let at = rng.next() as usize % bad.len();
                        bad[at] ^= 1u8 << (rng.next() as u8 % 8);
                    }
                    1 => {
                        let cut = rng.next() as usize % bad.len();
                        bad.truncate(cut);
                    }
                    2 => {
                        let len = rng.next() as usize % 256;
                        bad = rng.bytes(len);
                    }
                    _ => {
                        // Wrong key (fresh guest nonce).
                        let g_other = rng.nonce();
                        let (_, guest_other) =
                            GuestSession::start(&token, line1.as_bytes(), &g_other).unwrap();
                        let (op, _) = guest_other.into_parts();
                        assert!(
                            op.open_from(
                                &mut bad.as_slice(),
                                &[WORD_RUN, WORD_SAID, WORD_FAILED],
                                MAX_SCRIPT_BYTES
                            )
                            .is_err()
                        );
                        rejected += 1;
                        continue;
                    }
                }
                let (_, guest_check) = GuestSession::start(&token, line1.as_bytes(), &g).unwrap();
                let (run_op, _) = guest_check.into_parts();
                let host_check = HostSession::verify(&token, &h, line2.as_bytes()).unwrap();
                let (_, ans_op) = host_check.into_parts();
                if std::ptr::eq(wire, &run_wire) {
                    assert!(run_op.open_from(&mut bad.as_slice(), &[WORD_RUN], MAX_SCRIPT_BYTES).is_err());
                } else {
                    assert!(
                        ans_op
                            .open_from(&mut bad.as_slice(), &[WORD_SAID, WORD_FAILED], MAX_ANSWER_BYTES)
                            .is_err()
                    );
                }
                rejected += 1;
            }
        }
    }

    // Pure random bytes against handshake parsers never panic and are rejected.
    for _ in 0..500 {
        let len = rng.next() as usize % 200;
        let junk = rng.bytes(len);
        if parse_host_hello(&junk).is_err() {
            rejected += 1;
        }
        if parse_guest_hello(&junk).is_err() {
            rejected += 1;
        }
        let _ = read_guest_hello(&mut junk.as_slice());
    }

    assert!(accepted >= 600, "too few accepted frames: {accepted}");
    assert!(rejected >= 2400, "too few rejected frames: {rejected}");
}
