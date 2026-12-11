// SPDX-License-Identifier: MIT

#ifndef PROBE_PCI_IDS_H
#define PROBE_PCI_IDS_H

// The PVG and standalone Kosm PCI functions supported by ruxnwddm.
static inline int ruxn_probe_pci_match(unsigned int vendor, unsigned int device)
{
	return (vendor == 0x106b && device == 0xeeee) ||
	       (vendor == 0x1af4 && device == 0x10f1);
}

#endif
