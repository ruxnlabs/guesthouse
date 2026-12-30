// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[test]
fn a_tpm_state_goes_with_the_built_in_tpm_and_is_made_by_a_command_of_its_own() {
    // Every host's VMM takes these two, and the Mac's asks for them first.
    let firmware = ["--code", "/fw/code.fd", "--vars", "/vm/vars.fd"];
    let parse = |args: &[&str]| MachineConfig::parse_args([&firmware, args].concat());
    let with = ["--tpm-builtin", "1", "--tpm-state", "tpm.state"];
    if cfg!(windows) {
        let Ok(CliParseOutcome::Run(cfg)) = parse(&with) else { panic!("refused") };
        assert_eq!(cfg.tpm_state, Some(PathBuf::from("tpm.state")));
    } else {
        assert!(parse(&with).unwrap_err().contains("only there on Windows"));
    }
    for without in [&["--tpm-state", "tpm.state"][..], &["--tpm-builtin", "0", "--tpm-state", "tpm.state"]] {
        assert!(parse(without).unwrap_err().contains("needs --tpm-builtin 1"));
    }
    let Ok(CliParseOutcome::Run(cfg)) = parse(&["--tpm-builtin", "1"]) else { panic!("refused") };
    assert_eq!(cfg.tpm_state, None);
    let made = MachineConfig::parse_args(["--new-tpm-state", "tpm.state"]).unwrap();
    assert!(matches!(made, CliParseOutcome::NewTpmState(path) if path == Path::new("tpm.state")));
}

#[test]
fn the_full_tpm_is_a_program_with_a_state_and_no_other_tpm_beside_it() {
    let firmware = ["--code", "/fw/code.fd", "--vars", "/vm/vars.fd"];
    let parse = |args: &[&str]| MachineConfig::parse_args([&firmware, args].concat());
    let full = ["--tpm-program", "tpm.exe", "--tpm-state", "tpm.state"];
    if cfg!(windows) {
        let Ok(CliParseOutcome::Run(cfg)) = parse(&full) else { panic!("refused") };
        assert_eq!(cfg.tpm_program, Some(PathBuf::from("tpm.exe")));
        assert!(cfg.tpm_enabled() && !cfg.tpm_builtin);
    } else {
        assert!(parse(&full).unwrap_err().contains("only there on Windows"));
    }
    assert!(parse(&full[..2]).unwrap_err().contains("--new-full-tpm-state"));
    for other in [["--tpm-builtin", "1"], ["--tpm-socket", "/tmp/tpm.sock"]] {
        let both = [&full[..], &other].concat();
        assert!(parse(&both).unwrap_err().contains("a TPM of its own"));
    }
    let contained = [&full[..], &["--require-sandbox", "1"]].concat();
    assert!(parse(&contained).unwrap_err().contains("can start no other program"));
    // One that runs already goes with a container, and with nothing else that says which TPM it is.
    let handed = ["--tpm-handles", "requests=4", "--require-sandbox", "1"];
    if cfg!(windows) {
        let Ok(CliParseOutcome::Run(cfg)) = parse(&handed) else { panic!("refused") };
        assert_eq!(cfg.tpm_handles.as_deref(), Some("requests=4"));
        assert!(cfg.tpm_enabled() && cfg.tpm_state.is_none());
        for other in [&full[..], &full[2..], &["--tpm-builtin", "1"], &["--tpm-socket", "/tmp/tpm.sock"]] {
            let both = [&handed[..2], other].concat();
            assert!(parse(&both).unwrap_err().contains("--tpm-handles conflicts with --tpm-"));
        }
    } else {
        assert!(parse(&handed).unwrap_err().contains("only taken on Windows"));
    }
    let made = MachineConfig::parse_args(["--new-full-tpm-state", "tpm.state"]).unwrap();
    assert!(matches!(made, CliParseOutcome::NewFullTpmState(path) if path == Path::new("tpm.state")));
}

#[test]
fn cli_parser_validates_ipa_bits_override_and_ram_ceiling() {
    let base = ["--code", "/fw/code.fd", "--vars", "/fw/vars.fd"];
    let CliParseOutcome::Run(c36) =
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "36"])).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(c36.ipa_bits, Some(36));

    let CliParseOutcome::Run(c40) =
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "40"])).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(c40.ipa_bits, Some(40));

    assert!(
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "32"]))
            .unwrap_err()
            .contains("must be 36 or 40")
    );
    assert!(
        MachineConfig::parse_args(base.into_iter().chain(["--ipa-bits", "36", "--memory-mb", "60000"]))
            .unwrap_err()
            .contains("36-bit IPA RAM ceiling")
    );
}

