//! The host's cards that Windows can share with a guest, each found by its GPU partition adapter:
//! the device interface a card's driver offers when it can be partitioned. HCS takes a card by that
//! interface's path, and the guest needs the folder of the card's driver.

use crate::error::{Error, Result};
use crate::text::{from_wide, wide};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_IDW, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CR_SUCCESS, DICS_FLAG_GLOBAL, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    DIREG_DRV, GUID_DEVCLASS_DISPLAY, HDEVINFO, MAX_DEVICE_ID_LEN, SETUP_DI_REGISTRY_PROPERTY,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SPDRP_ADDRESS,
    SPDRP_BUSNUMBER, SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SPDRP_SERVICE, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDevRegKey, SetupGetInfDriverStoreLocationW,
};
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, MAX_PATH};
use windows_sys::Win32::System::Registry::{KEY_READ, RegCloseKey, RegQueryValueExW};
use windows_sys::core::GUID;

/// The device interface a card's driver offers when Windows can partition the card for guests.
pub const GPU_PARTITION_ADAPTER: GUID = GUID::from_u128(0x064092b3_625e_43bf_9eb5_dc845897dd59);
/// Room for a card's name or service in the registry.
const PROPERTY_UNITS: usize = 256;
/// Room for a driver's INF name and its folder.
const PATH_UNITS: usize = MAX_PATH as usize;

#[derive(Debug, Clone)]
pub struct Card {
    pub name: String,
    /// The device's instance ID, such as `PCI\VEN_10DE&DEV_...`.
    pub instance_id: String,
    /// The partition adapter's interface path, which HCS takes in a `GpuAssignment::List`.
    pub interface_path: String,
    /// The kernel driver's service, such as `nvlddmkm`.
    pub service: String,
    /// The driver's folder in the host's driver store, which the guest needs a copy of.
    pub driver_folder: Option<PathBuf>,
    /// The memory it has of its own, in bytes, if its driver says.
    pub memory: Option<u64>,
    /// The card's PCI `(bus, device, function)`, if Windows reports it.
    pub pci_bdf: Option<(u8, u8, u8)>,
}

impl Card {
    /// The PCI vendor ID from `instance_id` (for example `0x10DE` from `PCI\VEN_10DE&DEV_...`).
    pub fn vendor_id(&self) -> Option<u16> {
        parse_pci_vendor_id(&self.instance_id)
    }

    /// Formats [`Self::pci_bdf`] as `bb:dd.f` in lowercase hex, matching `guesthouse-vmm --gpu-card-at`.
    pub fn pci_bdf_text(&self) -> Option<String> {
        let (bus, dev, func) = self.pci_bdf?;
        Some(format!("{bus:02x}:{dev:02x}.{func:x}"))
    }
}

/// Parses `VEN_XXXX` from a PCI instance ID.
pub fn parse_pci_vendor_id(instance_id: &str) -> Option<u16> {
    let rest = instance_id
        .split(['\\', '&'])
        .find(|part| part.len() >= 8 && part[..4].eq_ignore_ascii_case("VEN_"))?;
    u16::from_str_radix(&rest[4..8], 16).ok()
}

/// The card a guest gets when none is named: the one with the most memory of its own, which is
/// the discrete card on a PC with an integrated one too, whoever makes it. Among equals, or when
/// no driver says, the first.
pub fn default_card(cards: &[Card]) -> Option<&Card> {
    cards
        .iter()
        .enumerate()
        .max_by_key(|(index, card)| (card.memory.unwrap_or(0), std::cmp::Reverse(*index)))
        .map(|(_, card)| card)
}

