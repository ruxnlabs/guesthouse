//! Per-VM opt-in consent for `ruxn-mcp`.

use super::Shared;
use crate::rows::explain;
use adw::prelude::*;

pub struct Mcp;

impl Mcp {
    pub fn new(shared: &Shared, page: &adw::PreferencesPage) -> Self {
        let machine = shared.machine.borrow().clone();
        let group = adw::PreferencesGroup::builder().title("AI / MCP").build();
        page.add(&group);
        let allow = adw::SwitchRow::builder()
            .title("Allow MCP control")
            .subtitle("Lets a local MCP client capture frames and send input to this machine")
            .active(machine.allow_mcp)
            .build();
        explain(
            &allow,
            "Off by default. When turned on, local AI tools using ruxn-mcp can see this machine, \
             take screenshots, and send keyboard and mouse input while it runs.",
        );
        let saving = shared.clone();
        allow.connect_active_notify(move |row| {
            saving.machine.borrow_mut().allow_mcp = row.is_active();
            saving.save();
        });
        group.add(&allow);
        Self
    }
}
