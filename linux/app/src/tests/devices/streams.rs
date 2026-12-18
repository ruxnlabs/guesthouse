//! USB relay plans use a generic layout when an exact profile is missing or ambiguous.
use super::{Scratch, plug};

#[test]
fn usb_streams_choose_only_supported_roles_and_unique_plugin_layouts() {
    use crate::actions::devices::usb::{Member, UsbFacts, stream};
    use guesthouse_app_core::plugins::provider::Offer;
    use guesthouse_app_core::usb::{UsbFunction, usb_devices};
    use guesthouse_plugins_core::Manifest;
    let scratch = Scratch::new();
    let mut context = guesthouse_app_core::testing::scratch_context(&scratch);
    context.usb_devices = scratch.path("usb");
    plug(&context.usb_devices, "1-1", (1, 1), "Private label", "03");
    let mut device = usb_devices(&context).pop().unwrap();
    device.functions = vec![UsbFunction::Gamepad];
    let mut facts = UsbFacts {
        machine: "test".into(),
        running: true,
        checked: true,
        devices: vec![device.clone()],
        ..Default::default()
    };
    let group = [Member { device: device.clone(), function: Some(UsbFunction::Gamepad) }];
    let plan =
        |f: &UsbFacts| serde_json::from_str::<serde_json::Value>(&stream::plan(f, &group).unwrap()).unwrap();
    let generic = plan(&facts);
    assert!(generic["items"][0]["layout"].is_null());
    assert!(!generic.to_string().contains("Private label"));
    let mut profiles =
        Manifest::parse(include_str!("../../../../../plugins/usb-profile-example/plugin.toml"))
            .unwrap()
            .usb_profiles;
    let slot = profiles.iter_mut().flat_map(|p| &mut p.slots).find(|s| s.layout.is_some()).unwrap();
    slot.model = Some("abcd:0001".into());
    let offer = Offer { generation: "one".into(), profiles, active: None, busy: vec![] };
    facts.providers.insert("one".into(), offer.clone());
    assert_eq!(plan(&facts)["items"][0]["layout"]["face"][0], 304);
    facts.providers.insert("two".into(), offer);
    assert_eq!(plan(&facts), generic);
    assert!(stream::plan(&facts, &[Member { device: device.clone(), function: None }]).is_none());
    facts.attached.insert(device.qemu_id());
    assert!(stream::plan(&facts, &group).is_none());
}
