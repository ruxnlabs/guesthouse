use super::*;
use crate::facts::{Adapter, Helpers, Share};

fn display(state: DeviceState) -> Adapter {
    Adapter {
        name: "RDPUDD Chained DD".into(),
        manufacturer: Some("Guesthouse".into()),
        instance_id: None,
        driver_version: None,
        guesthouse: true,
        state,
    }
}

/// A guest where everything is right.
fn fine() -> Facts {
    Facts {
        service: Some(ServiceState::Running),
        controller: Some(true),
        session_helper: Some(true),
        tools: Some(Tools::Installed { version: Some("0.19.2".into()), folder: None, updated: None }),
        adapters: Some(vec![display(DeviceState::Working)]),
        shares: Some(vec![Share { drive: "Z:".into(), remote: String::new() }]),
        helpers: Some(Helpers {
            clipboard: true,
            files: true,
            window_size: true,
            app_windows: true,
            idle_input: true,
        }),
        restart_pending: Some(false),
        ..Facts::default()
    }
}

fn headline_of(facts: &Facts) -> (String, Tone) {
    let label = headline(facts);
    (label.text, label.tone)
}

#[test]
fn a_fine_guest_says_the_host_can_reach_it_and_nothing_else() {
    assert_eq!(headline_of(&fine()), ("Host can reach this guest".into(), Tone::Good));
    assert!(problems(&fine()).is_empty());
}

#[test]
fn windows_outside_guesthouse_says_so_and_where_to_start_it() {
    let outside = Facts { controller: Some(false), service: Some(ServiceState::Missing), ..fine() };
    assert_eq!(headline_of(&outside), ("This Windows isn't running under Guesthouse".into(), Tone::Bad));
    let advice = advice(&outside, Row::Controller).unwrap();
    assert!(advice.reason.contains("outside a Guesthouse VM"));
    assert_eq!(advice.fix, "Start it from Guesthouse on the host.");
    assert_eq!(advice, super::advice(&outside, Row::Service).unwrap());

    // A stopped agent counts too: there is nothing of Guesthouse's here that runs.
    let stopped = Facts { controller: Some(false), service: Some(ServiceState::Stopped), ..fine() };
    assert_eq!(headline(&stopped).text, "This Windows isn't running under Guesthouse");
}

#[test]
fn a_missing_service_asks_for_tools_from_the_host() {
    let missing = Facts { service: Some(ServiceState::Missing), ..fine() };
    assert_eq!(headline_of(&missing), ("Guesthouse Tools aren't installed".into(), Tone::Bad));
    assert!(advice(&missing, Row::Service).unwrap().fix.contains("Guesthouse on the host"));
}

#[test]
fn a_lost_controller_with_a_running_agent_is_a_lost_connection() {
    let lost = Facts { controller: Some(false), ..fine() };
    assert_eq!(headline_of(&lost), ("The connection to the host is gone".into(), Tone::Bad));
    let advice = advice(&lost, Row::Controller).unwrap();
    assert!(advice.fix.contains("on the host"), "{advice:?}");
    assert_eq!(super::advice(&lost, Row::Service), None);
}

#[test]
fn a_stopped_service_is_restarted_here() {
    for state in [ServiceState::Stopped, ServiceState::Paused] {
        let stopped = Facts { service: Some(state), ..fine() };
        assert_eq!(headline_of(&stopped), ("The Guesthouse service isn't running".into(), Tone::Bad));
        assert!(advice(&stopped, Row::Service).unwrap().fix.contains("button below"));
    }
    let starting = Facts { service: Some(ServiceState::Starting), ..fine() };
    assert_eq!(headline(&starting).tone, Tone::Warning);
    assert!(advice(&starting, Row::Service).is_some());
}

#[test]
fn no_session_helper_means_no_desktop() {
    let facts = Facts { session_helper: Some(false), ..fine() };
    assert_eq!(headline_of(&facts), ("The host can't reach this desktop".into(), Tone::Warning));
    assert!(advice(&facts, Row::SessionHelper).unwrap().fix.starts_with("Sign out and in again"));
}