/// Every card on the host that can be shared with a guest now.
pub fn cards() -> Result<Vec<Card>> {
    // SAFETY: the class GUID outlives the call, and no enumerator or window is given.
    let set = unsafe {
        SetupDiGetClassDevsW(
            &GPU_PARTITION_ADAPTER,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if set == INVALID_HANDLE_VALUE as HDEVINFO {
        return Err(Error::last("Listing the host's GPU partition adapters"));
    }
    let set = DeviceSet(set);
    let mut found = Vec::new();
    for index in 0.. {
        let mut interface = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            InterfaceClassGuid: GUID::from_u128(0),
            Flags: 0,
            Reserved: 0,
        };
        // SAFETY: the set is open, and `interface` is sized as SetupAPI expects.
        if unsafe {
            SetupDiEnumDeviceInterfaces(set.0, null(), &GPU_PARTITION_ADAPTER, index, &mut interface)
        } == 0
        {
            break;
        }
        if let Some(card) = set.card(&interface) {
            found.push(card);
        }
    }
    Ok(found)
}

/// A SetupAPI device list, destroyed when dropped.
struct DeviceSet(HDEVINFO);

impl Drop for DeviceSet {
    fn drop(&mut self) {
        // SAFETY: the set is ours and isn't used after this.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

impl DeviceSet {
    fn card(&self, interface: &SP_DEVICE_INTERFACE_DATA) -> Option<Card> {
        let mut device = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ClassGuid: GUID::from_u128(0),
            DevInst: 0,
            Reserved: 0,
        };
        let setup_path = self.interface_path(interface, &mut device)?;
        if !same_guid(&device.ClassGuid, &GUID_DEVCLASS_DISPLAY) {
            return None;
        }
        let mut instance = [0u16; MAX_DEVICE_ID_LEN as usize + 1];
        // SAFETY: the buffer is as long as the count given.
        if unsafe { CM_Get_Device_IDW(device.DevInst, instance.as_mut_ptr(), instance.len() as u32, 0) }
            != CR_SUCCESS
        {
            return None;
        }
        let interface_path = configured_path(&instance, &setup_path)?;
        let name = self
            .property(&device, SPDRP_FRIENDLYNAME)
            .or_else(|| self.property(&device, SPDRP_DEVICEDESC))
            .unwrap_or_else(|| "A card with no name".to_owned());
        Some(Card {
            name,
            instance_id: from_wide(&instance),
            interface_path,
            service: self.property(&device, SPDRP_SERVICE).unwrap_or_default(),
            driver_folder: self.driver_folder(&device),
            memory: self.memory(&device),
            pci_bdf: self.pci_bdf(&device),
        })
    }

    /// The interface's path, and the device it belongs to filled in.
    fn interface_path(
        &self,
        interface: &SP_DEVICE_INTERFACE_DATA,
        device: &mut SP_DEVINFO_DATA,
    ) -> Option<String> {
        let mut needed = 0;
        // SAFETY: asking only for the size, with no buffer.
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(self.0, interface, null_mut(), 0, &mut needed, null_mut())
        };
        if needed == 0 {
            return None;
        }
        // In u64s, so the buffer is aligned as the detail structure needs.
        let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
        let detail = buffer.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        // SAFETY: the buffer is at least as big as a detail structure, and aligned for one.
        unsafe { (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 };
        // SAFETY: the buffer is `needed` bytes or more, as the size given says.
        let asked = unsafe {
            SetupDiGetDeviceInterfaceDetailW(self.0, interface, detail, needed, null_mut(), device)
        };
        if asked == 0 {
            return None;
        }
        let offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        let units = (needed as usize - offset) / size_of::<u16>();
        // SAFETY: the path starts at its field's offset and fills the rest of the `needed` bytes.
        let path =
            unsafe { std::slice::from_raw_parts(detail.cast::<u8>().add(offset).cast::<u16>(), units) };
        Some(from_wide(path))
    }

    fn property(&self, device: &SP_DEVINFO_DATA, property: SETUP_DI_REGISTRY_PROPERTY) -> Option<String> {
        let mut buffer = [0u16; PROPERTY_UNITS];
        // SAFETY: the buffer is as many bytes long as the size given.
        let asked = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                device,
                property,
                null_mut(),
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                null_mut(),
            )
        };
        let text = from_wide(&buffer);
        (asked != 0 && !text.is_empty()).then_some(text)
    }

    fn dword_property(&self, device: &SP_DEVINFO_DATA, property: SETUP_DI_REGISTRY_PROPERTY) -> Option<u32> {
        let mut value = [0u8; 4];
        let mut needed = 0u32;
        // SAFETY: the buffer is 4 bytes long, matching the size given.
        let asked = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                device,
                property,
                null_mut(),
                value.as_mut_ptr(),
                size_of_val(&value) as u32,
                &mut needed,
            )
        };
        (asked != 0 && needed == 4).then(|| u32::from_le_bytes(value))
    }

    fn pci_bdf(&self, device: &SP_DEVINFO_DATA) -> Option<(u8, u8, u8)> {
        let bus = self.dword_property(device, SPDRP_BUSNUMBER)?;
        let addr = self.dword_property(device, SPDRP_ADDRESS)?;
        let (dev, func) = (addr >> 16, addr & 0xFFFF);
        (bus <= u32::from(u8::MAX) && dev < 32 && func < 8).then_some((bus as u8, dev as u8, func as u8))
    }

    /// How much memory the card has of its own, as its driver tells Windows. A discrete card has
    /// gigabytes; an integrated one, which shares the host's memory, has a small part set aside.
    fn memory(&self, device: &SP_DEVINFO_DATA) -> Option<u64> {
        // SAFETY: the set is open, and the device was filled in by SetupAPI.
        let key = unsafe { SetupDiOpenDevRegKey(self.0, device, DICS_FLAG_GLOBAL, 0, DIREG_DRV, KEY_READ) };
        if key.is_null() || key == INVALID_HANDLE_VALUE {
            return None;
        }
        // Newer drivers write the size as 8 bytes, older ones as 4.
        let read = |name: &str| {
            let mut value = [0u8; 8];
            let mut bytes = value.len() as u32;
            let name = wide(name);
            // SAFETY: the key is open, the name ends in a zero, and the buffer is `bytes` long.
            let code = unsafe {
                RegQueryValueExW(key, name.as_ptr(), null(), null_mut(), value.as_mut_ptr(), &mut bytes)
            };
            match (code, bytes) {
                (0, 8) => Some(u64::from_le_bytes(value)),
                (0, 4) => Some(u64::from(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))),
                _ => None,
            }
        };
        let memory =
            read("HardwareInformation.qwMemorySize").or_else(|| read("HardwareInformation.MemorySize"));
        // SAFETY: the key is ours and isn't used after this.
        unsafe { RegCloseKey(key) };
        memory.filter(|&bytes| bytes > 0)
    }

    /// The driver store folder of the device's driver, from the INF it was installed from.
    fn driver_folder(&self, device: &SP_DEVINFO_DATA) -> Option<PathBuf> {
        // SAFETY: the set is open, and the device was filled in by SetupAPI.
        let key = unsafe { SetupDiOpenDevRegKey(self.0, device, DICS_FLAG_GLOBAL, 0, DIREG_DRV, KEY_READ) };
        if key.is_null() || key == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut inf = [0u16; PATH_UNITS];
        let mut bytes = size_of_val(&inf) as u32;
        let value = wide("InfPath");
        // SAFETY: the key is open, the value's name ends in a zero, and the buffer is `bytes` long.
        let read = unsafe {
            RegQueryValueExW(key, value.as_ptr(), null(), null_mut(), inf.as_mut_ptr().cast(), &mut bytes)
        };
        // SAFETY: the key is ours and isn't used after this.
        unsafe { RegCloseKey(key) };
        // A registry string needn't end in a zero, so the buffer's last unit is kept as one.
        inf[PATH_UNITS - 1] = 0;
        if read != 0 || inf[0] == 0 {
            return None;
        }
        let mut location = [0u16; PATH_UNITS];
        // SAFETY: the INF name ends in a zero, and the buffer is as long as the count given.
        let found = unsafe {
            SetupGetInfDriverStoreLocationW(
                inf.as_ptr(),
                null(),
                null(),
                location.as_mut_ptr(),
                location.len() as u32,
                null_mut(),
            )
        };
        if found == 0 {
            return None;
        }
        // The answer is the INF inside the folder.
        PathBuf::from(from_wide(&location)).parent().map(PathBuf::from)
    }
}

