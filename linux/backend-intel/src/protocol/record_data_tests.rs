use super::tests::{B580_REAL_CARD, facts, query};
use super::*;
use crate::protocol::bytes::{qword, word};
use std::collections::BTreeMap;
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    digits.chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap()).collect()
}

/// Every known bit where the record's table is not the driver's: (the driver's value, the
/// record's), by the bit's place in the table.
fn departures_from(record: &[u8], data: &DataTable) -> BTreeMap<usize, (bool, bool)> {
    let (values, known) = (hex(data.values), hex(data.known));
    assert_eq!((values.len(), known.len()), (card_data::TABLE_BYTES, card_data::TABLE_BYTES));
    let is = |bytes: &[u8], at: usize| bytes[at / 8] >> (at % 8) & 1 == 1;
    let table = &record[features::TABLE..];
    (0..card_data::TABLE_BYTES * 8)
        .filter(|&at| is(&known, at) && is(&values, at) != is(table, at))
        .map(|at| (at, (is(&values, at), is(table, at))))
        .collect()
}

fn place(feature: Feature) -> usize {
    (feature.byte - features::TABLE) * 8 + usize::from(feature.bit)
}

/// A flag where the record departs from the driver's table: the flag, the driver's value and
/// the record's.
type Departure = (Feature, bool, bool);

/// The departures named: each flag, with the driver's value and the record's.
fn named(departures: &[Departure]) -> BTreeMap<usize, (bool, bool)> {
    departures.iter().map(|&(feature, data, ours)| (place(feature), (data, ours))).collect()
}

/// The Direct3D 11 interface versions below 0x000B0023, the dword's five low bits, which a real
/// card offers and a record without the URB stage limits does not, as it offers the newest alone.
fn older_ddi_versions() -> Vec<Departure> {
    features::OLDER_DDI_VERSIONS.iter().map(|&version| (version, true, false)).collect()
}

/// The URB an Arc B580 gives through its hwconfig, as a tester's card logged it.
fn b580_urb() -> Urb {
    Urb {
        size_kb: 3840,
        vertex: UrbEntries { min: 64, max: 5888 },
        hull: UrbEntries { min: 0, max: 1548 },
        geometry: UrbEntries { min: 2, max: 1952 },
        domain: UrbEntries { min: 50, max: 4480 },
        task: UrbEntries { min: 0, max: 1548 },
        mesh: UrbEntries { min: 4, max: 1952 },
        max_starting_address: 127,
    }
}

/// The Direct3D 11 interface versions a record offers, as the dword's low sixteen bits.
fn ddi_versions(record: &[u8]) -> u32 {
    dword(record, at::DDI_VERSIONS).unwrap() & 0xFFFF
}

/// What every card's record departs from the driver's table in, where the driver says it.
fn always_departs() -> Vec<Departure> {
    let mut departures = vec![
        (features::SVM, true, false),
        (features::COMPRESSION[1], true, false),
        (features::TILE_MAPPED_RESOURCE, true, false),
        (features::TRANSLATION_TABLE, true, false),
        (features::USER_MODE_TRANSLATION_TABLE, true, false),
        (features::NULL_PAGES, true, false),
        (features::RENDER_COMPRESSION, true, false),
        (features::DRIVER_FLR, true, false),
        (CROSS_ADAPTER_CAPABILITY, true, false),
        (features::GPGPU_MID_THREAD_PREEMPT, false, true),
    ];
    departures.extend(older_ddi_versions());
    departures
}

fn unnamed(index: usize) -> Feature {
    features::bit("unnamed", index)
}

/// The flags the driver's table doesn't know that this backend sets, by name.
fn assert_backends_own(record: &[u8], name: &str) {
    for feature in [features::HW_SCHEDULING, features::WDDM2_64KB_PAGES, features::NEWEST_DDI_VERSION] {
        assert!(features::is_set(record, feature), "{name}: {}", feature.name);
    }
    for feature in [features::WDDM2_SVM, features::HW_SEMAPHORE_64] {
        assert!(!features::is_set(record, feature), "{name}: {}", feature.name);
    }
}

fn with(mut facts: RecordFacts, change: impl FnOnce(&mut RecordFacts)) -> RecordFacts {
    change(&mut facts);
    facts
}

/// A discrete card: memory of its own, which takes 4 KiB pages only on Battlemage.
fn discrete(facts: RecordFacts, small_pages: bool) -> RecordFacts {
    with(facts, |facts| {
        facts.local_memory = true;
        facts.local_memory_small_pages = small_pages;
    })
}

fn older(facts: RecordFacts) -> RecordFacts {
    with(facts, |facts| facts.xe2_tiling = false)
}

#[test]
fn every_family_gets_the_kernel_drivers_feature_table_but_where_this_record_departs() {
    let xe2_departures = || {
        let mut departures = always_departs();
        departures.extend([
            (features::COMPRESSION[0], true, false),
            (features::COMPRESSION[2], true, false),
            (features::COMPRESSION[3], true, false),
            (features::PML5, true, false),
            (unnamed(684), true, false),
        ]);
        departures
    };
    let cards: [(&str, RecordFacts, &DataTable, Vec<Departure>); 7] = [
        (
            "Alchemist G10 at revision 0",
            discrete(older(alchemist(0x5690, 0)), false),
            &ALCHEMIST_G10_REV_0_DATA,
            {
                let mut departures = always_departs();
                departures.extend([
                    // Its compute engine is xe's to give, and xe gives one.
                    (features::CCS_RING, false, true),
                    (features::CCS_NODE, false, true),
                    (features::CCS_MULTI_INSTANCE, true, false),
                ]);
                departures
            },
        ),
        ("Arc A770 at revision 8", discrete(older(alchemist(0x56A0, 8)), false), &ARC_A770_DATA, {
            let mut departures = always_departs();
            departures.extend([
                (features::COMPRESSION[0], true, false),
                (features::COMPRESSION[2], true, false),
                // G10's table has no compute ring at any revision; xe gives this card one.
                (features::CCS_RING, false, true),
                (features::CCS_NODE, false, true),
                (features::CCS_MULTI_INSTANCE, true, false),
            ]);
            departures
        }),
        (
            "Meteor Lake at revision 0",
            with(older(card(1272, 0x7D55, IpWord::new(12, 70, 0), Some(IpWord::new(13, 0, 0)))), |facts| {
                facts.platform.revision = 0;
            }),
            &METEOR_LAKE_7D55_DATA,
            always_departs(),
        ),
        (
            "Arrow Lake H",
            older(card(1273, 0x7D51, IpWord::new(12, 74, 0), Some(IpWord::new(13, 0, 0)))),
            &ARROW_LAKE_H_7D51_DATA,
            {
                let mut departures = always_departs();
                departures.extend([
                    (features::COMPRESSION[0], true, false),
                    (unnamed(684), true, false),
                    (unnamed(686), true, false),
                ]);
                departures
            },
        ),
        (
            "Lunar Lake",
            card(1275, 0x64A0, IpWord::new(20, 4, 4), Some(IpWord::new(20, 0, 0))),
            &LUNAR_LAKE_64A0_DATA,
            xe2_departures(),
        ),
        (
            "Panther Lake",
            card(1300, 0xB080, IpWord::new(30, 0, 4), Some(IpWord::new(30, 0, 0))),
            &PANTHER_LAKE_B080_DATA,
            xe2_departures(),
        ),
        (
            "Wildcat Lake",
            card(1300, 0xFD80, IpWord::new(30, 3, 0), Some(IpWord::new(30, 2, 0))),
            &WILDCAT_LAKE_FD80_DATA,
            xe2_departures(),
        ),
    ];
    for (name, facts, data, departures) in cards {
        let (record, telling) = build_telling(&facts);
        assert_eq!(departures_from(&record, data), named(&departures), "{name}");
        assert_backends_own(&record, name);
        let CardData::Built(built) = telling.card_data else { panic!("{name} is covered") };
        assert_eq!(built.feature_bits, feature_bits(&record), "{name}");
    }
}

