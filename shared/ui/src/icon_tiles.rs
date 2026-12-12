//! The machines' icons as pictures GPUI draws, made once each and kept: the sidebar asks for them at
//! every frame it draws.

use crate::model::{MachineGlyph, MachineIcon, glyph_svg};
use gpui::{Image, ImageFormat, Rgba};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

thread_local! {
    static TILES: RefCell<HashMap<MachineIcon, Arc<Image>>> = RefCell::new(HashMap::new());
    static GLYPHS: RefCell<HashMap<(MachineGlyph, u32), Arc<Image>>> = RefCell::new(HashMap::new());
}

fn svg(text: String) -> Arc<Image> {
    Arc::new(Image::from_bytes(ImageFormat::Svg, text.into_bytes()))
}

/// The machine's whole tile: its colour with its glyph on it.
pub fn tile(icon: MachineIcon) -> Arc<Image> {
    TILES.with(|tiles| Arc::clone(tiles.borrow_mut().entry(icon).or_insert_with(|| svg(icon.tile_svg()))))
}

/// The glyph alone, in a colour of the theme's.
pub fn glyph(glyph: MachineGlyph, color: Rgba) -> Arc<Image> {
    let rgb = rgb_of(color);
    GLYPHS.with(|glyphs| {
        Arc::clone(glyphs.borrow_mut().entry((glyph, rgb)).or_insert_with(|| svg(glyph_svg(glyph, rgb))))
    })
}

fn rgb_of(color: Rgba) -> u32 {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u32;
    (channel(color.r) << 16) | (channel(color.g) << 8) | channel(color.b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_theme_colour_as_the_svg_writes_it() {
        assert_eq!(rgb_of(gpui::rgb(0x4c4f69)), 0x4c4f69);
        assert_eq!(rgb_of(gpui::rgba(0xf2f4f8ff)), 0xf2f4f8);
    }
}
