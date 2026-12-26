// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Short-lived offers outlive their rings. Only RELID_RELEASED or a new
//! contact makes a channel number safe to give to another connection.

use super::{Arc, Bus, MAX_PENDING, Offer, VmbusBridge, VmbusDevice, VmbusGuid, VmmError, Worker, proto};

/// Static devices occupy 1..MAX_PENDING. Both ranges fit in one SynIC event page.
pub(super) const FIRST: u32 = MAX_PENDING as u32;
pub const MAX_DYNAMIC_CHANNELS: usize = 32;

/// Called under the bus lock. Only take an already waiting, nonblocking
/// endpoint. Never wait for a peer or call back into the bridge.
pub trait SocketProvider: Send + Sync {
    fn connect(&self, service: VmbusGuid, endpoint: VmbusGuid) -> Option<Arc<dyn VmbusDevice>>;
    fn disconnect(&self);
    /// The bus became ready for dynamic offers or freed a channel slot.
    fn wake(&self) {}
}

enum Slot {
    Active(Offer),
    // Keep the device handle until RELID_RELEASED so the provider can tell
    // unreleased slots apart from free ones while the rings stay closed.
    Revoke(Arc<dyn VmbusDevice>),
    AwaitRelease { _device: Arc<dyn VmbusDevice> },
    Free,
}

#[derive(Default)]
pub(super) struct Dynamic {
    pub enumerated: bool,
    generation: u64,
    slots: Vec<Slot>,
    provider: Option<Arc<dyn SocketProvider>>,
}

impl Dynamic {
    pub fn active(&self) -> impl Iterator<Item = &Offer> {
        self.slots.iter().filter_map(|s| match s {
            Slot::Active(offer) => Some(offer),
            _ => None,
        })
    }

    pub fn disconnect(&mut self, worker: Option<&Worker>) {
        self.enumerated = false;
        self.generation = self.generation.wrapping_add(1);
        for slot in self.slots.drain(..) {
            if let Slot::Active(offer) = slot {
                retire(offer, worker);
            }
        }
        if let Some(provider) = &self.provider {
            provider.disconnect();
        }
    }

    pub fn wake(&self) {
        if let Some(provider) = &self.provider {
            provider.wake();
        }
    }

    fn vacant(&self) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| matches!(s, Slot::Free))
            .or_else(|| (self.slots.len() < MAX_DYNAMIC_CHANNELS).then_some(self.slots.len()))
    }
}

fn retire(offer: Offer, worker: Option<&Worker>) {
    if let Some(binding) = offer.open {
        binding.close(worker, false);
    } else {
        // The guest may never have opened the channel.
        offer.device.on_close();
    }
}

impl Bus {
    pub(super) fn offer(&self, id: u32) -> Option<&Offer> {
        if id < FIRST {
            return self.offers.get(id.checked_sub(1)? as usize);
        }
        match self.dynamic.slots.get((id - FIRST) as usize)? {
            Slot::Active(offer) => Some(offer),
            _ => None,
        }
    }

    pub(super) fn offer_mut(&mut self, id: u32) -> Option<&mut Offer> {
        if id < FIRST {
            return self.offers.get_mut(id.checked_sub(1)? as usize);
        }
        match self.dynamic.slots.get_mut((id - FIRST) as usize)? {
            Slot::Active(offer) => Some(offer),
            _ => None,
        }
    }

    pub(super) fn has_socket_provider(&self) -> bool {
        self.dynamic.provider.is_some()
    }

    fn socket_contact(&self) -> Option<u64> {
        (self.dynamic.enumerated && self.contact?.version >= proto::VMBUS_VERSION_WIN10)
            .then_some(self.dynamic.generation)
    }

    pub(super) fn connect_socket(&mut self, service: VmbusGuid, endpoint: VmbusGuid) -> bool {
        if self.socket_contact().is_none()
            || endpoint == VmbusGuid::default()
            || self.dynamic.active().any(|offer| offer.device.config().instance_id == endpoint)
        {
            return false;
        }
        let Some(slot) = self.dynamic.vacant() else { return false };
        let Some(device) = self.dynamic.provider.as_ref().and_then(|p| p.connect(service, endpoint)) else {
            return false;
        };
        self.publish(slot, device);
        true
    }