#[test]
fn a_card_with_a_class_other_than_vga_loses_the_bit_that_says_it() {
    let lunar_lake = card(1275, 0x64A0, IpWord::new(20, 4, 4), Some(IpWord::new(20, 0, 0)));
    let vga = build(&lunar_lake);
    let other = build(&with(lunar_lake, |facts| facts.pci_class = 0x03_8000));
    let vga_bit = features::bit("VGA-compatible", 8);
    assert!(features::is_set(&vga, vga_bit) && !features::is_set(&other, vga_bit));
    assert_eq!(feature_bits(&vga), feature_bits(&other) + 1);
}

#[test]
fn the_platform_words_are_the_kernel_drivers() {
    let read = |record: &[u8], at| dword(record, at).unwrap();
    let lunar_lake = with(card(1275, 0x64A0, IpWord::new(20, 4, 4), Some(IpWord::new(20, 0, 0))), |facts| {
        facts.subsystem = (0x1028, 0x0C3B);
    });
    let record = build(&lunar_lake);
    assert_eq!(read(&record, at::PLATFORM_TYPE), 2, "mobile");
    assert_eq!(read(&record, at::DISPLAY_CORE), 0xF00, "display 20.00's");
    assert_eq!(read(&record, at::RENDER_CORE), 0xC09);
    assert_eq!(read(&record, at::MEDIA_CORE), 0x1000, "media 20.00's");
    assert_eq!(read(&record, at::GT_TYPE), 0);
    assert_eq!(read(&record, at::PCH_FAMILY), 0, "left as it was");
    assert_eq!(
        (word(&record, at::SUBSYSTEM_VENDOR), word(&record, at::SUBSYSTEM)),
        (Some(0x1028), Some(0x0C3B))
    );
    assert_eq!(read(&record, at::DISPLAY_IP), IpWord::new(20, 0, 0).0, "the platform's, at revision 0");
    assert_eq!(read(&record, at::MEDIA_IP), IpWord::new(20, 0, 0).0);
    assert_eq!(word(&record, at::REVISION_AGAIN), Some(4));
    assert_eq!(read(&record, at::DISPLAY_IP_CORE), 0xF00);
    for slot in 0..4 {
        assert_eq!(read(&record, at::RENDER_IP_CORES + slot * 4), 0xC09);
        assert_eq!(read(&record, at::MEDIA_IP_CORES + slot * 4), 0x1000);
    }
    let a770 = build(&discrete(older(alchemist(0x56A0, 8)), false));
    assert_eq!((read(&a770, at::PLATFORM_TYPE), read(&a770, at::DISPLAY_CORE)), (1, 0x11), "desktop");
    assert_eq!(read(&a770, at::DISPLAY_IP), 0, "Alchemist has no IP versions");
    assert_eq!(read(&a770, at::DISPLAY_IP_CORE), 0, "nor per-IP cores");
    // Platform type, display core, media core and GT type.
    let words = |record: &[u8]| {
        [at::PLATFORM_TYPE, at::DISPLAY_CORE, at::MEDIA_CORE, at::GT_TYPE].map(|at| read(record, at))
    };
    for (name, facts, expected) in [
        (
            "Meteor Lake",
            older(card(1272, 0x7D55, IpWord::new(12, 70, 0), Some(IpWord::new(13, 0, 0)))),
            [2, 0xE00, 0xD00, 0],
        ),
        (
            "Arrow Lake",
            older(card(1273, 0x7D51, IpWord::new(12, 74, 0), Some(IpWord::new(13, 0, 0)))),
            [2, 0xE00, 0xD00, 0],
        ),
        (
            "Panther Lake",
            card(1300, 0xB080, IpWord::new(30, 0, 4), Some(IpWord::new(30, 0, 0))),
            [2, 0x1E00, 0x1E00, 0],
        ),
        (
            "Wildcat Lake",
            card(1300, 0xFD80, IpWord::new(30, 3, 0), Some(IpWord::new(30, 2, 0))),
            [2, 0x1E00, 0x1E00, 0],
        ),
    ] {
        assert_eq!(words(&build(&facts)), expected, "{name}");
    }
}

#[test]
fn a_media_ip_the_data_has_no_core_for_leaves_it_at_zero_and_says_so() {
    let facts = card(1275, 0x64A0, IpWord::new(20, 4, 4), Some(IpWord::new(20, 9, 0)));
    let (record, telling) = build_telling(&facts);
    assert_eq!(dword(&record, at::MEDIA_CORE), Some(0));
    assert_eq!(dword(&record, at::MEDIA_IP), Some(IpWord::new(20, 9, 0).0));
    let CardData::Built(built) = telling.card_data else { panic!("covered") };
    assert_eq!(built.unknown, ["the media core of media 20.09"]);
    assert!(built.to_string().ends_with(" unknown=\"the media core of media 20.09\""));
}

#[test]
fn every_hwconfig_key_goes_where_the_kernel_driver_puts_it_and_wins() {
    let facts = with(facts(), |facts| {
        facts.gt.max_eu_per_subslice = 16;
        facts.hwconfig = vec![(46, 2048), (60, 26), (11, 4), (25, 2), (71, 8), (68, 768), (999, 7)];
    });
    let (record, telling) = build_telling(&facts);
    let read = |at| dword(&record, at).unwrap();
    assert_eq!(read(0x2180), 2048, "ray tracing stacks per core");
    assert_eq!(read(0x22FC), 0, "bindless surface offset bits, kept at zero");
    assert_eq!(read(0x219C), 4, "memory type");
    assert_eq!((read(0x21A8), read(0x239C)), (2, 2), "the most video engines, in both places");
    assert_eq!(read(at::MAX_EU_PER_SUBSLICE), 8, "the key, over what was worked out without it");
    let CardData::Built(built) = telling.card_data else { panic!("covered") };
    assert_eq!(built.hwconfig_keys, 4, "two keys have no place in the record and one is kept out");
}

#[test]
fn the_log_line_names_the_platform_the_bits_and_the_defaults() {
    let (record, telling) = build_telling(&facts());
    let CardData::Built(built) = telling.card_data else { panic!("covered") };
    assert_eq!(
        built.to_string(),
        format!(
            "platform=\"Lunar Lake\" device=0x64a0 pci_rev=0x04 bits={} hwconfig_keys=0 defaults=\"display IP by \
             platform, display revision 0, the guest's Windows settings, PCI capabilities as the platform's cards \
             have them, every display pipe present, a CPU that is not a Xeon, a fuse word xe doesn't report, as \
             zero\"",
            feature_bits(&record)
        )
    );
    let arrow_lake = older(card(1273, 0x7D51, IpWord::new(12, 74, 0), Some(IpWord::new(13, 0, 0))));
    let CardData::Built(built) = build_telling(&arrow_lake).1.card_data else { panic!("covered") };
    assert!(built.defaults.contains(&SUBSYSTEM_DEFAULT) && !built.defaults.contains(&FUSE_WORD_DEFAULT));
}