#[test]
fn a_net_helper_that_runs_already_was_told_what_the_guest_may_reach() {
    let parse = |more: &[&str]| {
        let args = ["--net-helper-handles", "section=4"];
        MachineConfig::parse_args(super::WITH_FIRMWARE.iter().chain(&args).chain(more).copied())
    };
    if !cfg!(windows) {
        assert!(parse(&[]).err().unwrap().contains("only taken on Windows"));
        return;
    }
    let CliParseOutcome::Run(cfg) = parse(&[]).unwrap() else { panic!("expected Run") };
    assert_eq!(cfg.net_helper_handles.as_deref(), Some("section=4"));
    for told in
        [["--hostfwd", "tcp:0:22"], ["--net-restrict", "1"], ["--net-host-loopback", "1"], ["--no-net", "1"]]
    {
        let refused = parse(&told).err().unwrap();
        let why = format!("--net-helper-handles conflicts with {}", told[0]);
        assert!(refused.contains(&why), "{refused}");
    }
}

#[test]
fn memory_for_pictures_is_a_handle_s_number_beside_the_pipe_that_tells_of_them() {
    let parse = |more: &[&str]| {
        let args = super::WITH_FIRMWARE.iter().chain(&["--frame-memory"]);
        MachineConfig::parse_args(args.chain(more).copied())
    };
    let sock = ["284", "--frame-sock", r"\\.\pipe\LOCAL\f"];
    assert!(parse(&["memory"]).err().unwrap().contains("invalid --frame-memory 'memory'"));
    if !cfg!(windows) {
        assert!(parse(&sock).err().unwrap().contains("only taken on Windows"));
        return;
    }
    let CliParseOutcome::Run(cfg) = parse(&sock).unwrap() else { panic!("expected Run") };
    assert_eq!(cfg.frame_memory, Some(284));
    assert!(parse(&["284"]).err().unwrap().contains("requires --frame-sock"));
}

#[test]
#[cfg(target_arch = "x86_64")]
fn the_console_log_leaves_out_a_text_of_one_line() {
    let parse = |more: &[&str]| {
        let args = ["--run-dir", "/tmp/r", "--kernel", "/vmlinuz", "--console-log-leave-out"];
        MachineConfig::parse_args(args.iter().chain(more).copied())
    };
    let log = ["--console-log", "/tmp/r/log"];
    let CliParseOutcome::Run(cfg) = parse(&["a: b ", log[0], log[1]]).unwrap() else {
        panic!("expected Run")
    };
    assert_eq!(cfg.console_log_leave_out.as_deref(), Some("a: b "));
    assert!(parse(&["a: b "]).err().unwrap().contains("requires --console-log"));
    for text in ["", "a\nb", &"a".repeat(65)] {
        assert!(parse(&[text, log[0], log[1]]).err().unwrap().contains("printable"), "{text:?}");
    }
}

#[test]
fn a_guest_is_kept_to_its_host_only_where_the_vmm_starts_the_network() {
    let args = super::WITH_FIRMWARE.iter().chain(&["--net-restrict", "1"]);
    let parsed = MachineConfig::parse_args(args.copied());
    if cfg!(windows) {
        let CliParseOutcome::Run(cfg) = parsed.unwrap() else { panic!("expected Run") };
        assert!(cfg.net_restrict && !MachineConfig::default().net_restrict);
    } else {
        assert!(parsed.err().unwrap().contains("--net-restrict"));
    }
}

#[test]
fn the_help_names_every_option_there_is() {
    let arms = include_str!("../cli.rs").lines().map(str::trim_start).filter(|line| line.starts_with("\"--"));
    let options: Vec<&str> =
        arms.filter_map(|arm| arm.split_once(" =>")).flat_map(|(options, _)| options.split(" | ")).collect();
    assert!(options.len() > 100, "{options:?}");
    for option in
        options.iter().map(|option| option.trim_matches('"')).filter(|option| option.starts_with("--"))
    {
        let named =
            crate::machine::CLI_USAGE.split_whitespace().any(|word| word.trim_end_matches(',') == option);
        assert!(named, "{option}");
    }
}
