// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VMM preference stored per machine, and the checks a native `guesthouse-vmm` launch must pass.

use super::VmmKind;
use serde::{Deserialize, Serialize};

/// User or per-machine preference stored in `machine.json` (`"vmm"`).
/// Legacy `"qemu"` values alias to `Auto` so existing machine records keep loading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VmmPreference {
    #[default]
    #[serde(alias = "qemu")]
    Auto,
    #[serde(alias = "native")]
    GuesthouseVmm,
}

impl VmmPreference {
    /// Parses a VMM preference token (case-insensitive, trimmed).
    /// Accepts `"auto"`, legacy `"qemu"` (aliased to `Auto`), `"guesthouse-vmm"`, and `"native"`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "qemu" => Some(Self::Auto),
            "native" | "guesthouse-vmm" => Some(Self::GuesthouseVmm),
            _ => None,
        }
    }

    /// Canonical `machine.json` string representation.
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::GuesthouseVmm => "guesthouse-vmm",
        }
    }
}

/// What decides whether a machine can start on native `guesthouse-vmm`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmmRoutingContext {
    /// True when the native `guesthouse-vmm` backend is installed/available on this host.
    pub native_available: bool,
    /// True when the host CPU architecture cannot run Apple Silicon HVF (`!aarch64`).
    pub is_unsupported_arch: bool,
    /// True when this machine requires hypervisor confinement, which a refused start then names.
    pub require_confinement: bool,
}

impl VmmRoutingContext {
    /// Constructs the context for starting `machine` on this host.
    pub fn for_machine(machine: &crate::store::Machine, native_available: bool) -> Self {
        Self {
            native_available,
            is_unsupported_arch: !cfg!(target_arch = "aarch64"),
            require_confinement: machine.require_confinement,
        }
    }

    /// Resolves which VMM backend to launch for `pref`, or why none can be.
    pub fn resolve(&self, pref: VmmPreference) -> Result<VmmKind, String> {
        match self.native_blocker() {
            None => Ok(match pref {
                VmmPreference::Auto | VmmPreference::GuesthouseVmm => VmmKind::GuesthouseVmm,
            }),
            Some(reason) if self.require_confinement => Err(format!(
                "This machine requires hypervisor confinement (require_confinement=true) and cannot start: {reason}"
            )),
            Some(reason) => Err(reason.to_owned()),
        }
    }

    /// Returns why `guesthouse-vmm` cannot run on this host, or `None` when it can.
    pub fn native_blocker(&self) -> Option<&'static str> {
        if self.is_unsupported_arch {
            Some("guesthouse-vmm requires an Apple Silicon (arm64) host.")
        } else if !self.native_available {
            Some("guesthouse-vmm was requested, but the native VMM backend is not available")
        } else {
            None
        }
    }
}

/// Resolves which VMM backend to use, returning an error when `guesthouse-vmm` is unavailable or
/// the host cannot run it.
pub fn resolve_vmm_decision(pref: VmmPreference, ctx: &VmmRoutingContext) -> Result<VmmKind, String> {
    ctx.resolve(pref)
}