#[test]
fn a_device_the_data_does_not_list_keeps_this_backends_own_feature_table_and_platform_words() {
    // A Battlemage device the data has no table for, with a hwconfig key it would copy.
    let facts = with(card(1274, 0xE20D, IpWord::new(20, 1, 0), Some(IpWord::new(13, 1, 1))), |facts| {
        facts.subsystem = (0x8086, 0x1100);
        facts.hwconfig = vec![(46, 2048)];
        facts.local_memory = true;
        facts.local_memory_small_pages = true;
    });
    let (record, telling) = build_telling(&facts);
    assert_eq!(
        telling.card_data,
        CardData::Uncovered { device: 0xE20D, revision: 4, feature_bits: feature_bits(&record) }
    );
    // The memory model's three, hardware scheduling, Xe2's tiling, the engines' and preemption's
    // seven, memory on the card, the four pipeline levels and the one interface version.
    assert_eq!(feature_bits(&record), 18, "this backend's flags alone");
    assert!(!features::is_set(&record, features::LOCAL_MEMORY_ALLOWS_4KB));
    assert_eq!(dword(&record, at::GT_TYPE), Some(18));
    assert_eq!(dword(&record, at::DISPLAY_CORE), Some(0x0C09), "the generation's");
    for at in
        [at::SUBSYSTEM_VENDOR, at::MEDIA_CORE, at::DISPLAY_IP, at::MEDIA_IP, at::DISPLAY_IP_CORE, 0x2180]
    {
        assert_eq!(dword(&record, at), Some(0), "{at:#x}");
    }
}

#[test]
fn the_arc_b580_gets_the_table_intels_kernel_driver_gives_it() {
    let b580 = RecordFacts {
        urb: b580_urb(),
        ..card(1274, 0xE20B, IpWord::new(20, 1, 0), Some(IpWord::new(13, 1, 1)))
    };
    let (record, outcome) = build_telling(&b580);
    let mut ours = table_of(&record);
    let mut real = expected(B580_REAL_CARD);
    assert_eq!(real.len(), 193);
    // Where this backend's record departs from a real card's, each entry by name: (entry, the
    // real card's value, this record's).
    let departures = [
        // This backend's own two, the virtual machine's and tiled resources: the same as a
        // real card's.
        (VIRTUAL_MACHINE_WORKAROUND.0, 1, 1),
        (TILED_RESOURCES_WORKAROUND.0, 1, 1),
        // The render cache keyed by binding table, which xe's queues aren't unless made so.
        (RENDER_CACHE_KEYING_WORKAROUND, 1, 0),
    ];
    for (entry, real_value, our_value) in departures {
        assert_eq!(real.remove(&entry).unwrap_or(0), real_value, "{entry}");
        assert_eq!(ours.remove(&entry).unwrap_or(0), our_value, "{entry}");
    }
    assert_eq!(ours, real);
    assert_eq!(features::workaround(&record, 2835), Some(1), "with the table's unnamed bit 445");
    assert_eq!(features::workaround(&record, 2964), Some(2), "the compositor follows it");
    assert_eq!(record[0x96A] & 0xF, 0x02, "the low half of the byte Direct3D 11 tests");
    let Outcome::Built(built) = outcome.workarounds else { panic!("the B580 is covered") };
    assert_eq!(built.entries, 193, "as many as a real card's");
}

#[test]
fn the_arc_b580_keeps_its_render_cache_entry_when_every_render_queue_is_keyed_by_binding_table() {
    let b580 = card(1274, 0xE20B, IpWord::new(20, 1, 0), Some(IpWord::new(13, 1, 1)));
    let keyed = build(&RecordFacts { render_cache_keyed: true, ..b580.clone() });
    let plain = build(&b580);
    assert_eq!(features::workaround(&keyed, RENDER_CACHE_KEYING_WORKAROUND), Some(1), "the table's");
    assert_eq!(features::workaround(&plain, RENDER_CACHE_KEYING_WORKAROUND), Some(0));
    let (mut keyed_table, mut plain_table) = (table_of(&keyed), table_of(&plain));
    keyed_table.remove(&RENDER_CACHE_KEYING_WORKAROUND);
    plain_table.remove(&RENDER_CACHE_KEYING_WORKAROUND);
    assert_eq!(keyed_table, plain_table, "nothing else differs");
    let differ = keyed.iter().zip(&plain).filter(|(a, b)| a != b).count();
    assert_eq!(differ, 1, "one byte, the entry's");
}

#[test]
fn every_other_family_gets_its_table() {
    let cards = [
        ("Lunar Lake", card(1275, 0x64A0, IpWord::new(20, 4, 4), Some(IpWord::new(20, 0, 0))), LUNAR_LAKE),
        ("Meteor Lake", card(1272, 0x7D55, IpWord::new(12, 70, 0), Some(IpWord::new(13, 0, 0))), METEOR_LAKE),
        (
            "Panther Lake",
            card(1300, 0xB080, IpWord::new(30, 0, 4), Some(IpWord::new(30, 0, 0))),
            PANTHER_LAKE,
        ),
        ("Alchemist G11 rev 0", alchemist(0x5693, 0), ALCHEMIST_G11_REV_0),
        ("Alchemist G11 rev 8", alchemist(0x5693, 8), ALCHEMIST_G11_REV_8),
        ("Arc A770", alchemist(0x56A0, 8), ALCHEMIST_A770),
    ];
    for (name, facts, table) in cards {
        let record = build(&facts);
        let mut real = expected(table);
        // Kept clear on every card, as on the B580, unless every render queue is keyed so.
        assert_eq!(table_of(&build(&RecordFacts { render_cache_keyed: true, ..facts })), real, "{name}");
        real.remove(&RENDER_CACHE_KEYING_WORKAROUND);
        assert_eq!(table_of(&record), real, "{name}");
    }
    assert_eq!(features::workaround(&build(&alchemist(0x56A0, 8)), 2964), Some(0));
}

#[test]
fn a_card_whose_ip_the_data_does_not_cover_keeps_only_this_backends_entries() {
    let unknown = card(1274, 0xE20B, IpWord::new(20, 9, 0), Some(IpWord::new(13, 1, 1)));
    let (record, outcome) = build_telling(&unknown);
    assert_eq!(outcome.workarounds, Outcome::Uncovered("render 20.09".into()));
    assert_eq!(table_of(&record), BTreeMap::from([(535, 1), (968, 1)]));
}

#[test]
fn the_virtual_machine_workaround_entry_is_set_and_its_neighbours_are_not() {
    let record = build(&facts());
    assert_eq!(features::workaround(&record, 968), Some(1));
    assert_eq!(record[0x584], 1);
    assert_eq!(features::workaround(&record, 969), Some(0));
    assert_eq!(features::workaround(&record, 967), Some(0));
}

#[test]
fn clocks_counts_and_memory_land_where_they_belong() {
    let record = build(&facts());
    assert_eq!(dword(&record, at::TIMESTAMP_FREQUENCY), Some(19_200_000));
    assert_eq!(dword(&record, at::TIMESTAMP_FREQUENCY + 4), Some(0), "a 32-bit field");
    assert_eq!(dword(&record, at::THREADS_PER_EU), Some(8));
    let name = &record[at::ADAPTER_NAME..at::ADAPTER_NAME + ADAPTER_NAME_SIZE];
    assert_eq!(&name[..17], b"Intel GPU 0x64a0\0");
    assert_eq!(dword(&record, at::ENGINE_MAXIMA), Some(1), "render");
    assert_eq!(dword(&record, 0x21AC), Some(2), "MaxVECS, where compute-runtime's tokens put it");
    assert_eq!(dword(&record, at::ENGINE_MAXIMA + 16), Some(1), "copy");
    assert_eq!(dword(&record, at::MIN_RENDER_FREQUENCY), Some(400));
    assert_eq!(dword(&record, at::MAX_RENDER_FREQUENCY), Some(2050));
    assert_eq!(dword(&record, at::NUMBER_OF_EUS), Some(64));
    assert_eq!(dword(&record, at::EU_COUNT), Some(64));
    assert_eq!(dword(&record, at::THREAD_COUNT), Some(512));
    assert_eq!(dword(&record, at::DUAL_SUBSLICE_COUNT), Some(8));
    assert_eq!(qword(&record, at::SYSTEM_SHARED_MEMORY), Some(16 << 30));
    assert_eq!(qword(&record, at::DEDICATED_VIDEO_MEMORY), Some(0));
}

