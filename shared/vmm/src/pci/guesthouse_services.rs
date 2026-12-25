// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The Guesthouse-Bus services by name, as `--guesthouse-bus` lists them.

use guesthouse_bus_host::{
    GH_BUS_HOST_SVC_AUDIO, GH_BUS_HOST_SVC_FS, GH_BUS_HOST_SVC_INPUT, GH_BUS_HOST_SVC_MEMCTRL,
    GH_BUS_HOST_SVC_NET, GH_BUS_HOST_SVC_STREAM,
};

/// Parse a Guesthouse-Bus service specification string (e.g. `"input+stream+fs+net+audio"`).
pub fn parse_guesthouse_bus_services(spec: &str) -> Result<u32, String> {
    parse_service_mask(spec)
}

/// Parse a Guesthouse-Bus service bitmask from a delimited list of service names
/// (`input`, `fs`, `stream`, `net`, `audio`, `memctrl`).
pub fn parse_service_mask(spec: &str) -> Result<u32, String> {
    let mut mask = 0u32;
    for token in spec.split(['+', ',', ':', '|', ' ', '\t']).filter(|s| !s.is_empty()) {
        match token {
            "input" => mask |= GH_BUS_HOST_SVC_INPUT,
            "fs" => mask |= GH_BUS_HOST_SVC_FS,
            "stream" => mask |= GH_BUS_HOST_SVC_STREAM,
            "net" => mask |= GH_BUS_HOST_SVC_NET,
            "audio" => mask |= GH_BUS_HOST_SVC_AUDIO,
            "memctrl" => mask |= GH_BUS_HOST_SVC_MEMCTRL,
            other => {
                return Err(format!(
                    "guesthouse-bus: unknown service '{other}' (expected input, fs, stream, net, audio, memctrl)"
                ));
            }
        }
    }
    Ok(mask)
}
