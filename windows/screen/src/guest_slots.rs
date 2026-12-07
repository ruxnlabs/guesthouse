//! A Windows guest's ring, made by the host: a Windows guest can't share its own buffers with the
//! host, so the host makes them (shared textures with a keyed mutex) and puts each into the guest's
//! display driver process with gdi32's `D3DKMTDuplicateHandle` (lab, `layer4.md`: measured into a
//! user process and into an IddCx host process). The guest writes a slot holding key 0 and lets go
//! with key 1; the host reads it holding key 1 and gives it back with key 0. The host never waits on
//! a key: a slot whose key isn't there yet isn't drawn.

use guesthouse_frames_core::wire::SlotsWanted;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex, IDXGIResource1,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, HRESULT, Interface, s, w};

use crate::d3d::Device;
use crate::draw::{Draw, Picture};

/// The key the guest writes under, and the one the host reads under.
const GUEST_KEY: u64 = 0;
const HOST_KEY: u64 = 1;

#[repr(C)]
struct DuplicateArgs {
    resource: HANDLE,
    vm_id: GUID,
    process_id: u64,
    guest_handle: u64,
    access: u32,
    flags: u32,
}

type Duplicate = unsafe extern "system" fn(*mut DuplicateArgs) -> i32;

struct Slot {
    picture: Picture,
    mutex: IDXGIKeyedMutex,
    /// The host holds the read key.
    held: bool,
}

pub struct GuestSlots {
    pub wanted: SlotsWanted,
    slots: Vec<Slot>,
}

impl GuestSlots {
    /// Makes the ring `wanted` asks for and puts it in the guest's process. Returns the slots and
    /// their handles there, in order.
    pub fn make(
        device: &Device,
        draw: &Draw,
        vm: u128,
        wanted: SlotsWanted,
    ) -> Result<(Self, Vec<u64>), String> {
        let (raw, handles) = create_raw_slots(device, vm, &wanted)?;
        let made = Self::from_raw(draw, wanted, raw)?;
        Ok((made, handles))
    }

    /// Wraps pre-created raw slot textures for drawing on `draw`.
    pub(crate) fn from_raw(
        draw: &Draw,
        wanted: SlotsWanted,
        raw: Vec<(ID3D11Texture2D, IDXGIKeyedMutex)>,
    ) -> Result<Self, String> {
        let mut slots = Vec::with_capacity(raw.len());
        for (index, (texture, mutex)) in raw.into_iter().enumerate() {
            let picture =
                draw.picture_of(texture).map_err(|error| format!("slot {index}'s view: {error}"))?;
            slots.push(Slot { picture, mutex, held: false });
        }
        Ok(Self { wanted, slots })
    }

    /// Takes the read key of `slot` if the guest has let go of it, without waiting. The slot's
    /// picture, or `None` when it isn't the host's to read.
    pub fn take(&mut self, slot: u32) -> Option<&Picture> {
        let held = {
            let slot = self.slots.get_mut(slot as usize)?;
            if !slot.held {
                slot.held = acquire(&slot.mutex, HOST_KEY);
            }
            slot.held
        };
        held.then(|| &self.slots[slot as usize].picture)
    }

    /// The picture of a slot the host holds.
    pub fn picture(&self, slot: u32) -> Option<&Picture> {
        self.slots.get(slot as usize).filter(|slot| slot.held).map(|slot| &slot.picture)
    }

    /// Gives `slot` back to the guest to write, once the host is done reading it.
    pub fn give_back(&mut self, slot: u32) {
        if let Some(slot) = self.slots.get_mut(slot as usize)
            && slot.held
        {
            // SAFETY: releases a key this side holds.
            let _ = unsafe { slot.mutex.ReleaseSync(GUEST_KEY) };
            slot.held = false;
        }
    }
}