#[test]
fn the_urb_goes_where_gt_system_info_has_it_and_reads_back() {
    let urb = b580_urb();
    let record = build(&RecordFacts { urb, ..facts() });
    let read = |at| dword(&record, at).unwrap();
    assert_eq!(read(0x211C), 3840);
    assert_eq!([read(0x2120), read(0x2124)], [64, 5888], "vertex");
    assert_eq!([read(0x2130), read(0x2134)], [0, 1548], "hull");
    assert_eq!([read(0x2138), read(0x213C)], [2, 1952], "geometry");
    assert_eq!([read(0x2140), read(0x2144)], [50, 4480], "domain");
    assert_eq!([read(0x2150), read(0x2154), read(0x2158), read(0x215C)], [0, 1548, 4, 1952]);
    assert_eq!(read(0x2174), 127);
    assert_eq!(super::urb(&record), urb);
    assert_eq!(
        urb.to_string(),
        "size_kb=3840 vs=64-5888 hs=0-1548 gs=2-1952 ds=50-4480 task=0-1548 mesh=4-1952 max_start=127"
    );
}

#[test]
fn the_timestamp_frequency_is_not_written_over_the_vertex_stages_most_entries() {
    let record = build(&facts());
    assert_eq!(dword(&record, at::TIMESTAMP_FREQUENCY), Some(19_200_000));
    assert_eq!(dword(&record, at::VS_URB_ENTRIES + 4), Some(0));
}

#[test]
fn the_kernel_drivers_interface_version_is_a_gap_left_at_zero() {
    assert_eq!(dword(&build(&facts()), 0), Some(0));
}

#[test]
fn the_registry_path_names_the_device_key_and_ends_in_zero() {
    let record = build(&facts());
    let field = &record[at::DEVICE_REGISTRY_PATH..at::PRODUCT_FAMILY];
    let end = field.iter().position(|&byte| byte == 0).unwrap();
    assert_eq!(&field[..end], br"\REGISTRY\MACHINE\SOFTWARE\Guesthouse\Intel adapter");
    assert!(field[end..].iter().all(|&byte| byte == 0));
}

#[test]
fn the_record_carries_the_partition_the_escape_gives() {
    let record = build(&facts());
    assert_eq!(partition::read(&record[at::PARTITION..at::PARTITION + partition::SIZE]), partition::ours());
    assert_eq!(
        at::PARTITION + partition::SIZE,
        at::FROM_VIRTUAL_MACHINE,
        "it ends where the next field starts"
    );
}

#[test]
fn a_record_with_the_urb_stage_limits_offers_every_direct3d_11_interface_version() {
    let b580 = card(1274, 0xE20B, IpWord::new(20, 1, 0), Some(IpWord::new(13, 1, 1)));
    for (name, facts) in [("a card the data lists", b580), ("a card it doesn't", facts())] {
        let record = build(&RecordFacts { urb: b580_urb(), ..facts });
        assert_eq!(ddi_versions(&record), 0xFFFF, "{name}");
    }
}

#[test]
fn a_record_short_of_a_stage_limit_offers_the_newest_direct3d_11_interface_version_alone() {
    assert_eq!(ddi_versions(&build(&facts())), 1 << 15, "0x000B002D, and none of the older ones");
    let short_of: [fn(&mut Urb); 4] = [
        |urb| urb.vertex.max = 0,
        |urb| urb.hull.max = 0,
        |urb| urb.domain.max = 0,
        |urb| urb.geometry.max = 0,
    ];
    for (stage, clear) in short_of.into_iter().enumerate() {
        let mut urb = b580_urb();
        clear(&mut urb);
        assert_eq!(ddi_versions(&build(&RecordFacts { urb, ..facts() })), 1 << 15, "stage {stage}");
    }
    let mut urb = b580_urb();
    (urb.task.max, urb.mesh.max) = (0, 0);
    assert_eq!(ddi_versions(&build(&RecordFacts { urb, ..facts() })), 0xFFFF, "task and mesh don't count");
}

#[test]
fn the_arc_b580_without_the_stage_limits_departs_from_a_real_cards_table_in_six_entries() {
    let b580 = card(1274, 0xE20B, IpWord::new(20, 1, 0), Some(IpWord::new(13, 1, 1)));
    let with_limits = table_of(&build(&RecordFacts { urb: b580_urb(), ..b580.clone() }));
    let without = table_of(&build(&b580));
    let entries: BTreeMap<_, _> = (1400..1416)
        .filter(|entry| with_limits.get(entry) != without.get(entry))
        .map(|entry| (entry, (with_limits.get(&entry).copied(), without.get(&entry).copied())))
        .collect();
    let one = Some(1);
    assert_eq!(
        entries,
        BTreeMap::from([
            (1404, (None, one)),
            (1405, (one, None)),
            (1406, (None, one)),
            (1408, (one, None)),
            (1409, (None, one)),
            (1412, (None, one)),
        ])
    );
}

#[test]
fn with_the_stage_limits_the_older_versions_are_offered_as_the_drivers_table_offers_them() {
    let lunar_lake = card(1275, 0x64A0, IpWord::new(20, 4, 4), Some(IpWord::new(20, 0, 0)));
    let without = departures_from(&build(&lunar_lake), &LUNAR_LAKE_64A0_DATA);
    let with_limits =
        departures_from(&build(&RecordFacts { urb: b580_urb(), ..lunar_lake }), &LUNAR_LAKE_64A0_DATA);
    for version in features::OLDER_DDI_VERSIONS {
        assert_eq!(without.get(&place(version)), Some(&(true, false)), "{}", version.name);
        assert_eq!(with_limits.get(&place(version)), None, "{}", version.name);
    }
    assert_eq!(without.len(), with_limits.len() + features::OLDER_DDI_VERSIONS.len());
}

#[test]
fn the_first_ask_is_for_the_adapter_count() {
    let mut out = Vec::new();
    let (status, asked) = answer(&build(&facts()), &query(COUNT_SIZE, &[0; 4]), &mut out);
    assert_eq!((status, asked), (Status::SUCCESS, Asked::Count));
    assert_eq!(out, 1u32.to_le_bytes());
}

#[test]
fn the_record_goes_back_with_the_guests_build_stamp() {
    let mut ask = vec![0u8; RECORD_SIZE];
    put_dword(&mut ask, at::BUILD_STAMP, 0x000F_0001);
    let mut out = vec![0xAA; 4];
    let (status, asked) = answer(&build(&facts()), &query(RECORD_SIZE, &ask), &mut out);
    assert_eq!(status, Status::SUCCESS);
    assert_eq!(asked, Asked::Record { build_stamp: 0x000F_0001 });
    assert_eq!(out.len(), 4 + RECORD_SIZE);
    assert_eq!(dword(&out[4..], at::BUILD_STAMP), Some(0x000F_0001));
    assert_eq!(dword(&out[4..], at::RENDER_CORE), Some(0x0C09));
}

#[test]
fn any_other_size_is_refused_as_the_kernel_driver_refuses_it() {
    for size in [0, 8, RECORD_SIZE - 1, RECORD_SIZE + 1, 2 * RECORD_SIZE] {
        let mut out = Vec::new();
        let (status, asked) = answer(&build(&facts()), &query(size, &[]), &mut out);
        assert_eq!(status, Status::INVALID_PARAMETER, "{size}");
        assert!(matches!(asked, Asked::Refused(_)), "{size}");
        assert!(out.is_empty());
    }
}