fn same_guid(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

/// The interface's path as the configuration manager spells it, which is the spelling HCS knows.
/// SetupAPI gives the same path in lower case, and the two are matched ignoring case.
fn configured_path(instance: &[u16], setup_path: &str) -> Option<String> {
    let mut units = 0;
    // SAFETY: the GUID and the instance ID, which ends in a zero, outlive the call.
    let sized = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut units,
            &GPU_PARTITION_ADAPTER,
            instance.as_ptr(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if sized != CR_SUCCESS || units < 2 {
        return None;
    }
    let mut list = vec![0u16; units as usize];
    // SAFETY: as above, and the buffer is as long as the count given.
    let listed = unsafe {
        CM_Get_Device_Interface_ListW(
            &GPU_PARTITION_ADAPTER,
            instance.as_ptr(),
            list.as_mut_ptr(),
            units,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if listed != CR_SUCCESS {
        return None;
    }
    // A list of strings, each ending in a zero, with one more zero at the end.
    list.split(|&unit| unit == 0)
        .take_while(|part| !part.is_empty())
        .map(from_wide)
        .find(|path| path.eq_ignore_ascii_case(setup_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, memory: Option<u64>) -> Card {
        Card {
            name: name.into(),
            instance_id: String::new(),
            interface_path: String::new(),
            service: String::new(),
            driver_folder: None,
            memory,
            pci_bdf: None,
        }
    }

    #[test]
    fn vendor_id_and_bdf_text_are_parsed_and_formatted() {
        let mut c = card("RTX 5090", Some(24 << 30));
        c.instance_id = r"PCI\VEN_10DE&DEV_2C18&SUBSYS_14FB1462&REV_A1\03CE".into();
        c.pci_bdf = Some((0x01, 0x00, 0x0));
        assert_eq!(c.vendor_id(), Some(0x10DE));
        assert_eq!(c.pci_bdf_text().as_deref(), Some("01:00.0"));

        c.instance_id = r"pci\ven_8086&dev_7d67\3&11583659&1&10".into();
        c.pci_bdf = Some((0x0b, 0x10, 0x3));
        assert_eq!(c.vendor_id(), Some(0x8086));
        assert_eq!(c.pci_bdf_text().as_deref(), Some("0b:10.3"));

        c.instance_id = r"ROOT\BASICDISPLAY".into();
        c.pci_bdf = None;
        assert_eq!(c.vendor_id(), None);
        assert_eq!(c.pci_bdf_text(), None);
    }

    #[test]
    fn the_default_is_the_card_with_the_most_memory_whoever_makes_it() {
        let cards =
            [card("Intel UHD", Some(128 << 20)), card("Radeon RX", Some(16 << 30)), card("Arc", None)];
        assert_eq!(default_card(&cards).unwrap().name, "Radeon RX");
        let unsaid = [card("first", None), card("second", None)];
        assert_eq!(default_card(&unsaid).unwrap().name, "first", "among equals, the first");
        assert!(default_card(&[]).is_none());
    }
}