#[test]
fn the_display_driver_says_why_and_what_to_do() {
    let restart = Facts { adapters: Some(vec![display(DeviceState::NeedsRestart)]), ..fine() };
    assert_eq!(headline(&restart).text, "Restart Windows to start Guesthouse's display");
    assert_eq!(advice(&restart, Row::DisplayDriver).unwrap().fix, "Restart Windows.");

    let broken = Facts { adapters: Some(vec![display(DeviceState::Problem(43))]), ..fine() };
    assert_eq!(headline_of(&broken), ("Guesthouse's display isn't working".into(), Tone::Bad));
    let advice = super::advice(&broken, Row::DisplayDriver).unwrap();
    assert!(advice.reason.contains("code 43"));
    assert!(advice.fix.contains("install Guesthouse Tools again from Guesthouse on the host"), "{advice:?}");

    let disabled = Facts { adapters: Some(vec![display(DeviceState::Disabled)]), ..fine() };
    assert!(super::advice(&disabled, Row::DisplayDriver).unwrap().fix.contains("Device Manager"));

    // Not installed is worth a word on its row, not the headline.
    let none = Facts { adapters: Some(vec![]), ..fine() };
    assert_eq!(headline(&none).tone, Tone::Good);
    assert!(super::advice(&none, Row::DisplayDriver).unwrap().fix.contains("on the host"));
}

#[test]
fn an_update_waiting_for_a_restart_says_restart() {
    let facts = Facts { restart_pending: Some(true), ..fine() };
    assert_eq!(
        headline_of(&facts),
        ("Restart Windows to finish updating Guesthouse Tools".into(), Tone::Warning)
    );
    assert_eq!(row_label(&facts, Row::Tools).text, "Restart to finish");
    assert_eq!(advice(&facts, Row::Tools).unwrap().fix, "Restart Windows.");
}

#[test]
fn sharing_rows_point_at_the_host() {
    let facts = Facts {
        shares: Some(vec![]),
        helpers: Some(Helpers {
            clipboard: false,
            files: true,
            window_size: true,
            app_windows: false,
            idle_input: true,
        }),
        ..fine()
    };
    // Neither is the guest's connection: the headline stays good.
    assert_eq!(headline(&facts).tone, Tone::Good);
    // Only the share is amber; a helper that is off is grey, and says the host's own setting.
    let rows: Vec<Row> = problems(&facts).into_iter().map(|(row, _, _)| row).collect();
    assert_eq!(rows, [Row::Share]);
    let noted: Vec<Row> = notes(&facts).into_iter().map(|(row, _, _)| row).collect();
    assert_eq!(noted, [Row::Share, Row::Clipboard, Row::AppWindows]);
    assert_eq!(row_label(&facts, Row::Clipboard), Label { text: "Off".into(), tone: Tone::Off });
    let clipboard = advice(&facts, Row::Clipboard).unwrap();
    assert!(clipboard.fix.contains("Network › Sharing › Clipboard"), "{clipboard:?}");
    assert_eq!(clipboard.fixer(), Fixer::OnTheHost);
    assert_eq!(advice(&facts, Row::Share).unwrap().fixer(), Fixer::OnTheHost);
    assert_eq!(advice(&facts, Row::AppWindows).unwrap().fixer(), Fixer::Nobody);
    let stopped = Facts { service: Some(ServiceState::Stopped), ..fine() };
    assert_eq!(advice(&stopped, Row::Service).unwrap().fixer(), Fixer::Here);
}

#[test]
fn what_isnt_known_gets_no_advice_and_an_unknown_headline() {
    let facts = Facts::default();
    assert_eq!(headline(&facts).tone, Tone::Unknown);
    assert!(problems(&facts).is_empty());
}

#[test]
fn every_problem_row_is_red_or_amber() {
    let facts = Facts {
        service: Some(ServiceState::Stopped),
        session_helper: Some(false),
        tools: Some(Tools::Missing),
        adapters: Some(vec![display(DeviceState::Problem(10))]),
        shares: Some(vec![]),
        helpers: Some(Helpers::default()),
        ..fine()
    };
    let found = problems(&facts);
    assert_eq!(found.len(), 5);
    assert_eq!(notes(&facts).len(), 9);
    for (row, label, _) in found {
        assert!(matches!(label.tone, Tone::Bad | Tone::Warning), "{row:?} {label:?}");
    }
}

#[test]
fn fixers_have_words() {
    assert_eq!(
        [Fixer::Here, Fixer::OnTheHost, Fixer::Nobody].map(Fixer::text),
        ["Fix here", "Fix on the host", "Nothing to fix"]
    );
}