#[test]
fn the_summary_reads_back_what_was_built() {
    let text = summary(&build(&facts())).to_string();
    assert_eq!(
        text,
        "product_family=1275 render_core=0xc09 device=0x64a0 render_ip=0x5010004 eus=64 vm=1 compression=off"
    );
}

/// 211 entries.
const LUNAR_LAKE: &str = "\
    91:1 427:1 535:1 705:1 830:1 876:1 925:1 926:1 957:1 968:1 982:1 984:1 1002:1 1022:1 1093:1 \
    1234:1 1249:1 1261:1 1316:1 1385:1 1398:1 1401:1 1402:1 1403:1 1404:1 1406:1 1407:1 1409:1 \
    1410:1 1412:1 1413:1 1414:1 1432:1 1433:1 1468:1 1527:1 1528:1 1552:1 1982:1 2163:2 2287:1 \
    2457:1 2485:1 2500:8 2501:8 2503:8 2523:8 2525:4 2532:2 2533:2 2534:2 2535:1 2539:2 2540:2 \
    2541:6 2542:4 2543:4 2544:2 2554:2 2559:2 2563:2 2569:2 2571:8 2572:8 2574:8 2581:2 2585:8 \
    2588:8 2595:2 2596:2 2597:4 2599:8 2601:8 2604:4 2607:2 2613:2 2615:6 2616:6 2619:8 2627:4 \
    2631:2 2633:2 2635:2 2644:2 2645:2 2648:4 2651:8 2654:4 2655:4 2657:8 2658:8 2661:2 2662:2 \
    2663:2 2664:8 2665:2 2667:2 2668:2 2671:6 2672:4 2676:2 2678:6 2682:2 2683:2 2687:2 2693:8 \
    2695:2 2697:2 2698:2 2699:4 2700:8 2702:8 2705:4 2706:8 2710:2 2714:2 2719:2 2720:8 2721:2 \
    2722:6 2723:8 2725:2 2734:2 2735:2 2741:4 2742:8 2743:8 2744:2 2748:2 2749:4 2751:4 2752:2 \
    2755:8 2756:6 2757:2 2759:8 2760:4 2763:2 2764:6 2765:2 2768:4 2769:4 2771:2 2773:8 2774:8 \
    2776:4 2777:2 2779:8 2781:2 2782:2 2783:2 2784:2 2785:8 2788:8 2789:2 2790:4 2791:8 2792:2 \
    2793:2 2794:2 2796:8 2799:8 2802:2 2803:2 2811:2 2822:8 2825:8 2826:8 2827:2 2836:1 2838:1 \
    2843:1 2847:1 2849:1 2853:8 2854:2 2856:6 2858:8 2864:1 2865:1 2867:2 2869:2 2871:2 2873:8 2874:6 \
    2876:2 2877:2 2878:2 2882:4 2888:2 2893:2 2896:8 2899:4 2913:2 2922:4 2924:8 2927:2 2928:8 \
    2930:8 2935:6 2938:4 2943:6 2948:6 2949:2 2964:2 3014:2 3023:1 3024:1 3039:3 3040:5 3041:9";
/// 248 entries.
const METEOR_LAKE: &str = "\
    91:1 399:1 415:1 427:1 535:1 692:1 705:1 706:1 771:1 876:1 925:1 926:1 957:1 968:1 982:1 \
    983:1 1002:1 1021:1 1093:1 1138:1 1234:1 1249:1 1261:1 1316:1 1385:1 1398:1 1401:1 1402:1 \
    1403:1 1404:1 1406:1 1407:1 1409:1 1410:1 1412:1 1413:1 1414:1 1432:1 1433:1 1439:1 1442:1 \
    1468:1 1527:1 1528:1 1552:1 1726:2 1917:2 1982:1 2132:2 2147:8 2159:8 2172:2 2191:2 2197:2 \
    2198:2 2201:6 2223:2 2225:2 2229:2 2232:2 2238:6 2240:2 2241:2 2245:2 2246:2 2250:2 2251:2 \
    2252:2 2258:8 2261:8 2265:1 2266:2 2267:2 2268:2 2270:2 2273:2 2275:8 2277:2 2278:8 2280:2 \
    2283:2 2284:2 2286:2 2288:2 2289:2 2295:2 2300:2 2301:2 2302:2 2303:2 2340:2 2343:6 2344:2 \
    2349:8 2350:8 2352:4 2354:2 2356:2 2357:2 2358:2 2360:2 2363:2 2365:2 2367:8 2368:8 2376:8 \
    2379:8 2380:2 2385:2 2386:2 2387:2 2388:2 2389:2 2390:2 2391:2 2394:2 2397:4 2399:2 2400:2 \
    2401:2 2403:4 2404:2 2411:8 2413:2 2416:2 2421:4 2436:2 2437:8 2438:1 2440:2 2442:2 2443:2 \
    2444:2 2446:2 2447:2 2449:2 2451:2 2452:2 2455:2 2456:8 2457:1 2462:4 2467:2 2468:2 2470:8 \
    2471:2 2473:4 2475:2 2476:2 2477:8 2480:8 2484:2 2485:1 2487:2 2491:2 2498:2 2499:2 2500:8 \
    2502:2 2503:8 2507:2 2513:2 2517:2 2518:4 2520:2 2521:2 2522:2 2523:8 2524:2 2526:2 2535:1 \
    2538:2 2543:4 2560:2 2571:8 2572:8 2574:8 2575:8 2577:6 2582:4 2586:2 2587:2 2588:8 2593:2 \
    2594:6 2596:2 2603:2 2604:6 2614:8 2621:2 2623:2 2629:2 2630:2 2639:4 2642:2 2645:4 2646:4 \
    2649:2 2651:8 2656:8 2659:2 2672:4 2683:2 2691:8 2704:2 2705:4 2708:2 2709:8 2712:4 2716:6 \
    2721:2 2733:8 2741:4 2742:8 2743:8 2753:8 2759:8 2774:8 2779:8 2791:8 2796:8 2799:8 2810:2 \
    2822:8 2827:2 2836:1 2839:1 2841:1 2842:1 2843:1 2857:2 2863:2 2865:1 2866:8 2874:6 2880:2 \
    2882:4 2896:8 2921:8 2922:4 2924:8 2928:8 2930:8 2968:8 3024:1 3039:3 3040:5 3041:9";
/// 148 entries.
const PANTHER_LAKE: &str = "\
    91:1 427:1 535:1 705:1 830:1 876:1 925:1 926:1 957:1 968:1 982:1 1002:1 1093:1 1234:1 1249:1 \
    1261:1 1316:1 1385:1 1398:1 1401:1 1402:1 1403:1 1404:1 1406:1 1407:1 1409:1 1410:1 1412:1 \
    1413:1 1414:1 1432:1 1433:1 1468:1 1527:1 1528:1 1552:1 2287:1 2457:1 2534:2 2535:1 2559:2 \
    2662:2 2671:4 2705:4 2717:4 2718:8 2720:8 2732:8 2734:2 2741:4 2742:8 2743:8 2748:2 2749:4 \
    2751:4 2752:2 2755:8 2756:6 2760:4 2761:4 2763:2 2764:6 2768:4 2769:4 2772:8 2773:8 2774:8 \
    2777:2 2779:8 2781:2 2782:2 2783:2 2785:8 2788:8 2789:2 2792:2 2796:8 2797:4 2799:8 2801:8 \
    2802:2 2803:2 2804:2 2812:8 2819:2 2822:8 2825:8 2826:8 2828:4 2831:2 2832:4 2836:1 2838:1 \
    2843:1 2847:1 2849:1 2852:2 2853:8 2854:2 2858:8 2859:8 2862:8 2865:1 2869:2 2870:4 2871:2 2874:6 \
    2876:2 2877:2 2878:2 2879:8 2883:2 2885:4 2890:2 2891:4 2893:2 2896:8 2903:4 2907:4 2910:8 \
    2911:8 2913:2 2922:4 2924:8 2926:8 2927:2 2928:8 2930:8 2931:4 2935:6 2938:4 2940:4 2943:6 \
    2948:6 2949:2 2952:8 2964:2 2973:2 2977:8 2984:2 3005:8 3013:8 3014:2 3023:1 3030:1 3039:3 \
    3040:5 3041:9";
