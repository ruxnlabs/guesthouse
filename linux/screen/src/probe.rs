//! Pure Wayland / X11 display probes (`--probe-hdr` and `--probe-monitors`), zero GTK.

use crate::bus;
use crate::wayland::output_colours::{
    ColourTracker, OutputDescTag, handle_cm_output_event, handle_desc_event,
};
use guesthouse_app_core::display::ScreenHdr;
use guesthouse_app_core::screen::hdr_line;
use guesthouse_app_core::screen::monitors::{Monitor, monitors_line};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wayland_client::protocol::{
    wl_output::{self, WlOutput},
    wl_registry::{self, WlRegistry},
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_manager_v1::{self, WpColorManagerV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

#[derive(Default)]
struct OutputEntry {
    output: Option<WlOutput>,
    xdg: Option<ZxdgOutputV1>,
    connector: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    millihertz: u32,
    scale: i32,
    logical_size: Option<(i32, i32)>,
    logical_pos: Option<(i32, i32)>,
}

#[derive(Default)]
struct ProbeState {
    xdg_output_mgr: Option<ZxdgOutputManagerV1>,
    colour: ColourTracker,
    outputs: HashMap<u32, OutputEntry>,
    output_order: Vec<u32>,
}

impl Dispatch<WlRegistry, ()> for ProbeState {
    fn event(
        state: &mut Self,
        reg: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_output" => {
                    let out: WlOutput = reg.bind(name, version.min(4), qh, name);
                    state.outputs.insert(
                        name,
                        OutputEntry { output: Some(out.clone()), scale: 1, ..Default::default() },
                    );
                    state.output_order.push(name);
                    if let Some(mgr) = &state.xdg_output_mgr {
                        let xdg = mgr.get_xdg_output(&out, qh, name);
                        if let Some(e) = state.outputs.get_mut(&name) {
                            e.xdg = Some(xdg);
                        }
                    }
                    state.colour.watch_output(&out, qh);
                }
                "zxdg_output_manager_v1" => {
                    let mgr: ZxdgOutputManagerV1 = reg.bind(name, version.min(3), qh, ());
                    for (&id, entry) in &mut state.outputs {
                        if entry.xdg.is_none()
                            && let Some(out) = &entry.output
                        {
                            entry.xdg = Some(mgr.get_xdg_output(out, qh, id));
                        }
                    }
                    state.xdg_output_mgr = Some(mgr);
                }
                "wp_color_manager_v1" => {
                    let mgr: WpColorManagerV1 = reg.bind(name, version.min(2), qh, ());
                    state.colour.set_manager(mgr);
                    let outs: Vec<WlOutput> =
                        state.outputs.values().filter_map(|e| e.output.clone()).collect();
                    for out in outs {
                        state.colour.watch_output(&out, qh);
                    }
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlOutput, u32> for ProbeState {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(e) = state.outputs.get_mut(&id) else { return };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                e.x = x;
                e.y = y;
            }
            wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, refresh }
                if flags.contains(wl_output::Mode::Current) =>
            {
                e.width = width;
                e.height = height;
                e.millihertz = refresh.max(0) as u32;
            }
            wl_output::Event::Scale { factor } => {
                e.scale = factor.max(1);
            }
            wl_output::Event::Name { name } => {
                e.connector = name;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for ProbeState {
    fn event(
        _: &mut Self,
        _: &ZxdgOutputManagerV1,
        _: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputV1, u32> for ProbeState {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(e) = state.outputs.get_mut(&id) else { return };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => e.logical_pos = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => e.logical_size = Some((width, height)),
            zxdg_output_v1::Event::Name { name } if e.connector.is_empty() => e.connector = name,
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for ProbeState {
    fn event(
        state: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.colour.on_manager_event(event);
    }
}

impl Dispatch<WpColorManagementOutputV1, u32> for ProbeState {
    fn event(
        state: &mut Self,
        _: &WpColorManagementOutputV1,
        event: wp_color_management_output_v1::Event,
        &id: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        handle_cm_output_event(&mut state.colour, id, event, qh);
    }
}

impl Dispatch<WpImageDescriptionV1, OutputDescTag> for ProbeState {
    fn event(
        _: &mut Self,
        desc: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        &tag: &OutputDescTag,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let _ = handle_desc_event(desc, event, tag, qh);
    }
}

impl Dispatch<WpImageDescriptionInfoV1, u32> for ProbeState {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.colour.on_info_event(id, event);
    }
}

fn probe_wayland() -> Option<ProbeState> {
    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue::<ProbeState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = ProbeState::default();
    let deadline = Instant::now() + Duration::from_millis(600);
    // 3 roundtrips cover registry -> output/xdg/cm_output -> image_description -> info::Done.
    for _ in 0..4 {
        if queue.roundtrip(&mut state).is_err() || Instant::now() >= deadline {
            break;
        }
    }
    Some(state)
}

pub fn probe_hdr_now() -> ScreenHdr {
    if let Some(state) = probe_wayland() {
        let ans = state.colour.hdr_answer();
        if ans != ScreenHdr::CantTell {
            return ans;
        }
    }
    bus::mutter_hdr_now()
}

pub fn probe_monitors_now() -> Vec<Monitor> {
    if let Some(state) = probe_wayland() {
        let list: Vec<Monitor> = state
            .output_order
            .iter()
            .filter_map(|id| state.outputs.get(id))
            .map(|e| {
                let (x, y) = e.logical_pos.unwrap_or((e.x, e.y));
                let (w, h) = e.logical_size.unwrap_or((e.width / e.scale.max(1), e.height / e.scale.max(1)));
                Monitor {
                    connector: e.connector.clone(),
                    x,
                    y,
                    width: w,
                    height: h,
                    millihertz: e.millihertz,
                }
            })
            .filter(|m| m.width > 0 && m.height > 0)
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    crate::x11::monitors::probe_x11_monitors()
}

pub fn print_hdr() {
    println!("{}", hdr_line(probe_hdr_now()));
}

pub fn print_monitors() {
    println!("{}", monitors_line(&probe_monitors_now()));
}
