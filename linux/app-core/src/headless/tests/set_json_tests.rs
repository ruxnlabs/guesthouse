//! `--json` of a machine's settings.

use super::*;
use crate::machine::load;
use crate::vmm_backend::VmmBackend;

fn answer(context: &Context, command: &str) -> Value {
    let (out, err, result) = said_io(context, command);
    assert_eq!(result, Ok(()), "{command:?} said {out:?} and {err:?}");
    assert_eq!(out.lines().count(), 1, "{out:?}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn a_setting_that_is_more_than_its_word_has_the_rest_in_fields() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Work", Kind::Plain);

    let set = answer(&context, "set work profile light --json");
    let saved = load(&context, "work").unwrap();
    assert_eq!(set["value"], "light");
    assert_eq!((&set["cores"], &set["ram_gib"]), (&json!(saved.cores), &json!(saved.ram_gib)));
    assert!(!set["detail"].as_str().unwrap().is_empty() && set["note"].is_null());
    assert_eq!(answer(&context, "set work network none --json")["value"], "none");
    assert_eq!(said(&context, "set work network none").0, "network is now None.\n");
}

#[test]
fn a_change_of_backend_that_is_refused_answers_in_json() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { vmm_backend: VmmBackend::Native, ..make(&context, "work", "Work", Kind::Plain) };
    machine.save(&context).unwrap();
    running(&context, &machine, 40);
    let (out, _, result) = said_io(&context, "set work backend qemu --json");
    assert!(matches!(result, Err(Problem::Failed(_))));
    let refused: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(refused["error"], "failed");
    assert!(refused["message"].as_str().unwrap().contains("must be off"), "{refused}");
}
