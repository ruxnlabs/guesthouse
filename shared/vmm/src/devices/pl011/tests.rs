// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::fs;
use std::io::Write;
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

use super::*;
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::os::test_link;

struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
pub(super) fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool, msg: &str) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out: {msg}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn pl011_tx_output_rx_irq_lifecycle_and_primecell_ids() {
    let irq = Arc::new(FakeIrqSink::new());
    let captured = Arc::new(Mutex::new(Vec::new()));
    let uart = Pl011::with_writer(irq.clone(), Some(Box::new(SharedBuf(captured.clone()))));

    // Verify PrimeCell IDs at 0xFE0..0xFFC.
    for (i, &expected) in PL011_IDS.iter().enumerate() {
        assert_eq!(uart.read(0xfe0 + (i as u64) * 4, 4), u64::from(expected));
    }

    // Initial flags: TXFE | RXFE.
    assert_eq!(uart.read(UARTFR, 4), u64::from(FR_TXFE | FR_RXFE));

    // TX line-buffered output flushes on '\n'.
    for &b in b"UEFI boot ok\n" {
        uart.write(UARTDR, 4, u64::from(b));
    }
    assert_eq!(*captured.lock().unwrap(), b"UEFI boot ok\n");

    // Partial line flushes explicitly via flush().
    for &b in b"partial" {
        uart.write(UARTDR, 4, u64::from(b));
    }
    assert_eq!(*captured.lock().unwrap(), b"UEFI boot ok\n");
    uart.flush();
    assert_eq!(*captured.lock().unwrap(), b"UEFI boot ok\npartial");

    // Enable RXIM only, inject RX bytes, verify SPI 33 assertion and deassertion on drain.
    uart.write(UARTICR, 4, u64::from(INT_MASK_ALL));
    uart.write(UARTIMSC, 4, u64::from(INT_RX));
    assert!(irq.take_events().is_empty());

    uart.inject_rx(b"hi");
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_PL011, level: true }]);
    assert_eq!(uart.read(UARTFR, 4) & u64::from(FR_RXFE), 0);
    assert_eq!(uart.read(UARTMIS, 4), u64::from(INT_RX));

    assert_eq!(uart.read(UARTDR, 4), u64::from(b'h'));
    // One byte still remains in FIFO, so IRQ stays asserted.
    assert!(irq.take_events().is_empty());

    assert_eq!(uart.read(UARTDR, 4), u64::from(b'i'));
    // FIFO drained -> RXFE set and SPI 33 deasserted.
    assert_ne!(uart.read(UARTFR, 4) & u64::from(FR_RXFE), 0);
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_PL011, level: false }]);
}

#[test]
fn pl011_writes_to_console_log_file() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("console.log");
    let irq = Arc::new(FakeIrqSink::new());
    {
        let uart = Pl011::new(irq, Some(&log_path)).unwrap();
        for &b in b"hello console\n" {
            uart.write(UARTDR, 1, u64::from(b));
        }
    }
    let content = fs::read_to_string(&log_path).unwrap();
    assert_eq!(content, "hello console\n");
}

#[test]
fn a_console_log_keeps_what_the_guest_said_before_it_restarted_within_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("console.log");
    let said = |line: &str| {
        let uart = Pl011::new_with_cap(Arc::new(FakeIrqSink::new()), Some(&log_path), 512).unwrap();
        for b in line.bytes() {
            uart.write(UARTDR, 1, u64::from(b));
        }
        drop(uart);
        fs::read_to_string(&log_path).unwrap()
    };
    assert_eq!(said("before\n"), "before\n");
    assert_eq!(said("after\n"), "before\nafter\n");
    // The size counts for all of them together, and then the start stays and the newest.
    said(&"many words\n".repeat(40));
    let kept = said(&format!("{}the newest\n", "and more\n".repeat(10)));
    assert!(kept.len() <= 512, "{}", kept.len());
    assert!(kept.starts_with("before\nafter\nmany words\n") && kept.ends_with("and more\nthe newest\n"));
}

#[test]
fn t_console_1_pl011_caps_console_log_size_enforces_0600_and_rejects_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("console.log");
    let irq = Arc::new(FakeIrqSink::new());
    let cap: u64 = 4096;
    {
        let uart = Pl011::new_with_cap(irq.clone(), Some(&log_path), cap).unwrap();
        #[cfg(unix)]
        {
            let mode = std::os::unix::fs::MetadataExt::mode(&fs::symlink_metadata(&log_path).unwrap());
            assert_eq!(mode & 0o777, 0o600, "console.log must have 0600 mode");
        }

        // Write 64 KiB (> cap) through UARTDR including newlines and full buffers.
        for i in 0..(cap * 16) {
            let b = if i % 64 == 63 { b'\n' } else { b'A' };
            uart.write(UARTDR, 1, u64::from(b));
        }
        uart.flush();
    }
    let len = fs::metadata(&log_path).unwrap().len();
    assert!(len <= cap, "console.log size {len} exceeded cap {cap}");
    assert!(len > cap / 2, "console.log lost its start: {len}");

    // Symlink target must be rejected via O_NOFOLLOW.
    let real_file = dir.path().join("target.txt");
    fs::write(&real_file, b"untouched").unwrap();
    let link_path = dir.path().join("symlink.log");
    if test_link(&real_file, &link_path) {
        assert!(Pl011::new(irq, Some(&link_path)).is_err(), "symlink console.log must be rejected");
    }
    assert_eq!(fs::read(&real_file).unwrap(), b"untouched");
}

