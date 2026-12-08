//! What the app windows' frames fall back to when the compositor refuses a view's buffer, so that no
//! window is ever left black. Each view puts the frame's own buffer on a surface of its own, and GTK
//! draws none of it, so a refused buffer showed nothing at all: GNOME on NVIDIA lists the card's
//! frames in rows (XR24, linear) and then refuses every one, while it takes the card's tiles (seen
//! on GNOME 51 with driver 620.85.02: 28 `failed` in 20 s, the full screen in tiles shown).
//!
//! The order: rows, which other compositors take (the app windows were made on KDE in rows), then
//! frames in memory, which go through `wl_shm` and which every compositor takes, at the cost of a
//! copy of each frame. Tiles come first where a view is ever given them.

/// How the frames come to the views now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Tiles,
    Rows,
    Memory,
}

/// What a refusal of a buffer in `layout` asks for next, if anything is left.
pub fn after_refusal(layout: Layout) -> Option<Layout> {
    match layout {
        Layout::Tiles => Some(Layout::Rows),
        Layout::Rows => Some(Layout::Memory),
        Layout::Memory => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_steps_from_tiles_to_rows_to_memory_and_no_further() {
        assert_eq!(after_refusal(Layout::Tiles), Some(Layout::Rows));
        assert_eq!(after_refusal(Layout::Rows), Some(Layout::Memory));
        assert_eq!(after_refusal(Layout::Memory), None, "memory goes through wl_shm, which is never refused");
    }
}
