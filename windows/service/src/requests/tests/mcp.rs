//! Per-machine MCP consent (`allow_mcp`) and headless `McpScreen` pipe handoff tests.

use super::*;

#[test]
fn set_allow_mcp_persists_and_gates_mcp_screen() {
    let setup = linux_setup("mcp-gate", &[]);
    let service = &setup.service;
    ask(service, Request::Create { machine: new_machine(&setup, "ubuntu") });

    let Answer::Status { machines, .. } = &ask(service, Request::Status)[0] else { panic!("status") };
    assert!(!machines[0].allow_mcp);

    // Refused while allow_mcp is off.
    assert!(matches!(
        ask(service, Request::McpScreen { name: "ubuntu".into() }).as_slice(),
        [Answer::Refused { .. }]
    ));

    // Toggle allow_mcp on -> persists across service reload.
    assert_eq!(ask(service, Request::SetAllowMcp { name: "ubuntu".into(), on: true }), [Answer::Ok]);
    let store = service.machines().store.clone();
    let reloaded = Service::new(store, Pretend::default());
    let Answer::Status { machines, .. } = &ask(&reloaded, Request::Status)[0] else { panic!("status") };
    assert!(machines[0].allow_mcp);

    // Still stopped -> refused.
    assert!(matches!(
        ask(&reloaded, Request::McpScreen { name: "ubuntu".into() }).as_slice(),
        [Answer::Refused { .. }]
    ));

    // Running + allowed -> returns pipe name.
    ask(&reloaded, Request::Start { name: "ubuntu".into() });
    wait_for(&reloaded, "ubuntu", State::Running);
    assert_eq!(
        ask(&reloaded, Request::McpScreen { name: "ubuntu".into() }),
        [Answer::McpScreen { pipe: r"\\.\pipe\guesthouse-mcp-guesthouse-ubuntu".into() }]
    );
    ask(&reloaded, Request::Stop { name: "ubuntu".into() });
    wait_for(&reloaded, "ubuntu", State::Off);

    // Turning off again removes persistence.
    assert_eq!(ask(&reloaded, Request::SetAllowMcp { name: "ubuntu".into(), on: false }), [Answer::Ok]);
    let Answer::Status { machines, .. } = &ask(&reloaded, Request::Status)[0] else { panic!("status") };
    assert!(!machines[0].allow_mcp);
}
