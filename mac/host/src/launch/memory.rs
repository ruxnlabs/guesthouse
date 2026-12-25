// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host memory budgeting, BAR 2 overrides, Kosmodrom startup and Guesthouse-Bus options.

use super::{LINUX, Launch, WINDOWS};
use std::path::Path;

/// Environment variable overriding `Launch::host_swap_mb` in development/lane tests.
pub const HOST_SWAP_MB_ENV: &str = "GUESTHOUSE_HOST_SWAP_MB";

/// Development-only override for `Launch::host_swap_mb`.
pub fn host_swap_mb_override() -> Option<u64> {
    crate::environment::text(HOST_SWAP_MB_ENV)?.trim().parse::<u64>().ok()
}

/// The option ROM of Kosmodrom's device, built by `mac/kosmfb`: in the machine's folder, or
/// else beside the bundled firmware, where the app has it. With neither the machine starts with no
/// firmware picture, and the screen is dark until the guest's driver is up.
pub const KOSM_ROM_FILE: &str = "kosmfb.rom";

/// Kosmodrom's half on the Mac, beside `guesthouse-pvg-host` (`mac/build-kosm-host.sh`).
pub const KOSM_DYLIB: &str = "libkosm_host.dylib";

/// Default BAR 2 shared hostmem size in MiB for Kosmodrom guests when the VMM supports `hostmem-size`.
pub const DEFAULT_HOSTMEM_MB: u64 = 2048;
/// Environment variable overriding the BAR 2 hostmem size in MiB (`0` disables it).
pub const HOSTMEM_ENV: &str = "GUESTHOUSE_HOSTMEM_MB";
/// Total Mac RAM threshold (16 GiB) at or below which automatic BAR 2 hostmem is capped conservatively.
pub const COMPACT_HOST_RAM_MB: u64 = 16 * 1024;
/// Maximum automatic BAR 2 hostmem size in MiB on Macs with `<= COMPACT_HOST_RAM_MB` unified RAM.
pub const COMPACT_MAX_HOSTMEM_MB: u64 = 1024;
/// Minimum automatic BAR 2 hostmem size in MiB so sparse GPU hostmem stays active even when
/// guest RAM and lazy host swap are tight; explicit `GUESTHOUSE_HOSTMEM_MB=0` still disables it.
pub const MIN_AUTO_HOSTMEM_MB: u64 = 512;
/// Host OS memory headroom reserved when budgeting VM commitment against `hw.memsize`.
pub const HOST_MEMORY_RESERVE_MB: u64 = 4096;

fn dev_env(name: &str) -> Option<String> {
    crate::environment::development(name)?.into_string().ok()
}

fn parse_hostmem_override(env_override: Option<&str>) -> Option<u64> {
    match env_override?.trim().parse::<u64>().ok()? {
        0 => Some(0),
        mb if mb.is_power_of_two() && (256..=16384).contains(&mb) => Some(mb),
        _ => None,
    }
}

fn largest_bar2_power_of_two(limit_mb: u64) -> u64 {
    for candidate in [2048, 1024, 512, 256] {
        if limit_mb >= candidate {
            return candidate;
        }
    }
    0
}

/// Host memory commitment (`guest_ram_mb + hostmem_bar2_mb + host_swap_mb`) evaluated against
/// macOS unified memory (`hw.memsize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudget {
    pub host_ram_mb: u64,
    pub safe_budget_mb: u64,
    pub guest_ram_mb: u64,
    pub hostmem_bar2_mb: u64,
    pub host_swap_mb: u64,
    pub total_committed_mb: u64,
    /// True when automatic BAR 2 `hostmem-size` was scaled below `DEFAULT_HOSTMEM_MB`.
    pub hostmem_scaled: bool,
    /// True when `total_committed_mb` exceeds `safe_budget_mb` on a host with known `hw.memsize`.
    pub overcommitted: bool,
}

