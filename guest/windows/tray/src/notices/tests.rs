use super::*;
use crate::facts::Adapter;

fn display(state: DeviceState) -> Adapter {
    Adapter {
        name: "RDPUDD Chained DD".into(),
        manufacturer: None,
        instance_id: None,
        driver_version: None,
        guesthouse: true,
        state,
    }
}

fn fine() -> Facts {
    Facts {
        service: Some(ServiceState::Running),
        controller: Some(true),
        tools: Some(Tools::Installed { version: Some("0.19.2".into()), folder: None, updated: None }),
        adapters: Some(vec![display(DeviceState::Working)]),
        restart_pending: Some(false),
        ..Facts::default()
    }
}

#[test]
fn nothing_is_said_while_all_is_well() {
    let mut watch = Watch::default();
    for now in (0..600).step_by(10) {
        assert!(watch.look(&fine(), now).is_empty());
    }
}

#[test]
fn a_connection_lost_for_two_minutes_is_said_once() {
    let mut watch = Watch::default();
    watch.look(&fine(), 0);
    let stopped = Facts { service: Some(ServiceState::Stopped), ..fine() };
    assert!(watch.look(&stopped, 10).is_empty());
    assert!(watch.look(&stopped, 10 + LOST_AFTER_SECONDS - 1).is_empty());
    assert_eq!(watch.look(&stopped, 10 + LOST_AFTER_SECONDS), [Notice::ConnectionLost]);
    assert!(watch.look(&stopped, 1000).is_empty());

    // Back, then gone again: said again.
    assert!(watch.look(&fine(), 1010).is_empty());
    let gone = Facts { controller: Some(false), ..fine() };
    assert!(watch.look(&gone, 1020).is_empty());
    assert_eq!(watch.look(&gone, 1020 + LOST_AFTER_SECONDS), [Notice::ConnectionLost]);
}

#[test]
fn a_short_outage_says_nothing() {
    let mut watch = Watch::default();
    watch.look(&fine(), 0);
    let stopped = Facts { service: Some(ServiceState::Stopping), ..fine() };
    assert!(watch.look(&stopped, 10).is_empty());
    assert!(watch.look(&fine(), 60).is_empty());
    assert!(watch.look(&stopped, 100).is_empty());
    assert!(watch.look(&stopped, 200).is_empty());
}

#[test]
fn windows_outside_guesthouse_never_hears_of_a_lost_connection() {
    let mut watch = Watch::default();
    let outside = Facts { service: Some(ServiceState::Missing), controller: Some(false), ..fine() };
    for now in (0..1000).step_by(10) {
        assert!(watch.look(&outside, now).is_empty());
    }
}

#[test]
fn an_unknown_service_neither_loses_nor_finds_the_connection() {
    let mut watch = Watch::default();
    watch.look(&fine(), 0);
    let unknown = Facts { service: None, ..fine() };
    assert!(watch.look(&unknown, 500).is_empty());
}

#[test]
fn a_stopped_display_driver_is_said_once_per_change() {
    let mut watch = Watch::default();
    let broken = Facts { adapters: Some(vec![display(DeviceState::Problem(43))]), ..fine() };
    assert_eq!(watch.look(&broken, 0), [Notice::DisplayDriver { needs_restart: false }]);
    assert!(watch.look(&broken, 10).is_empty());
    assert!(watch.look(&fine(), 20).is_empty());
    let restart = Facts { adapters: Some(vec![display(DeviceState::NeedsRestart)]), ..fine() };
    assert_eq!(watch.look(&restart, 30), [Notice::DisplayDriver { needs_restart: true }]);
}

#[test]
fn an_update_that_needs_a_restart_is_said_once_and_alone() {
    let mut watch = Watch::default();
    watch.look(&fine(), 0);
    let new = Tools::Installed { version: Some("0.20.0".into()), folder: None, updated: None };
    // Installed, no restart needed (yet): nothing.
    let updated = Facts { tools: Some(new.clone()), ..fine() };
    assert!(watch.look(&updated, 10).is_empty());
    // Then the driver waits for a restart: the update's notice says it, not the driver's.
    let waiting = Facts {
        tools: Some(new),
        adapters: Some(vec![display(DeviceState::NeedsRestart)]),
        restart_pending: Some(true),
        ..fine()
    };
    assert_eq!(watch.look(&waiting, 20), [Notice::ToolsUpdated { version: "0.20.0".into() }]);
    assert!(watch.look(&waiting, 30).is_empty());
}

#[test]
fn tools_found_waiting_at_start_are_no_update_of_this_run() {
    let mut watch = Watch::default();
    let waiting = Facts { restart_pending: Some(true), ..fine() };
    assert!(watch.look(&waiting, 0).is_empty());
}

#[test]
fn each_notice_has_words() {
    for notice in [
        Notice::ConnectionLost,
        Notice::DisplayDriver { needs_restart: true },
        Notice::DisplayDriver { needs_restart: false },
        Notice::ToolsUpdated { version: "0.20.0".into() },
    ] {
        assert!(!notice.title().is_empty() && !notice.text().is_empty());
    }
    assert!(Notice::ToolsUpdated { version: "1".into() }.is_warning());
    assert!(!Notice::ConnectionLost.is_warning());
}