/// 297 entries.
const ALCHEMIST_G11_REV_0: &str = "\
    0:1 1:1 91:1 92:1 96:1 97:1 310:1 318:1 399:1 415:1 427:1 535:1 675:1 692:1 705:1 706:1 \
    707:1 771:1 876:1 881:1 883:1 925:1 926:1 957:1 968:1 970:1 981:1 986:1 997:1 1016:1 1020:1 \
    1022:1 1093:1 1138:1 1234:1 1249:1 1250:1 1257:1 1261:1 1316:1 1328:1 1337:1 1385:1 1398:1 \
    1401:1 1402:1 1403:1 1404:1 1406:1 1407:1 1409:1 1410:1 1412:1 1413:1 1414:1 1438:1 1439:1 \
    1468:1 1471:1 1475:1 1500:1 1527:1 1528:1 1552:1 1582:1 1594:1 1624:1 1684:1 1726:1 1728:1 \
    1793:1 1816:1 1819:1 1830:1 1844:1 1847:1 1854:1 1871:1 1893:1 1917:1 1952:1 1953:1 1960:1 \
    1967:1 1981:1 1982:1 1999:1 2009:1 2011:1 2020:1 2024:1 2025:1 2028:1 2031:1 2034:1 2062:1 \
    2070:1 2071:1 2072:1 2078:1 2083:1 2086:1 2093:1 2094:1 2095:1 2097:1 2102:1 2103:1 2107:1 \
    2109:1 2112:1 2119:1 2122:1 2123:1 2125:1 2129:1 2130:1 2131:1 2132:1 2140:1 2142:1 2147:1 \
    2148:1 2149:1 2152:1 2153:1 2154:1 2157:1 2159:1 2160:1 2161:1 2162:1 2165:1 2166:1 2169:1 \
    2171:1 2172:1 2173:1 2178:1 2179:1 2184:1 2185:1 2186:1 2187:1 2188:1 2189:1 2191:1 2194:1 \
    2195:1 2196:1 2197:1 2198:1 2199:1 2201:1 2222:1 2223:1 2225:1 2229:1 2230:1 2232:1 2236:1 \
    2238:1 2240:1 2243:1 2245:1 2246:1 2247:1 2248:1 2250:1 2251:1 2252:1 2253:1 2256:1 2260:1 \
    2261:1 2266:1 2267:1 2268:1 2270:1 2271:1 2272:1 2273:1 2276:1 2277:1 2279:1 2280:1 2283:1 \
    2284:1 2286:1 2288:1 2289:1 2295:1 2300:1 2302:1 2306:1 2317:1 2340:1 2342:1 2343:1 2344:1 \
    2349:1 2350:1 2352:1 2354:1 2356:1 2357:1 2358:1 2363:1 2364:1 2365:1 2366:1 2368:1 2369:1 \
    2376:1 2379:1 2380:1 2382:1 2386:1 2387:1 2388:1 2389:1 2390:1 2391:1 2394:1 2395:1 2396:1 \
    2400:1 2401:1 2402:1 2412:1 2417:1 2421:1 2437:1 2439:1 2440:1 2441:1 2442:1 2443:1 2444:1 \
    2446:1 2449:1 2452:1 2455:1 2457:1 2467:1 2468:1 2469:1 2474:1 2488:1 2494:1 2500:1 2502:1 \
    2503:1 2513:1 2522:1 2523:1 2526:1 2535:1 2553:1 2560:1 2561:1 2572:1 2575:1 2576:1 2579:1 \
    2587:1 2588:1 2596:1 2604:1 2611:1 2621:1 2623:1 2649:1 2683:1 2691:1 2696:1 2716:1 2721:1 \
    2742:1 2743:1 2774:1 2791:1 2796:1 2798:1 2810:1 2822:1 2827:1 2835:1 2836:1 2839:1 2865:1 2866:1 \
    2874:1 3024:1 3039:1 3040:1 3041:1";
/// 284 entries.
const ALCHEMIST_G11_REV_8: &str = "\
    0:1 1:1 91:1 92:1 96:1 97:1 310:1 318:1 399:1 415:1 427:1 535:1 675:1 692:1 705:1 706:1 \
    707:1 771:1 876:1 881:1 883:1 925:1 926:1 957:1 968:1 981:1 986:1 997:1 1016:1 1020:1 1022:1 \
    1093:1 1138:1 1234:1 1249:1 1250:1 1257:1 1261:1 1316:1 1328:1 1337:1 1385:1 1398:1 1401:1 \
    1402:1 1403:1 1404:1 1406:1 1407:1 1409:1 1410:1 1412:1 1413:1 1414:1 1438:1 1439:1 1449:1 \
    1468:1 1471:1 1475:1 1500:1 1527:1 1528:1 1552:1 1582:1 1594:1 1624:1 1684:1 1726:1 1728:1 \
    1793:1 1816:1 1819:1 1830:1 1844:1 1847:1 1854:1 1871:1 1893:1 1917:1 1952:1 1953:1 1960:1 \
    1967:1 1981:1 1982:1 1999:1 2009:1 2024:1 2025:1 2028:1 2031:1 2034:1 2078:1 2083:1 2095:1 \
    2102:1 2107:1 2112:1 2119:1 2125:1 2129:1 2132:1 2142:1 2147:1 2148:1 2152:1 2154:1 2157:1 \
    2159:1 2160:1 2161:1 2165:1 2166:1 2172:1 2178:1 2179:1 2184:1 2185:1 2191:1 2196:1 2197:1 \
    2198:1 2199:1 2201:1 2222:1 2223:1 2224:1 2225:1 2229:1 2230:1 2232:1 2236:1 2238:1 2240:1 \
    2243:1 2245:1 2246:1 2247:1 2248:1 2250:1 2251:1 2252:1 2253:1 2256:1 2261:1 2266:1 2267:1 \
    2268:1 2270:1 2271:1 2272:1 2273:1 2276:1 2277:1 2279:1 2280:1 2283:1 2284:1 2286:1 2288:1 \
    2289:1 2295:1 2300:1 2302:1 2303:1 2306:1 2317:1 2340:1 2342:1 2343:1 2344:1 2349:1 2350:1 \
    2352:1 2354:1 2355:1 2356:1 2357:1 2358:1 2363:1 2364:1 2365:1 2366:1 2368:1 2369:1 2370:1 \
    2376:1 2379:1 2380:1 2382:1 2386:1 2387:1 2388:1 2389:1 2390:1 2391:1 2394:1 2395:1 2396:1 \
    2400:1 2401:1 2402:1 2404:1 2412:1 2413:1 2417:1 2421:1 2424:1 2437:1 2439:1 2440:1 2441:1 \
    2442:1 2443:1 2444:1 2446:1 2449:1 2452:1 2455:1 2457:1 2467:1 2468:1 2469:1 2471:1 2474:1 \
    2481:1 2482:1 2487:1 2488:1 2494:1 2498:1 2499:1 2500:1 2502:1 2503:1 2506:1 2507:1 2513:1 \
    2519:1 2520:1 2522:1 2523:1 2526:1 2535:1 2553:1 2560:1 2561:1 2572:1 2575:1 2576:1 2579:1 \
    2587:1 2588:1 2596:1 2604:1 2611:1 2621:1 2623:1 2649:1 2683:1 2691:1 2696:1 2716:1 2721:1 \
    2742:1 2743:1 2774:1 2791:1 2796:1 2798:1 2810:1 2822:1 2827:1 2835:1 2836:1 2839:1 2865:1 2866:1 \
    2874:1 3024:1 3039:1 3040:1 3041:1";
