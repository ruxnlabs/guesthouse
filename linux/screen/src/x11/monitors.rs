//! X11 RandR monitor enumeration for `--probe-monitors` and fullscreen monitor selection.

use guesthouse_app_core::screen::monitors::Monitor;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::xcb_ffi::XCBConnection;

pub fn list_monitors(conn: &XCBConnection, root: u32) -> Vec<Monitor> {
    let Ok(res_cookie) = conn.randr_get_screen_resources_current(root) else {
        return Vec::new();
    };
    let Ok(res) = res_cookie.reply() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &output in &res.outputs {
        let Some(info) =
            conn.randr_get_output_info(output, res.config_timestamp).ok().and_then(|c| c.reply().ok())
        else {
            continue;
        };
        if info.crtc == 0 || info.connection != randr::Connection::CONNECTED {
            continue;
        }
        let Some(crtc) =
            conn.randr_get_crtc_info(info.crtc, res.config_timestamp).ok().and_then(|c| c.reply().ok())
        else {
            continue;
        };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let millihertz = res
            .modes
            .iter()
            .find(|m| m.id == crtc.mode)
            .map(|m| {
                let total = u64::from(m.htotal) * u64::from(m.vtotal);
                (u64::from(m.dot_clock) * 1000).checked_div(total).unwrap_or(0) as u32
            })
            .unwrap_or(0);
        let connector = String::from_utf8_lossy(&info.name).into_owned();
        out.push(Monitor {
            connector,
            x: i32::from(crtc.x),
            y: i32::from(crtc.y),
            width: i32::from(crtc.width),
            height: i32::from(crtc.height),
            millihertz,
        });
    }
    out
}

pub fn probe_x11_monitors() -> Vec<Monitor> {
    let Ok((conn, screen_num)) = XCBConnection::connect(None) else {
        return Vec::new();
    };
    let root = conn.setup().roots[screen_num].root;
    list_monitors(&conn, root)
}
