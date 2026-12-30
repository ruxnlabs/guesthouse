// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Process-wide panic hook for fuzz suites so panics inside background device/worker
//! threads never pass silently behind `let _ = handle.join()`.
//!
//! In production (`guesthouse-vmm`), any panic aborts the process. Under `cargo test`, a
//! panicking worker thread only fails the thread itself unless the caller checks `join()`.
//! This guard counts every panic whose location is outside `tests/` and fails the test
//! once all local devices and workers have shut down.

use std::panic;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};

static HOOK_ONCE: Once = Once::new();
static PRODUCT_PANICS: AtomicU64 = AtomicU64::new(0);
static FIRST_PANIC: Mutex<Option<String>> = Mutex::new(None);

fn is_test_location(file: &str) -> bool {
    file.contains("/tests/")
        || file.contains("\\tests\\")
        || file.starts_with("tests/")
        || file.starts_with("tests\\")
}

fn panic_payload(info: &panic::PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

pub fn install_panic_hook() {
    HOOK_ONCE.call_once(|| {
        let prev = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let loc = info.location();
            let is_test = loc.is_some_and(|l| is_test_location(l.file()));
            if !is_test {
                PRODUCT_PANICS.fetch_add(1, Ordering::SeqCst);
                let mut first = FIRST_PANIC.lock().unwrap_or_else(|e| e.into_inner());
                if first.is_none() {
                    let where_s = loc.map_or_else(
                        || "<unknown>".to_string(),
                        |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
                    );
                    *first = Some(format!("{where_s}: {}", panic_payload(info)));
                }
            }
            prev(info);
        }));
    });
}

pub fn assert_no_product_panics() {
    let count = PRODUCT_PANICS.load(Ordering::SeqCst);
    if count > 0 {
        let detail = FIRST_PANIC.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
        panic!("device/product code panicked {count} time(s) during fuzzing (first: {detail})");
    }
}

/// RAII guard declared first in each fuzz test so `Drop` verifies zero product panics
/// after all local devices, buses, and background worker threads have been torn down.
pub struct PanicGuard;

impl PanicGuard {
    pub fn install() -> Self {
        install_panic_hook();
        Self
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert_no_product_panics();
        }
    }
}
