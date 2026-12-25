// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The Guesthouse-Bus hub shares memory by file descriptor, so a Windows host has none.

use guesthouse_bus_host::GuesthouseBusHost;

pub enum GuesthouseBusPci {}

impl GuesthouseBusPci {
    pub fn host(&self) -> &GuesthouseBusHost {
        match *self {}
    }
}
