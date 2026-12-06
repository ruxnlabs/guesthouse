//! Which card a guest runs on. Each machine keeps its own: the app names an AMD card by its PCI
//! address in [`AMD_CARD_VARIABLE`], an Intel card in [`INTEL_CARD_VARIABLE`], or an NVIDIA card in
//! [`NVIDIA_CARD_VARIABLE`], and with none named the guest is on the NVIDIA card setup chose.

use guesthouse_backend::PciAddress;
use std::env;

pub const AMD_CARD_VARIABLE: &str = "GUESTHOUSE_AMD_CARD";
pub const INTEL_CARD_VARIABLE: &str = "GUESTHOUSE_INTEL_CARD";
pub const NVIDIA_CARD_VARIABLE: &str = "GUESTHOUSE_NVIDIA_CARD";
/// The PCI vendor and device numbers the guest's bus shows for its render device, as `1002:7ffe`.
/// The app chooses them (its `gpu_identity`), and they differ from the card's own.
pub const RENDER_ID_VARIABLE: &str = "GUESTHOUSE_RENDER_ID";

/// The AMD card the app named, if it named one.
pub fn amd_card() -> Result<Option<PciAddress>, String> {
    named_in(AMD_CARD_VARIABLE)
}

/// The Intel card the app named, if it named one.
pub fn intel_card() -> Result<Option<PciAddress>, String> {
    named_in(INTEL_CARD_VARIABLE)
}

/// The NVIDIA card the app named, if it named one other than setup's.
pub fn nvidia_card() -> Result<Option<PciAddress>, String> {
    named_in(NVIDIA_CARD_VARIABLE)
}

/// The vendor and device numbers the app said the guest's bus shows, if it said them right.
pub fn render_id() -> Option<(u16, u16)> {
    render_id_from(env::var(RENDER_ID_VARIABLE).ok().as_deref())
}

fn render_id_from(text: Option<&str>) -> Option<(u16, u16)> {
    let (vendor, device) = text?.trim().split_once(':')?;
    Some((u16::from_str_radix(vendor, 16).ok()?, u16::from_str_radix(device, 16).ok()?))
}

fn named_in(variable: &str) -> Result<Option<PciAddress>, String> {
    card_from(variable, env::var(variable).ok().as_deref())
}

fn card_from(variable: &str, text: Option<&str>) -> Result<Option<PciAddress>, String> {
    match text.map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => PciAddress::parse(text)
            .map(Some)
            .ok_or_else(|| format!("{variable} is {text}, which is not a PCI address.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_render_id_is_two_hex_numbers_or_nothing() {
        assert_eq!(render_id_from(Some("1002:7ffe")), Some((0x1002, 0x7FFE)));
        assert_eq!(render_id_from(Some(" 1002:7FFE\n")), Some((0x1002, 0x7FFE)));
        assert_eq!(render_id_from(None), None);
        assert_eq!(render_id_from(Some("")), None);
        assert_eq!(render_id_from(Some("1002")), None);
        assert_eq!(render_id_from(Some("1002:xyz")), None);
        assert_eq!(render_id_from(Some("10020:7ffe")), None);
    }

    #[test]
    fn no_card_named_is_the_nvidia_card() {
        assert_eq!(card_from(AMD_CARD_VARIABLE, None), Ok(None));
        assert_eq!(card_from(AMD_CARD_VARIABLE, Some("")), Ok(None));
    }

    #[test]
    fn a_named_card_is_read_as_its_address() {
        let card = card_from(AMD_CARD_VARIABLE, Some("0000:7c:00.0")).unwrap().unwrap();
        assert_eq!(card.to_string(), "0000:7c:00.0");
        let card = card_from(INTEL_CARD_VARIABLE, Some("0000:00:02.0")).unwrap().unwrap();
        assert_eq!(card.to_string(), "0000:00:02.0");
        let card = card_from(NVIDIA_CARD_VARIABLE, Some(" 0000:02:00.0\n")).unwrap().unwrap();
        assert_eq!(card.to_string(), "0000:02:00.0");
        assert_eq!(card_from(NVIDIA_CARD_VARIABLE, Some("")), Ok(None), "none is setup's card");
    }

    #[test]
    fn a_name_that_is_not_an_address_is_refused_by_its_variable() {
        let refused = card_from(INTEL_CARD_VARIABLE, Some("renderD128")).unwrap_err();
        assert!(refused.starts_with("GUESTHOUSE_INTEL_CARD is renderD128"), "{refused}");
        assert!(refused.contains("not a PCI address"));
        let refused = card_from(NVIDIA_CARD_VARIABLE, Some("nvidia1")).unwrap_err();
        assert!(refused.starts_with("GUESTHOUSE_NVIDIA_CARD is nvidia1"), "{refused}");
    }
}