/// `AcquireSync` with no wait. `windows-rs` turns its `WAIT_TIMEOUT` (a success code) into `Ok`, so
/// this reads the HRESULT itself: only `S_OK` means the key is held.
fn acquire(mutex: &IDXGIKeyedMutex, key: u64) -> bool {
    // SAFETY: the interface's own method, called on it.
    let result: HRESULT = unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), key, 0) };
    result.0 == 0
}

pub(crate) type RawSlots = (Vec<(ID3D11Texture2D, IDXGIKeyedMutex)>, Vec<u64>);

pub(crate) fn create_raw_slots(
    device: &Device,
    vm: u128,
    wanted: &SlotsWanted,
) -> Result<RawSlots, String> {
    let duplicate = duplicate_export().ok_or("gdi32 has no D3DKMTDuplicateHandle")?;
    let description = D3D11_TEXTURE2D_DESC {
        Width: wanted.width,
        Height: wanted.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT(wanted.dxgi_format as i32),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32,
    };
    let mut raw = Vec::new();
    let mut handles = Vec::new();
    for index in 0..wanted.slots {
        // SAFETY: texture description lives for the call; shared handle is closed after duplication.
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            device
                .device
                .CreateTexture2D(&description, None, Some(&mut texture))
                .map_err(|error| format!("slot {index}: {error}"))?;
            let texture = texture.expect("made");
            let resource: IDXGIResource1 = texture.cast().map_err(|error| error.to_string())?;
            let shared = resource
                .CreateSharedHandle(None, (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0, None)
                .map_err(|error| format!("slot {index}'s handle: {error}"))?;
            let mut args = DuplicateArgs {
                resource: shared,
                vm_id: GUID::from_u128(vm),
                process_id: wanted.process_id,
                guest_handle: 0,
                access: 0,
                flags: 1,
            };
            let status = duplicate(&mut args);
            let _ = CloseHandle(shared);
            if status < 0 || args.guest_handle == 0 {
                return Err(format!(
                    "putting slot {index} in guest process {}: {status:#010x}",
                    wanted.process_id
                ));
            }
            let mutex: IDXGIKeyedMutex = texture.cast().map_err(|error| error.to_string())?;
            raw.push((texture, mutex));
            handles.push(args.guest_handle);
        }
    }
    Ok((raw, handles))
}

struct RawSlot {
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    held: bool,
}

/// Headless variant of [`GuestSlots`] without a swap chain, used by `--mcp-pipe` readback.
pub struct HeadlessSlots {
    pub wanted: SlotsWanted,
    slots: Vec<RawSlot>,
}

impl HeadlessSlots {
    pub fn make(device: &Device, vm: u128, wanted: SlotsWanted) -> Result<(Self, Vec<u64>), String> {
        let (raw, handles) = create_raw_slots(device, vm, &wanted)?;
        let slots = raw.into_iter().map(|(texture, mutex)| RawSlot { texture, mutex, held: false }).collect();
        Ok((Self { wanted, slots }, handles))
    }

    pub fn take(&mut self, slot: u32) -> Option<&ID3D11Texture2D> {
        let held = {
            let entry = self.slots.get_mut(slot as usize)?;
            if !entry.held {
                entry.held = acquire(&entry.mutex, HOST_KEY);
            }
            entry.held
        };
        held.then(|| &self.slots[slot as usize].texture)
    }

    pub fn give_back(&mut self, slot: u32) {
        if let Some(entry) = self.slots.get_mut(slot as usize)
            && entry.held
        {
            // SAFETY: releases the key this side acquired.
            let _ = unsafe { entry.mutex.ReleaseSync(GUEST_KEY) };
            entry.held = false;
        }
    }
}

fn duplicate_export() -> Option<Duplicate> {
    // SAFETY: gdi32's export, looked up by name; its signature is the one above.
    unsafe {
        let gdi = LoadLibraryW(w!("gdi32.dll")).ok()?;
        let found = GetProcAddress(gdi, s!("D3DKMTDuplicateHandle"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, Duplicate>(found))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_duplicate_argument_is_48_bytes() {
        assert_eq!(size_of::<super::DuplicateArgs>(), 48);
    }
}