    // Both callers have reserved one FIFO entry and a vacant slot under the bus lock.
    fn publish(&mut self, slot: usize, device: Arc<dyn VmbusDevice>) {
        let cfg = device.config();
        let user_data = cfg.user_data;
        let msg = proto::offer_socket(FIRST + slot as u32, cfg.instance_id, cfg, user_data);
        let entry = Slot::Active(Offer { offered: true, ..Offer::new(device) });
        if slot == self.dynamic.slots.len() {
            self.dynamic.slots.push(entry);
        } else {
            self.dynamic.slots[slot] = entry;
        }
        self.pending.push_back((self.contact.unwrap().target, msg));
    }

    pub(super) fn revoke(&mut self, id: u32) {
        let Some(slot) = self.dynamic.slots.get_mut((id - FIRST) as usize) else { return };
        if matches!(slot, Slot::Active(_))
            && let Slot::Active(offer) = std::mem::replace(slot, Slot::Free)
        {
            let device = offer.device.clone();
            retire(offer, self.worker.as_ref());
            self.gpadls.release(id);
            *slot = Slot::Revoke(device);
        }
    }

    pub(super) fn queue_revocations(&mut self) {
        for (i, slot) in self.dynamic.slots.iter_mut().enumerate() {
            if self.pending.len() >= MAX_PENDING {
                break;
            }
            if matches!(slot, Slot::Revoke(_))
                && let Slot::Revoke(device) = std::mem::replace(slot, Slot::Free)
            {
                let msg = proto::rescind(FIRST + i as u32);
                self.pending.push_back((self.contact.unwrap().target, msg));
                *slot = Slot::AwaitRelease { _device: device };
            }
        }
    }

    pub(super) fn release_dynamic(&mut self, id: u32) {
        let Some(slot) = self.dynamic.slots.get_mut((id - FIRST) as usize) else { return };
        let freed = !matches!(slot, Slot::Free);
        if let Slot::Active(offer) = std::mem::replace(slot, Slot::Free) {
            retire(offer, self.worker.as_ref());
            self.gpadls.release(id);
        }
        if freed {
            self.dynamic.wake();
        }
    }
}

impl VmbusBridge {
    pub fn register_socket_provider(&self, provider: Arc<dyn SocketProvider>) -> Result<(), VmmError> {
        let mut bus = self.bus.lock().unwrap();
        if bus.stopped || bus.has_socket_provider() || bus.contact.is_some() {
            return Err(VmmError::Busy);
        }
        bus.dynamic.provider = Some(provider);
        Ok(())
    }

    /// Take before accepting a stream so a reboot during accept cannot
    /// carry it into the next guest's contact.
    pub fn socket_contact(&self) -> Option<u64> {
        self.bus.lock().unwrap().socket_contact()
    }

    /// Whether the current guest contact has room for another dynamic offer.
    pub fn can_offer_dynamic(&self, contact: u64) -> bool {
        let bus = self.bus.lock().unwrap();
        bus.socket_contact() == Some(contact)
            && bus.pending.len() < MAX_PENDING
            && bus.dynamic.vacant().is_some()
    }

    pub fn offer_dynamic(&self, contact: u64, device: Arc<dyn VmbusDevice>) -> Result<(), VmmError> {
        let mut bus = self.bus.lock().unwrap();
        if bus.socket_contact() != Some(contact) {
            return Err(VmmError::NoDevice);
        }
        if bus.drain(self.synic.as_ref()) {
            bus.late.ask();
        }
        if bus.pending.len() >= MAX_PENDING {
            return Err(VmmError::NoResources);
        }
        let slot = bus.dynamic.vacant().ok_or(VmmError::NoResources)?;
        let blocked = !bus.pending.is_empty();
        bus.publish(slot, device);
        // If a previous message is waiting, EOM will retry both in order.
        if !blocked && bus.drain(self.synic.as_ref()) {
            bus.late.ask();
        }
        Ok(())
    }

    /// Compare the device itself, since a late timeout may refer to a
    /// channel number that the guest has already released and reopened.
    pub fn rescind_dynamic(&self, device: &Arc<dyn VmbusDevice>) {
        let mut bus = self.bus.lock().unwrap();
        if let Some(slot) = bus
            .dynamic
            .slots
            .iter()
            .position(|s| matches!(s, Slot::Active(offer) if Arc::ptr_eq(&offer.device, device)))
        {
            bus.revoke(FIRST + slot as u32);
            if bus.drain(self.synic.as_ref()) {
                bus.late.ask();
            }
        }
    }
}
