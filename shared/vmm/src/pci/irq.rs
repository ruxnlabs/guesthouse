// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Legacy INTx pins of the ARM64 machines, which PCI functions in different slots share.

use std::sync::{Arc, Mutex};

use crate::error::VmmError;
use crate::layout::{INTID_PCIE_INTA, INTID_PCIE_INTD};
use crate::os::RawObject;
use crate::pci::PciBdf;
use crate::traits::{IrqChip, MsiMessage};

/// The interrupt controller has one level per shared PCI pin. Track all functions driving that level.
pub(crate) struct PciIrqs {
    sink: Arc<dyn IrqChip>,
    lines: [Mutex<Vec<PciBdf>>; 4],
}

impl PciIrqs {
    pub(crate) fn new(sink: Arc<dyn IrqChip>) -> Arc<Self> {
        Arc::new(Self { sink, lines: Default::default() })
    }

    /// The interrupt controller as the function at `bdf` sees it.
    pub(crate) fn for_device(self: &Arc<Self>, bdf: PciBdf) -> Arc<dyn IrqChip> {
        Arc::new(FunctionIrq { bus: self.clone(), bdf })
    }
}

struct FunctionIrq {
    bus: Arc<PciIrqs>,
    bdf: PciBdf,
}

impl IrqChip for FunctionIrq {
    fn set_irq_line(&self, intid: u32, level: bool) -> Result<(), VmmError> {
        if !(INTID_PCIE_INTA..=INTID_PCIE_INTD).contains(&intid) {
            return self.bus.sink.set_irq_line(intid, level);
        }
        let mut sources = self.bus.lines[(intid - INTID_PCIE_INTA) as usize].lock().unwrap();
        match (level, sources.iter().position(|&bdf| bdf == self.bdf)) {
            (true, None) => {
                if sources.is_empty() {
                    self.bus.sink.set_irq_line(intid, true)?;
                }
                sources.push(self.bdf);
            }
            (false, Some(index)) => {
                if sources.len() == 1 {
                    self.bus.sink.set_irq_line(intid, false)?;
                }
                sources.swap_remove(index);
            }
            _ => {}
        }
        Ok(())
    }
    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        self.bus.sink.send_msi_message(MsiMessage { devid: self.bdf.requester_id(), ..msg })
    }
    fn register_irqfd(&self, fd: RawObject, gsi: u32) -> Result<(), VmmError> {
        self.bus.sink.register_irqfd(fd, gsi)
    }
    fn unregister_irqfd(&self, fd: RawObject, gsi: u32) -> Result<(), VmmError> {
        self.bus.sink.unregister_irqfd(fd, gsi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::{FakeIrqSink, IrqEvent};
    use crate::layout::{GICM_DOORBELL_IPA, INTID_GED, INTID_PCIE_INTB, MSI_INTID_BASE};

    #[test]
    fn a_shared_pin_stays_high_until_every_function_has_let_go_of_it() {
        let sink = Arc::new(FakeIrqSink::new());
        let irqs = PciIrqs::new(sink.clone());
        // Slots 2 and 6 are both on INTC.
        let [a, b] = [2, 6].map(|dev| irqs.for_device(PciBdf::new(0, dev, 0)));
        let pin = INTID_PCIE_INTA + 2;

        a.set_spi(pin, true).unwrap();
        b.set_spi(pin, true).unwrap();
        // A function that says the same twice still counts once.
        a.set_spi(pin, true).unwrap();
        assert_eq!(sink.take_events(), [IrqEvent::Spi { intid: pin, level: true }]);

        a.set_spi(pin, false).unwrap();
        a.set_spi(pin, false).unwrap();
        assert_eq!(sink.take_events(), []);
        b.set_spi(pin, false).unwrap();
        assert_eq!(sink.take_events(), [IrqEvent::Spi { intid: pin, level: false }]);
    }

    #[test]
    fn functions_of_one_slot_count_apart_and_pins_do_not_mix() {
        let sink = Arc::new(FakeIrqSink::new());
        let irqs = PciIrqs::new(sink.clone());
        let [a, b] = [0, 1].map(|func| irqs.for_device(PciBdf::new(0, 0x10, func)));
        a.set_spi(INTID_PCIE_INTA, true).unwrap();
        b.set_spi(INTID_PCIE_INTA, true).unwrap();
        b.set_spi(INTID_PCIE_INTB, true).unwrap();
        a.set_spi(INTID_PCIE_INTA, false).unwrap();
        b.set_spi(INTID_PCIE_INTB, false).unwrap();
        assert_eq!(
            sink.take_events(),
            [(INTID_PCIE_INTA, true), (INTID_PCIE_INTB, true), (INTID_PCIE_INTB, false)]
                .map(|(intid, level)| IrqEvent::Spi { intid, level })
        );
    }

    #[test]
    fn other_lines_and_msis_pass_straight_through() {
        let sink = Arc::new(FakeIrqSink::new());
        let irqs = PciIrqs::new(sink.clone());
        let [a, b] = [2, 6].map(|dev| irqs.for_device(PciBdf::new(0, dev, 0)));
        a.set_spi(INTID_GED, true).unwrap();
        b.set_spi(INTID_GED, true).unwrap();
        a.set_spi(INTID_GED, false).unwrap();
        a.send_msi(MSI_INTID_BASE).unwrap();
        b.send_msi(MSI_INTID_BASE).unwrap();
        let msi = IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE };
        let [high, low] = [true, false].map(|level| IrqEvent::Spi { intid: INTID_GED, level });
        assert_eq!(sink.take_events(), [high, high, low, msi, msi]);
    }
}