impl MemoryBudget {
    /// Structured log line emitted when automatic BAR 2 was scaled down or commitment exceeds
    /// the host's safe budget.
    pub fn log_line(&self, id: &str) -> Option<String> {
        if self.overcommitted {
            Some(format!(
                "guesthouse-agent: {id}: memory_budget warning=overcommitted host_ram_mb={} safe_budget_mb={} guest_ram_mb={} hostmem_bar2_mb={} host_swap_mb={} total_committed_mb={}",
                self.host_ram_mb,
                self.safe_budget_mb,
                self.guest_ram_mb,
                self.hostmem_bar2_mb,
                self.host_swap_mb,
                self.total_committed_mb,
            ))
        } else if self.hostmem_scaled {
            Some(format!(
                "guesthouse-agent: {id}: memory_budget scaled_hostmem_mb={} default_hostmem_mb={} host_ram_mb={} safe_budget_mb={} guest_ram_mb={} host_swap_mb={} total_committed_mb={}",
                self.hostmem_bar2_mb,
                DEFAULT_HOSTMEM_MB,
                self.host_ram_mb,
                self.safe_budget_mb,
                self.guest_ram_mb,
                self.host_swap_mb,
                self.total_committed_mb,
            ))
        } else {
            None
        }
    }
}

/// Evaluates total host commitment (`guest_ram_mb + hostmem_bar2_mb + host_swap_mb`) against
/// `host_ram_mb` and scales automatic Linux BAR 2 `hostmem-size` conservatively on tight hosts
/// (including `<= 16 GiB` unified-RAM Macs). Windows defaults to `0` so ARM64 UEFI places BAR 4
/// and loads `kosmfb.rom` reliably; explicit `GUESTHOUSE_HOSTMEM_MB` overrides or non-zero
/// `explicit_hostmem_mb` values are preserved for both Linux and Windows and checked for
/// overcommitment.
pub fn budget_for_launch_with_override(
    kind: &str,
    supports_hostmem: bool,
    guest_ram_mb: u64,
    host_swap_mb: u64,
    explicit_hostmem_mb: Option<u64>,
    host_ram_mb: u64,
    env_override: Option<&str>,
) -> MemoryBudget {
    let reserve_mb = HOST_MEMORY_RESERVE_MB.min(host_ram_mb / 2);
    let safe_budget_mb = host_ram_mb.saturating_sub(reserve_mb);
    let (hostmem_bar2_mb, hostmem_scaled) = if !matches!(kind, LINUX | WINDOWS) || !supports_hostmem {
        (0, false)
    } else if let Some(explicit) = explicit_hostmem_mb.filter(|&mb| mb > 0) {
        (explicit, false)
    } else if let Some(overridden) = parse_hostmem_override(env_override) {
        (overridden, false)
    } else if kind != LINUX {
        (0, false)
    } else if host_ram_mb == 0 {
        (DEFAULT_HOSTMEM_MB, false)
    } else {
        let ceiling =
            if host_ram_mb <= COMPACT_HOST_RAM_MB { COMPACT_MAX_HOSTMEM_MB } else { DEFAULT_HOSTMEM_MB };
        // Lazy sparse host_swap_mb stays in total_committed_mb for overcommit warnings, but does
        // not zero out BAR 2 hostmem (which keeps HOST_VISIBLE GPU buffers off guest RAM).
        let headroom = safe_budget_mb.saturating_sub(guest_ram_mb);
        let chosen = largest_bar2_power_of_two(ceiling.min(headroom)).max(MIN_AUTO_HOSTMEM_MB);
        (chosen, chosen < DEFAULT_HOSTMEM_MB)
    };
    let total_committed_mb = guest_ram_mb.saturating_add(hostmem_bar2_mb).saturating_add(host_swap_mb);
    let overcommitted = host_ram_mb > 0 && total_committed_mb > safe_budget_mb;
    MemoryBudget {
        host_ram_mb,
        safe_budget_mb,
        guest_ram_mb,
        hostmem_bar2_mb,
        host_swap_mb,
        total_committed_mb,
        hostmem_scaled,
        overcommitted,
    }
}

/// Resolves `MemoryBudget` for `launch` against this Mac's `hw.memsize` and `GUESTHOUSE_HOSTMEM_MB`.
pub fn resolve_memory_budget(launch: &Launch, supports_hostmem: bool, host_swap_mb: u64) -> MemoryBudget {
    let host_ram_mb = crate::telemetry::host_total_memory_bytes() / (1024 * 1024);
    let env_override = dev_env(HOSTMEM_ENV);
    let explicit = (launch.hostmem_mb > 0).then_some(launch.hostmem_mb);
    budget_for_launch_with_override(
        &launch.kind,
        supports_hostmem,
        launch.memory_mb,
        host_swap_mb,
        explicit,
        host_ram_mb,
        env_override.as_deref(),
    )
}

