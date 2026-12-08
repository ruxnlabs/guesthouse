//! The desktop's monitors as GDK sees them, for the app to give a new machine the refresh rate of the
//! monitor its window is on, as the GTK app did. The app's window toolkit names a monitor but gives
//! no rate, so a screen process, which has GTK, is asked: [`PROBE_MONITORS`] prints one line.

use super::{PROBE_WAIT, probe, program};
use crate::context::Context;
use serde::{Deserialize, Serialize};

/// The screen's argument for the probe.
pub const PROBE_MONITORS: &str = "--probe-monitors";

/// A monitor: its connector's name ("DP-1"), where it is on the desktop in logical pixels, and its
/// refresh rate in thousandths of a hertz, as GDK gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    pub connector: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub millihertz: u32,
}

impl Monitor {
    /// The rate in whole hertz, as the GTK app rounded it: monitors run at 59.94 or 143.98 as often
    /// as at a round number. `None` for one that gives no rate.
    pub fn hz(&self) -> Option<u32> {
        Some((self.millihertz + 500) / 1000).filter(|hz| *hz > 0)
    }
}

/// The probe's line.
pub fn monitors_line(monitors: &[Monitor]) -> String {
    guesthouse_basics::json_text::compact(&serde_json::json!({ "monitors": monitors }))
}

/// The monitors in a probe's line; none for a line that isn't one.
pub fn read_monitors_line(line: &str) -> Vec<Monitor> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap_or_default();
    value.get("monitors").and_then(|list| serde_json::from_value(list.clone()).ok()).unwrap_or_default()
}

/// Asks a screen process for the desktop's monitors, for a few seconds at most. A caller with no
/// desktop, or a screen that can't say, gets none.
pub fn probe_monitors(context: &Context) -> Vec<Monitor> {
    probe(&program(context), PROBE_MONITORS, PROBE_WAIT)
        .map(|line| read_monitors_line(&line))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_carries_each_monitor_and_its_rate_rounds_as_gtk_s_did() {
        let monitor =
            Monitor { connector: "DP-1".into(), x: 0, y: 0, width: 2560, height: 1440, millihertz: 143_981 };
        let line = monitors_line(std::slice::from_ref(&monitor));
        assert_eq!(read_monitors_line(&line), std::slice::from_ref(&monitor));
        assert_eq!(monitor.hz(), Some(144));
        assert_eq!(Monitor { millihertz: 59_940, ..monitor.clone() }.hz(), Some(60));
        assert_eq!(Monitor { millihertz: 0, ..monitor }.hz(), None);
        assert!(read_monitors_line("not a line").is_empty());
    }
}