/// 295 entries.
const ALCHEMIST_A770: &str = "\
    0:1 1:1 91:1 92:1 96:1 97:1 310:1 318:1 399:1 415:1 427:1 535:1 675:1 692:1 705:1 706:1 \
    709:1 771:1 876:1 881:1 925:1 926:1 957:1 968:1 981:1 986:1 997:1 1016:1 1020:1 1022:1 \
    1093:1 1138:1 1234:1 1249:1 1250:1 1257:1 1261:1 1316:1 1328:1 1337:1 1385:1 1398:1 1401:1 \
    1402:1 1403:1 1404:1 1406:1 1407:1 1409:1 1410:1 1412:1 1413:1 1414:1 1438:1 1439:1 1449:1 \
    1468:1 1471:1 1475:1 1481:1 1500:1 1527:1 1528:1 1552:1 1582:1 1624:1 1684:1 1726:1 1728:1 \
    1793:1 1816:1 1819:1 1830:1 1844:1 1847:1 1854:1 1871:1 1887:1 1893:1 1910:1 1917:1 1952:1 \
    1953:1 1960:1 1967:1 1981:1 1982:1 1999:1 2009:1 2024:1 2025:1 2028:1 2031:1 2034:1 2078:1 \
    2083:1 2095:1 2102:1 2107:1 2110:1 2112:1 2119:1 2125:1 2129:1 2132:1 2142:1 2147:1 2148:1 \
    2152:1 2154:1 2159:1 2160:1 2161:1 2165:1 2166:1 2172:1 2177:1 2178:1 2179:1 2184:1 2185:1 \
    2191:1 2196:1 2197:1 2198:1 2201:1 2222:1 2223:1 2227:1 2229:1 2238:1 2240:1 2243:1 2245:1 \
    2246:1 2248:1 2250:1 2251:1 2252:1 2256:1 2259:1 2261:1 2266:1 2267:1 2268:1 2270:1 2273:1 \
    2276:1 2277:1 2279:1 2280:1 2283:1 2284:1 2286:1 2288:1 2289:1 2295:1 2300:1 2302:1 2303:1 \
    2306:1 2317:1 2340:1 2341:1 2342:1 2343:1 2344:1 2346:1 2349:1 2350:1 2352:1 2354:1 2355:1 \
    2356:1 2357:1 2358:1 2359:1 2363:1 2364:1 2365:1 2366:1 2368:1 2369:1 2370:1 2376:1 2379:1 \
    2380:1 2381:1 2382:1 2385:1 2386:1 2387:1 2388:1 2389:1 2390:1 2391:1 2394:1 2395:1 2396:1 \
    2399:1 2400:1 2401:1 2402:1 2404:1 2412:1 2413:1 2417:1 2421:1 2423:1 2424:1 2437:1 2440:1 \
    2441:1 2443:1 2444:1 2446:1 2449:1 2451:1 2452:1 2455:1 2457:1 2467:1 2468:1 2469:1 2471:1 \
    2474:1 2476:1 2481:1 2482:1 2487:1 2488:1 2494:1 2498:1 2499:1 2500:1 2502:1 2503:1 2506:1 \
    2507:1 2513:1 2519:1 2520:1 2522:1 2523:1 2524:1 2526:1 2528:1 2535:1 2538:1 2553:1 2560:1 \
    2561:1 2572:1 2575:1 2576:1 2579:1 2586:1 2587:1 2588:1 2589:1 2596:1 2604:1 2611:1 2621:1 \
    2623:1 2629:1 2642:1 2645:1 2649:1 2659:1 2683:1 2691:1 2703:1 2716:1 2721:1 2731:1 2742:1 \
    2743:1 2774:1 2791:1 2796:1 2798:1 2810:1 2822:1 2827:1 2835:1 2836:1 2839:1 2865:1 2866:1 2874:1 \
    3024:1 3039:1 3040:1 3041:1";

fn expected(table: &str) -> BTreeMap<usize, u8> {
    table
        .split_whitespace()
        .map(|pair| {
            let (entry, value) = pair.split_once(':').unwrap();
            (entry.parse().unwrap(), u8::from_str_radix(value, 16).unwrap())
        })
        .collect()
}

fn table_of(record: &[u8]) -> BTreeMap<usize, u8> {
    (0..0x5F4 * 2)
        .filter_map(|entry| Some((entry, features::workaround(record, entry)?)))
        .filter(|&(_, value)| value != 0)
        .collect()
}

/// A card with GMD_ID versions: its product family and device, and its render and media IPs.
fn card(product_family: u32, device_id: u16, render_ip: IpWord, media_ip: Option<IpWord>) -> RecordFacts {
    let base = facts();
    let platform = Platform { product_family, device_id, render_ip, ..base.platform };
    RecordFacts { platform, media_ip, ..base }
}

fn alchemist(device_id: u16, revision: u16) -> RecordFacts {
    let mut facts = card(1270, device_id, IpWord::new(12, 55, 8), None);
    facts.platform.revision = revision;
    facts
}

/// 8086:5690/rev0, its known bits and which are known.
const ALCHEMIST_G10_REV_0_DATA: DataTable = DataTable {
    values: "\
        a5d505000000020130405760a0310000000000001520f0075080c40d30e4008205080400200000000500000001000000 \
        30f7c2ea0950693fc0c51088917780029601000000000000010000002000000000df23ec2e2400000600000005000000 \
        f300193f00380038437cbb9154e31300bd1b5e609fb7c10722ef8ca43b84087803805803640040000cb7defcff0fee3b \
        e400c7329f716fe0ffdf059e5f46046ce317fe3f3004800200000000000000001f800000000000002900000000000000 \
        0100000006000000000000000000000000000000000000000000000000000000050000000000000001000000",
    known: "\
        a5dd05000001f70138575760a0310800000000001d20f0075080cc0d34f4418245a81400200100000500000001000000 \
        30ffe6ea0b79797fc2c51088997780029601000200000000010000002000000000ff33ec3f2710000700000007000000 \
        f301193f0038c03a57fcfbf157e31300bd1b5f60bff7c10722ef8de4bb8408f827905803640040004cb7deffff0fee3b \
        e400c7f69f716feafffff59f5f66046cef17fe3f3004800200000000000000001f800100000000002900000000000000 \
        01000000060000000600000000000000000000000000000000000000000000009d0000000000000001000000",
};

/// 8086:56a0/rev8, its known bits and which are known.
const ARC_A770_DATA: DataTable = DataTable {
    values: "\
        a5d505000000020130404760a0310000000000001520f0075080c40d30e4008205280400200000000500000001000000 \
        30f7c2ea0950793fc2451088917780029601000000000000010000002000000000df23ec3f2700000700000005000000 \
        f300193f00380038437cbb9154e31300bd1b5e609fb7c10722ef8ca43b84087803805803640040000cb7defcff0fee3b \
        e400c7329f716fe0ffdf059e5f46046ce317fe3f3004800200000000000000001f800000000000002800000000000000 \
        01000000060000000000000000000000000000000000000000000000000000009d0000000000000001000000",
    known: "\
        a5dd05000001f70138575760a0310800000000001d20f0075080cc0d34f4418245a81400200100000500000001000000 \
        30ffe6ea0b79797fc2451088997780029601000200000000010000002000000000ff33ec3f2710000700000007000000 \
        f301193f0038c03a57fcfbf157e31300bd1b5f60bff7c10722ef8de4bb8408f827905803640040004cb7deffff0fee3b \
        e400c7f69f716feafffff59f5f66046cef17fe3f3004800200000000000000001f800100000000002900000000000000 \
        01000000060000000600000000000000000000000000000000000000000000009d0000000000000001000000",
};