/// The firmware config file (`fw_cfg`) a Linux guest reads its way to the GPU from. The Linux
/// driver package's `graphics-from-mac` writes it into `/etc/guesthouse/graphics.conf` before the
/// desktop starts. It is always `GRAPHICS_KOSM`, so a guest with an older package, which offered
/// a choice, takes Kosmodrom too.
pub const GRAPHICS_FILE: &str = "opt/com.ruxn.guesthouse/graphics";
/// What a Linux guest is told in `GRAPHICS_FILE`.
pub const GRAPHICS_KOSM: &str = "kosm";

/// Why this start cannot make Kosmodrom's device, if it cannot: the VMM has to support
/// `kosm-only` graphics, and `guesthouse-pvg-host` needs `libkosm_host.dylib` beside it.
pub fn kosm_cannot_start(vmm_knows: bool, host: &Path) -> Option<String> {
    if !vmm_knows {
        return Some("this VMM does not support kosm-only graphics".into());
    }
    let dylib = host.parent().map(|folder| folder.join(KOSM_DYLIB));
    if !dylib.is_some_and(|dylib| dylib.is_file()) {
        return Some(format!("there is no {KOSM_DYLIB} beside {}", host.display()));
    }
    None
}

/// Legacy run-folder filename of the input socket (`<run_dir>/input.sock`), retained for upgrade
/// cleanup and input-ring caller compatibility.
pub const INPUT_SOCKET_FILE: &str = "input.sock";
/// Legacy run-folder filename of the binary input ring (`<run_dir>/input.ring`), retained for
/// upgrade cleanup and compatibility.
pub const INPUT_RING_FILE: &str = "input.ring";
/// Legacy run-folder filename of the binary input wake FIFO (`<run_dir>/input.wake`), retained for
/// upgrade cleanup and compatibility.
pub const INPUT_WAKE_FILE: &str = "input.wake";

/// Opt-out environment variable for Guesthouse-Bus (`0` disables).
pub const BUS_ENV: &str = "GUESTHOUSE_BUS";
pub const LEGACY_KOSM_BUS_ENV: &str = "GUESTHOUSE_KOSM_BUS";

/// Environment variable selecting active Guesthouse-Bus services (default: `input+stream`).
pub const BUS_SERVICES_ENV: &str = "GUESTHOUSE_BUS_SERVICES";
pub const LEGACY_KOSM_BUS_SERVICES_ENV: &str = "GUESTHOUSE_KOSM_BUS_SERVICES";
/// Default Guesthouse-Bus Net/Audio parameters passed to `guesthouse-vmm` and `guesthouse-bus-helper`.
pub const BUS_DEFAULT_NET_MTU: u32 = 32_768;
pub const BUS_DEFAULT_NET_QUEUES: u16 = 2;
pub const BUS_DEFAULT_AUDIO_RATE: u32 = 48_000;
pub const BUS_DEFAULT_AUDIO_CHANNELS: u16 = 2;
pub const BUS_DEFAULT_AUDIO_VOLUME: u8 = 204;

/// Active Guesthouse-Bus services for `guesthouse-bus-pci`. Defaults to `input+stream` so existing Linux
/// images without the FS, network and audio drivers remain unaffected unless `GUESTHOUSE_BUS_SERVICES`
/// opts into additional services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusServices {
    pub input: bool,
    pub stream: bool,
    pub fs: bool,
    pub net: bool,
    pub audio: bool,
}

impl Default for BusServices {
    fn default() -> Self {
        Self { input: true, stream: true, fs: false, net: false, audio: false }
    }
}

/// Resolves the requested Guesthouse-Bus services from `GUESTHOUSE_BUS_SERVICES`,
/// defaulting to `input+stream`.
pub fn bus_services(env_override: Option<&str>) -> BusServices {
    let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) else {
        return BusServices::default();
    };
    let mut svc = BusServices { input: false, stream: false, fs: false, net: false, audio: false };
    let mut any = false;
    for tok in raw.split(['+', ':', '|', ',', ' ', '\t']) {
        match tok.trim().to_ascii_lowercase().as_str() {
            "" => {}
            "input" => {
                svc.input = true;
                any = true;
            }
            "stream" => {
                svc.stream = true;
                any = true;
            }
            "fs" => {
                svc.fs = true;
                any = true;
            }
            "net" => {
                svc.net = true;
                any = true;
            }
            "audio" => {
                svc.audio = true;
                any = true;
            }
            _ => {}
        }
    }
    if any { svc } else { BusServices::default() }
}
