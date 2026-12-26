//! `guesthouse-vm pause` and `continue`: the words, the switch that hides them, and what each says
//! of a machine that is not where it would act. The tasks themselves are `actions::pause`'s tests.

use super::*;
use crate::gpu_maker::GpuMaker;

fn failed(said: (String, std::result::Result<(), Problem>)) -> String {
    match said.1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{other:?}"),
    }
}

#[test]
fn pause_and_continue_take_a_machine_and_nothing_else() {
    assert!(usage_of("pause").contains("pause needs a machine."));
    assert!(usage_of("pause a b").contains("pause takes only a machine."));
    assert!(usage_of("continue").contains("continue needs a machine."));
    assert!(usage_of("continue a --no-wait").contains("continue has no option --no-wait."));
}

#[test]
fn headless_reconciles_a_machine_continued_from_outside() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.monitor = std::sync::Arc::new(crate::monitor::stand_in::RecordingMonitor::answering(Some(
        serde_json::json!({"return": {"status": "running"}}),
    )));
    let lab = make(&context, "lab", "Lab", Kind::Plain);
    context.make_run_folder(None).unwrap();
    running(&context, &lab, 40);
    crate::pause::write_note(&context, &lab).unwrap();
    let (out, res) = said(&context, "status lab");
    assert!(res.is_ok());
    assert!(out.contains("State: Running\n"), "{out}");
    assert!(!crate::pause::on_purpose(&context, &lab, None));
}

#[test]
fn only_a_running_machine_is_paused_and_only_a_paused_one_continued() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let lab = make(&context, "lab", "Lab", Kind::Plain);
    assert_eq!(failed(said(&context, "pause lab")), "Lab is off. Only a running machine can be paused.");
    assert_eq!(failed(said(&context, "continue lab")), "Lab is off, not paused.");
    context.make_run_folder(None).unwrap();
    running(&context, &lab, 40);
    assert_eq!(said(&context, "continue lab"), ("Lab is already running.\n".to_owned(), Ok(())));
    crate::pause::write_note(&context, &lab).unwrap();
    assert_eq!(said(&context, "pause lab"), ("Lab is already paused.\n".to_owned(), Ok(())));
    assert!(said(&context, "status lab").0.contains("State: Paused\n"));
    assert_eq!(said(&context, "list").0, "Lab  lab  plain  Paused\n");
    let json: serde_json::Value = serde_json::from_str(&said(&context, "list --json").0).unwrap();
    assert_eq!((&json[0]["running"], &json[0]["paused"]), (&false.into(), &true.into()));
}

#[test]
fn what_needs_the_guest_of_a_paused_machine_says_so() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let lab = make(&context, "lab", "Lab", Kind::Windows);
    context.make_run_folder(None).unwrap();
    running(&context, &lab, 40);
    crate::pause::write_note(&context, &lab).unwrap();
    assert_eq!(failed(said(&context, "start lab")), "Lab is paused. continue lets it go on.");
    for command in ["idle lab", "windows lab"] {
        assert_eq!(failed(said(&context, command)), crate::pause::PAUSED, "{command}");
    }
}

#[test]
fn the_help_names_pause_and_what_pauses_a_machine_by_itself() {
    let help = said(&scratch_context(&Scratch::new()), "help").0;
    for word in [
        "  pause MACHINE ",
        "  continue MACHINE ",
        "on-close",
        "pause-on-sleep",
        "idle-action",
        "idle-minutes",
    ] {
        assert!(help.contains(word), "{word}");
    }
}

#[test]
fn what_pauses_a_machine_by_itself_is_refused_where_it_would_do_nothing() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "lab", "Lab", Kind::Plain);
    for (id, maker) in [("red", GpuMaker::Amd), ("blue", GpuMaker::Intel)] {
        let mut machine = make(&context, id, id, Kind::Windows);
        machine.use_windows_card(maker, "0000:03:00.0");
        machine.save(&context).unwrap();
    }

    let untried = "Pause has not been tested on Intel cards yet.";
    for setting in ["on-close pause", "pause-on-sleep on", "idle-action pause"] {
        assert_eq!(said(&context, &format!("set red {setting}")).1, Ok(()), "{setting}");
        assert_eq!(failed(said(&context, &format!("set blue {setting}"))), untried, "{setting}");
    }
    for setting in ["on-close shutdown", "idle-action shutdown", "pause-on-sleep off", "idle-action off"] {
        assert_eq!(said(&context, &format!("set blue {setting}")).1, Ok(()), "{setting}");
    }
    for action in ["pause", "shutdown"] {
        assert_eq!(
            failed(said(&context, &format!("set lab idle-action {action}"))),
            "idle-action is only for a Windows machine, as no other guest says when it was last used."
        );
    }
    for setting in ["on-close pause", "pause-on-sleep on", "idle-action off"] {
        assert_eq!(said(&context, &format!("set lab {setting}")).1, Ok(()), "{setting}");
    }
}

/// A pretend task program that writes down what it was asked and leaves this record behind.
fn task_ending_with(scratch: &Scratch, context: &Context, record: &TaskRecord) -> std::path::PathBuf {
    let asked = scratch.path("asked");
    let ended = scratch.write("record.json", serde_json::to_string(record).unwrap());
    let record = crate::tasks::task_path(context, None);
    // Whoever launched it writes a record too, and holds the launch until then.
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\nflock '{}' cat '{}' > '{}.end' && mv '{}.end' '{}'\n",
        asked.display(),
        context.paths.runtime.display(),
        ended.display(),
        record.display(),
        record.display(),
        record.display()
    );
    scratch.program("program/guesthouse-task", &script);
    asked
}

#[test]
fn a_pause_by_hand_takes_over_one_of_the_pcs_sleep() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let lab = make(&context, "lab", "Lab", Kind::Plain);
    context.make_run_folder(None).unwrap();
    running(&context, &lab, 40);
    let done = TaskRecord { action: "pause".into(), machine: "lab".into(), ..TaskRecord::default() };
    let asked = task_ending_with(&scratch, &context, &done);
    crate::pause::write_sleep_note(&context, &lab).unwrap();
    assert_eq!(said(&context, "pause lab").1, Ok(()));
    assert_eq!(fs::read_to_string(&asked).unwrap(), "pause lab\n", "the task makes it the user's");
    crate::pause::write_note(&context, &lab).unwrap();
    assert_eq!(said(&context, "pause lab"), ("Lab is already paused.\n".to_owned(), Ok(())));
    assert_eq!(fs::read_to_string(asked).unwrap(), "pause lab\n", "that needs no task");
}

#[test]
fn a_pause_that_failed_is_a_failure_even_if_the_machine_stays_held() {
    for failed in [true, false] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let lab = make(&context, "lab", "Lab", Kind::Plain);
        context.make_run_folder(None).unwrap();
        running(&context, &lab, 40);
        let ended = TaskRecord {
            action: "pause".into(),
            machine: "lab".into(),
            error: "It is held.".into(),
            failed,
            ..TaskRecord::default()
        };
        task_ending_with(&scratch, &context, &ended);
        crate::pause::write_sleep_note(&context, &lab).unwrap();
        let (out, result) = said(&context, "pause lab");
        if failed {
            assert_eq!(result, Err(Problem::Failed(Failure::new("It is held."))));
        } else {
            assert_eq!(result, Ok(()));
            assert!(out.starts_with("Note: It is held.\nLab is paused."), "{out}");
        }
    }
}