/// 8086:7d55/rev0, its known bits and which are known.
const METEOR_LAKE_7D55_DATA: DataTable = DataTable {
    values: "\
        34d50500000002412011cf60a0710000000000001d20800f5080ec1d37a4458aa4e8062a200000000100000001000000 \
        30f7c2ea0950419bc005128891378006900a002000000000010000002000000000df23acdf2300000500000001000000 \
        f30119fb073cd23a517cb9f17fe31300bd1bde608fb7c19f36ef8da43b84027827a66807a00040000c37c0bcff0fee3b \
        e400c7323f716fe0ffdf059e5f46042ce317febf3000400200000000000000001f800000000000002900000000000000 \
        0100000000000000000000000000000000000000000000000000000000000000e30300000000000000000000",
    known: "\
        35dd05000001f7413011df60a0710000000000001d20800f5080ec1d37f4458ae4e816aa200100000100000001000000 \
        30ffe6ea0b7951dbc205128891378006900a002200000000010000002000000000ff33acff2310000500000003000000 \
        f30119fb073cd23a57fcf9f17fe31300bd1bdf60bff7c19f36ef8de43b8402f827b67807a00040004c37c0bfff0fee3b \
        e400c7f63f716feafffff5bf5f66042cef17febf3000400200000000000000001f800100000000002900000000000000 \
        0100000000000000060000000000000000000000000000000000000000000000e30300000000000000000000",
};

/// 8086:7d51, its known bits and which are known.
const ARROW_LAKE_H_7D51_DATA: DataTable = DataTable {
    values: "\
        34d50500000002412011cf60a0710000000000001d20801f5080ec1d37a4418aa4e8062a200000000100000001000000 \
        30f7c2ea0950519bc005128891378006900a002000000000010000002000000000df23acdf7300000100000001000000 \
        f30119fb072eca3a517cb9f17fe31700bd1b5e608fb7c19f36ef8da43b8402f827a66807a80840000c37c0bcff0fee3b \
        e400c7323f716fe0ffdf059e5f46042ce317febf3000400600000000000000001f800000000000002900000000000000 \
        0100000000000000000000000000000000000000000000000000000000000000e30300000000000000000000",
    known: "\
        35dd05000001f7413011df60a0710000000000001d20801f5080ec1d37f4418aa4e816aa200100000100000001000000 \
        30ffe6ea0b7951dbc005128891378006900a002200000000010000002000000000ff33acff7310000500000003000000 \
        f30119fb072eca3a57fcf9f17fe31700bd1b5f60aff7c19f36ef8de43b8402f827b67807a8fe41004c37c0bfff0fee3b \
        e400c7f63f716feafffff5bf5f66042cef17febf3000400600000000000000001f800100000000002900000000000000 \
        0100000000000000060000000000000000000000000000000000000000000000e30300000000000000000000",
};

/// 8086:64a0, its known bits and which are known.
const LUNAR_LAKE_64A0_DATA: DataTable = DataTable {
    values: "\
        34d50500000002012031efe0ae774000000000001d20c0075080ec9d3dac7e8ae6e80426600000000100000001000000 \
        30f7daea0950719bc705138891178066d10a003001000000010000002000000000df23c01f3304040800000001000000 \
        f323191b2724ea3a517cb9f147e31700bd1bdee08fb1c11f72eb8da43b4c02f8e71f29eea10840000c37c0bcff0fee3b \
        ec00c7321f716fe0ffdf059ebf4604ace1b7ff3f3060510600000000000000001f800000000000002900000000000000 \
        0100000000000000000000000000000000000000000000000000000000000000e30300000000000000000000",
    known: "\
        b5dd05000001f7013871ffe0ae774800000000001d20d0075080ec9d3ffc7f8ae6e81626600100000100000001000000 \
        30fffeea1b7971dbc707138891178066d10a003201000000010000002000000000ff33e07f3314040900000003000000 \
        f32319fb2724ea3a57fcf9f14fe31700bd1bdfe0aff1c19f76ef8de43b4c02f8e71f39eea1fe41004cb7debfff0fee3b \
        fc00c7f61f716feafffff5bfbf6604acedb7ff3f3060510600000000000000001f800100000000002900000000000000 \
        0100000000000000060000000000000000000000000000000000000000000000e30300000000000000000000",
};

/// 8086:b080, its known bits and which are known.
const PANTHER_LAKE_B080_DATA: DataTable = DataTable {
    values: "\
        34d50500000002012031efe0ae774000000000001d20c01f50806c9d33ac7e8ae6e80626601100000100000001000000 \
        30f7daea0950711bc7051388911f8066d10a003001000000010000002000000000df23c01f1304041800000001000000 \
        f327191ba725ea3a517cb9f147e30f00bd1bdee08fb1c19f72eb8da43b4c02f8e71f21eea90850000c3fc0bcff0feefb \
        ec00c7321f716fe0ffdf059ebf4004ace1b7ff3ff060514e00000000000000001f800000000000002900000000000000 \
        0100000000000000000000000000000000000000000000000000000000000000e30200000000000000000000",
    known: "\
        b5dd05000001f7013871ffe0ae774880000000001d20d01f50806c9d33fc7f8ae6e81626601100000100000001000000 \
        30fffeea1b79715bc7071388911f8066d10a00b201000000010000002000000000ff33e07f13140c1900000003000000 \
        f32719fba725ea3a57fcf9f14fe30f00bd1bdfe0aff1c19f76ef8de43b4c12f8e79f35eea9fe51004cbfdebfff0feefb \
        fc00c7f61f716feafffff5bfbf6404acedb7ff3ff060514e00000000000000001f800100000000002900000000000000 \
        0100000000000000060000000000000000000000000000000000000000000000e30200000000000000000000",
};

/// 8086:fd80, its known bits and which are known.
const WILDCAT_LAKE_FD80_DATA: DataTable = DataTable {
    values: "\
        34d505000000c2002031efe0ae774000000000001d20c00750806c9d33ac668ac6a80626611100000100000001000000 \
        30f7daea0950711bc7051388911f8066d10e003001000000010000002000000000df23c01d1304001800000001000000 \
        f327191ba725ea3a517cb9f147e30f00bd1bde608fb1c19f72eb8da43b4c02e0e71f21eea90850000c3fc0bcff0feefb \
        e400c7321f716fe0ffdf059ebe40042ce1b7ff3ff060510600000000000000001f800000000000002900000000000000 \
        0100000000000000000000000000000000000000000000000000000000000000e30200000000000000000000",
    known: "\
        b5dd05000001f7013871ffe0ae774880000000001d20d00750806c9d33fc678ac6e81626611100000100000001000000 \
        30fffeea1b79715bc7071388911f8066d10e003201000000010000002000000000ff33e07f1314081900000003000000 \
        f32719fba725ea3a57fcf9f14fe30f00bd1bdf60aff1c19f76ef8de43b4c02f8e79f35eea9fe51004cbfdebfff0feefb \
        fc00c7f61f716feafffff5bfbf64042cedb7ff3ff060510600000000000000001f800100000000002900000000000000 \
        0100000000000000060000000000000000000000000000000000000000000000e30200000000000000000000",
};

/// A card's feature table as Intel's kernel driver gives it: the values of its known bits, and
/// which bits are known, in hex, the table's first byte first.
struct DataTable {
    values: &'static str,
    known: &'static str,
}
