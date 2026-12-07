//! The pixel formats of the guest's frames as the compositor is given them.

use wayland_client::protocol::wl_shm;

/// The bytes a pixel takes in the single-plane formats a buffer can be cut from by its offset.
pub(super) fn pixel_bytes(fourcc: u32) -> Option<u32> {
    match &fourcc.to_le_bytes() {
        b"XR24" | b"AR24" | b"XB24" | b"AB24" | b"RX24" | b"RA24" | b"BX24" | b"BA24" | b"XR30" | b"AR30"
        | b"XB30" | b"AB30" => Some(4),
        b"XR4H" | b"AR4H" | b"XB4H" | b"AB4H" => Some(8),
        _ => None,
    }
}

/// The same layout with its fourth channel unused. A guest's frames are opaque, but Windows leaves
/// the alpha of its desktop at or near 0, and a compositor that blends by it shows what is behind the
/// window through the guest's screen: under a see-through window, only the blur.
pub(super) fn opaque_twin(fourcc: u32) -> u32 {
    let twin: &[u8; 4] = match &fourcc.to_le_bytes() {
        b"AR24" => b"XR24",
        b"AB24" => b"XB24",
        b"RA24" => b"RX24",
        b"BA24" => b"BX24",
        b"AR30" => b"XR30",
        b"AB30" => b"XB30",
        b"AR4H" => b"XR4H",
        b"AB4H" => b"XB4H",
        _ => return fourcc,
    };
    u32::from_le_bytes(*twin)
}

/// DRM's modifier for rows one after another, the only layout whose pixel's place is offset + y * stride
/// + x * bytes.
pub(super) const LINEAR: u64 = 0;

/// A buffer of shared memory as `wl_shm` is asked for it: the pool's size, then the buffer's offset,
/// stride and format.
pub(super) type ShmLayout = (i32, i32, i32, wl_shm::Format);

/// How a picture in a file in memory goes in a `wl_shm` buffer, or why it can't. `wl_shm` has no
/// answer to refuse with: a wrong format, stride or size is a protocol error, which ends the
/// connection GTK shares with this. So only the two formats every compositor takes are used, and the
/// rest is checked here first. What a frame says can come from a guest.
pub(super) fn shm_layout(
    fourcc: u32,
    file_size: u64,
    (offset, stride): (u32, u32),
    (width, height): (i32, i32),
) -> Result<ShmLayout, &'static str> {
    let format = match &fourcc.to_le_bytes() {
        // Opaque either way, as `opaque_twin` says why.
        b"AR24" | b"XR24" => wl_shm::Format::Xrgb8888,
        _ => return Err("its format isn't one wl_shm is sure to take"),
    };
    let (Ok(width), Ok(height)) = (u64::try_from(width), u64::try_from(height)) else {
        return Err("its size is wrong");
    };
    let end = u64::from(stride).checked_mul(height).and_then(|rows| rows.checked_add(u64::from(offset)));
    let fits =
        width > 0 && height > 0 && width * 4 <= u64::from(stride) && end.is_some_and(|end| end <= file_size);
    if !fits {
        return Err("its picture doesn't fit the file");
    }
    let too_large = "it is too large for wl_shm";
    let size = i32::try_from(file_size).map_err(|_| too_large)?;
    let offset = i32::try_from(offset).map_err(|_| too_large)?;
    let stride = i32::try_from(stride).map_err(|_| too_large)?;
    Ok((size, offset, stride, format))
}

#[cfg(test)]
mod tests {
    use super::*;

    const XR24: u32 = u32::from_le_bytes(*b"XR24");
    const AR24: u32 = u32::from_le_bytes(*b"AR24");
    /// The tester's frame: 1900x988 in rows of 7680 bytes, in a slot of 8 MiB.
    const SLOT: u64 = 0x80_0000;

    #[test]
    fn a_frame_in_memory_goes_in_shm_with_its_own_layout() {
        let layout = shm_layout(XR24, SLOT, (0, 7680), (1900, 988));
        assert_eq!(layout, Ok((SLOT as i32, 0, 7680, wl_shm::Format::Xrgb8888)));
        let cut = shm_layout(AR24, SLOT, (7680 * 10 + 4 * 20, 7680), (800, 600));
        assert_eq!(cut, Ok((SLOT as i32, 7680 * 10 + 80, 7680, wl_shm::Format::Xrgb8888)));
    }

    #[test]
    fn what_would_end_the_connection_is_refused_here() {
        let ab24 = u32::from_le_bytes(*b"AB24");
        assert!(shm_layout(ab24, SLOT, (0, 7680), (1900, 988)).is_err());
        // Rows shorter than the picture, a picture past the file's end, no picture at all.
        assert!(shm_layout(XR24, SLOT, (0, 7000), (1900, 988)).is_err());
        assert!(shm_layout(XR24, SLOT, (SLOT as u32 - 7680, 7680), (1900, 988)).is_err());
        assert!(shm_layout(XR24, SLOT, (0, 7680), (0, 988)).is_err());
        assert!(shm_layout(XR24, SLOT, (0, 7680), (1900, -1)).is_err());
        assert!(shm_layout(XR24, 1 << 32, (0, 7680), (1900, 988)).is_err());
    }

    #[test]
    fn the_compositor_is_given_the_opaque_twin_of_each_format() {
        let code = |name: &[u8; 4]| u32::from_le_bytes(*name);
        for (alpha, opaque) in [
            (b"AR24", b"XR24"),
            (b"AB24", b"XB24"),
            (b"RA24", b"RX24"),
            (b"BA24", b"BX24"),
            (b"AR30", b"XR30"),
            (b"AB30", b"XB30"),
            (b"AR4H", b"XR4H"),
            (b"AB4H", b"XB4H"),
        ] {
            assert_eq!(opaque_twin(code(alpha)), code(opaque));
            assert_eq!(opaque_twin(code(opaque)), code(opaque), "an opaque format stays as it is");
            assert_eq!(pixel_bytes(code(alpha)), pixel_bytes(code(opaque)), "the same layout");
        }
    }
}