#[test]
fn a_log_that_fails_is_not_written_to_again() {
    struct Full(Arc<Mutex<usize>>);
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            *self.0.lock().unwrap() += 1;
            Err(io::ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let tries = Arc::new(Mutex::new(0));
    let uart = Pl011::with_writer(Arc::new(FakeIrqSink::new()), Some(Box::new(Full(tries.clone()))));
    for _ in 0..3 {
        uart.write(UARTDR, 1, u64::from(b'\n'));
    }
    uart.flush();
    assert_eq!(*tries.lock().unwrap(), 1);
}

#[test]
fn a_guest_that_clears_the_receive_interrupt_is_told_of_what_it_has_not_read() {
    let irq = Arc::new(FakeIrqSink::new());
    let uart = Pl011::with_writer(irq.clone(), None);
    uart.inject_rx(b"ab");
    // As a driver does when it starts: clear everything, then ask for interrupts.
    uart.write(UARTICR, 4, u64::from(INT_MASK_ALL));
    assert_eq!(uart.read(UARTRIS, 4), u64::from(INT_RX));
    uart.write(UARTIMSC, 4, u64::from(INT_RX));
    let raised = |level| [IrqEvent::Spi { intid: INTID_PL011, level }];
    assert_eq!(irq.take_events(), raised(true));
    uart.read(UARTDR, 4);
    uart.write(UARTICR, 4, u64::from(INT_RX));
    assert!(irq.take_events().is_empty(), "one is left");
    uart.read(UARTDR, 4);
    assert_eq!(irq.take_events(), raised(false));
    assert_eq!(uart.read(UARTRIS, 4), 0);
}

#[test]
fn in_loopback_the_guest_reads_what_it_sends_and_nothing_else() {
    let irq = Arc::new(FakeIrqSink::new());
    let uart = Pl011::with_writer(irq.clone(), None);
    uart.write(UARTIMSC, 4, u64::from(INT_RX));
    uart.write(UARTCR, 4, u64::from(0x0301 | CR_LBE));
    uart.inject_rx(b"from outside");
    assert_eq!(uart.rx_pending(), 0);
    uart.write(UARTDR, 4, 0x5a);
    assert_eq!(irq.take_events(), [IrqEvent::Spi { intid: INTID_PL011, level: true }]);
    assert_eq!(uart.read(UARTDR, 4), 0x5a);
    for _ in 0..2 * RX_FIFO_CAP {
        uart.write(UARTDR, 4, 1);
    }
    assert_eq!(uart.rx_pending(), RX_FIFO_CAP);
    uart.write(UARTCR, 4, 0x0301);
    while uart.rx_pending() != 0 {
        uart.read(UARTDR, 4);
    }
    uart.write(UARTDR, 4, 0x5a);
    assert_eq!(uart.rx_pending(), 0);
    uart.inject_rx(b"x");
    assert_eq!(uart.rx_pending(), 1);
}

#[test]
fn a_reset_empties_the_uart_and_lets_go_of_its_interrupt() {
    let irq = Arc::new(FakeIrqSink::new());
    let captured = Arc::new(Mutex::new(Vec::new()));
    let uart = Pl011::with_writer(irq.clone(), Some(Box::new(SharedBuf(captured.clone()))));
    for (reg, value) in [(UARTIBRD, 13), (UARTLCR_H, 0x70), (UARTCR, 0x381), (UARTIMSC, 0x70)] {
        uart.write(reg, 4, value);
    }
    uart.write(UARTDR, 4, u64::from(b'a'));
    irq.take_events();
    uart.reset();
    assert_eq!(irq.take_events(), [IrqEvent::Spi { intid: INTID_PL011, level: false }]);
    let read = |reg| uart.read(reg, 4);
    assert_eq!([UARTIBRD, UARTLCR_H, UARTCR, UARTIFLS, UARTIMSC].map(read), [0, 0, 0x300, 0x12, 0]);
    assert_eq!((read(UARTRIS), uart.rx_pending()), (u64::from(INT_TX), 0));
    // The log goes on where it was.
    uart.write(UARTDR, 4, u64::from(b'\n'));
    assert_eq!(*captured.lock().unwrap(), b"a\n");
}

#[test]
fn uefi_key_translation_covers_common_boot_and_ascii_keys() {
    assert_eq!(uefi_qcode_to_bytes("spc"), Some(&b" "[..]));
    assert_eq!(uefi_qcode_to_bytes("ret"), Some(&b"\r"[..]));
    assert_eq!(uefi_qcode_to_bytes("esc"), Some(&b"\x1b"[..]));
    assert_eq!(uefi_qcode_to_bytes("tab"), Some(&b"\t"[..]));
    assert_eq!(uefi_qcode_to_bytes("backspace"), Some(&b"\x08"[..]));
    assert_eq!(uefi_qcode_to_bytes("up"), Some(&b"\x1b[A"[..]));
    assert_eq!(uefi_qcode_to_bytes("down"), Some(&b"\x1b[B"[..]));
    assert_eq!(uefi_qcode_to_bytes("right"), Some(&b"\x1b[C"[..]));
    assert_eq!(uefi_qcode_to_bytes("left"), Some(&b"\x1b[D"[..]));
    assert_eq!(uefi_qcode_to_bytes("a"), Some(&b"a"[..]));
    assert_eq!(uefi_qcode_to_bytes("shift"), None);

    assert_eq!(uefi_evdev_to_bytes(57), Some(&b" "[..]));
    assert_eq!(uefi_evdev_to_bytes(28), Some(&b"\r"[..]));
    assert_eq!(uefi_evdev_to_bytes(103), Some(&b"\x1b[A"[..]));
    assert_eq!(uefi_evdev_to_bytes(42), None);
}
