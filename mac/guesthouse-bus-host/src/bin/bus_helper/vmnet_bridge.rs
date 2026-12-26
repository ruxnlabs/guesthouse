// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Privileged macOS `vmnet-bridge` subcommand for `guesthouse-bus-helper`.
//!
//! Opens `VMNET_BRIDGED_MODE` interfaces on behalf of unprivileged Seatbelt-confined `net-helper`
//! processes and hands them `SOCK_DGRAM` L2 frame descriptors via `SCM_RIGHTS`.

use std::path::PathBuf;

use guesthouse_bus_host::net::vmnet_fd::{
    DEFAULT_VMNET_HELPER_SOCK, VmnetBridgePolicy, VmnetBridgeServer, is_valid_ifname,
};

pub fn run(args: &[String]) -> Result<(), String> {
    let mut sock_path = PathBuf::from(DEFAULT_VMNET_HELPER_SOCK);
    let mut policy = VmnetBridgePolicy::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--sock" => {
                let v = it.next().ok_or("vmnet-bridge: --sock requires a value")?;
                sock_path = PathBuf::from(v);
            }
            "--allow-if" => {
                let v = it.next().ok_or("vmnet-bridge: --allow-if requires an interface name")?;
                if !is_valid_ifname(v) {
                    return Err(format!("vmnet-bridge: invalid --allow-if '{v}'"));
                }
                policy.allowed_ifaces.push(v.clone());
            }
            "--allow-uid" => {
                let v = it.next().ok_or("vmnet-bridge: --allow-uid requires a numeric UID")?;
                let uid: u32 = v.parse().map_err(|_| format!("vmnet-bridge: invalid --allow-uid '{v}'"))?;
                policy.allowed_uids.push(uid);
            }
            "--mode" => {
                let v = it.next().ok_or("vmnet-bridge: --mode requires an octal permission (e.g. 0660)")?;
                let mode = u32::from_str_radix(v.trim_start_matches("0o"), 8)
                    .map_err(|_| format!("vmnet-bridge: invalid octal --mode '{v}'"))?;
                policy.socket_mode = Some(mode & 0o777);
            }
            other => return Err(format!("vmnet-bridge: unknown flag '{other}'")),
        }
    }

    let server = VmnetBridgeServer::start(&sock_path, policy)
        .map_err(|e| format!("start vmnet-bridge on {}: {e}", sock_path.display()))?;
    let stop = server.stop_handle();
    let _sig = crate::macos::SignalRelay::install_guarded(1, || true, move || stop.stop())?;
    server.wait().map_err(|e| format!("vmnet-bridge error: {e}"))
}
