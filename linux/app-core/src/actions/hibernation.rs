//! A Windows on a drive of this PC that hibernates, or shuts down with Fast Startup, leaves its
//! session on the drive for its next boot to take up again, and the PC and the VM are other hardware
//! to it. So a start of a machine on a drive asks Windows, as soon as its agent answers and before
//! anything else, whether hibernation is on, and refuses with the VM shut down if it is. Fast Startup
//! is a kind of hibernation, and with hibernation off there's none, whatever its own switch says, so
//! hibernation is what decides. `powercfg /a` isn't asked, as in the VM it answers for the VM's
//! firmware, not the PC's. Windows has to be up to be asked, so the boot that finds it on may have
//! taken up such a session already: the check keeps the next boots, here and on the PC, from doing so.

use super::{FORCE_POLL, Task};
use crate::agent::QUICK_SECONDS;
use crate::failure::{Failure, Result};
use crate::log::write_log;
use std::time::Duration;

/// Where Windows keeps whether it can hibernate. `powercfg /h` writes the first value, and Windows
/// goes by the second when the first isn't there.
const POWER_KEY: &str = r"HKLM:\SYSTEM\CurrentControlSet\Control\Power";
const HIBERNATE: &str = "HibernateEnabled";
const HIBERNATE_DEFAULT: &str = "HibernateEnabledDefault";
/// Fast Startup's switch.
const FAST_STARTUP_KEY: &str = r"HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Power";
const FAST_STARTUP: &str = "HiberbootEnabled";
const HIBERNATION_MARK: &str = "hibernation ";
const FAST_STARTUP_MARK: &str = "fast startup ";
/// A full shutdown, as `shutdown /s` is without `/hybrid`. The power button, which a stop falls back
/// on, would save the session for Fast Startup instead, the very thing the refusal is for.
const FULL_SHUTDOWN: &str = "shutdown.exe /s /f /t 0; 'shutting down'";
/// How long Windows gets to go after it, before the stop that follows any failed start.
const SHUTDOWN_SECONDS: u64 = 120;
const NOT_ASKED: &str = "Windows didn't say whether hibernation is on. If it is, or Fast Startup is, run \
                         powercfg /h off as administrator in the Windows on the drive.";

/// With neither value there, as Windows has it until something writes one, it can hibernate.
fn question() -> String {
    format!(
        "$power = Get-ItemProperty -LiteralPath '{POWER_KEY}' -ea 0; \
         $on = $power.{HIBERNATE}; if ($null -eq $on) {{ $on = $power.{HIBERNATE_DEFAULT} }}; \
         if ($null -eq $on) {{ $on = 1 }}; \
         $fast = (Get-ItemProperty -LiteralPath '{FAST_STARTUP_KEY}' -ea 0).{FAST_STARTUP}; \
         \"{HIBERNATION_MARK}$([int]($on -ne 0)) {FAST_STARTUP_MARK}$([int]($fast -eq 1))\""
    )
}

/// Whether hibernation is on, and Fast Startup with it, as the guest answered. `None` for no answer.
/// The answer is the last line, after anything PowerShell said before it.
fn read_answer(said: &str) -> Option<(bool, bool)> {
    let last = said.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    let rest = last.strip_prefix(HIBERNATION_MARK)?;
    let (hibernation, fast) = rest.split_once(' ')?;
    let fast = fast.strip_prefix(FAST_STARTUP_MARK)?;
    let on = |value: &str| match value {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    };
    Some((on(hibernation)?, on(fast)?))
}

fn refusal(fast_startup: bool) -> String {
    let what = if fast_startup { "Fast Startup" } else { "Hibernation" };
    format!(
        "{what} is on in the Windows on the drive, so a boot of it could take up a session saved on the \
         PC or in the VM, which are other hardware to it, and lose what was written since. Run powercfg \
         /h off as administrator in that Windows, which turns off both, and start it again."
    )
}

/// Refuses a machine on a drive whose Windows can hibernate. A guest that doesn't answer is only
/// noted, as the agent has just answered and the start can go on: the docs say to turn it off too.
pub(super) fn refuse_if_on(task: &mut Task) -> Result<()> {
    if task.machine.system_drive.is_none() {
        return Ok(());
    }
    task.step("Checking that hibernation is off");
    let said = task.ask_guest(&question(), QUICK_SECONDS);
    match read_answer(&said) {
        Some((false, _)) => Ok(()),
        Some((true, fast_startup)) => {
            write_log(task.context, &format!("hibernation: {}", said.trim()))?;
            shut_down_fully(task);
            Err(Failure(refusal(fast_startup)))
        }
        None => {
            write_log(task.context, &format!("hibernation: the guest didn't say: {}", said.trim()))?;
            task.error = [task.error.as_str(), NOT_ASKED].join(" ").trim().to_owned();
            Ok(())
        }
    }
}

/// Asks Windows for a full shutdown and waits for it to go, so the stop after the failed start has
/// nothing left to press the power button on.
fn shut_down_fully(task: &mut Task) {
    task.step("Shutting Windows down");
    let said = task.ask_guest(FULL_SHUTDOWN, QUICK_SECONDS);
    let _ = write_log(task.context, &format!("hibernation: full shutdown: {}", said.trim()));
    let end = task.now() + Duration::from_secs(SHUTDOWN_SECONDS);
    while task.pid().is_some() && task.now() < end {
        task.sleep(FORCE_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_says_hibernation_then_fast_startup() {
        assert_eq!(read_answer("hibernation 1 fast startup 1\r\n"), Some((true, true)));
        assert_eq!(read_answer("hibernation 1 fast startup 0"), Some((true, false)));
        assert_eq!(read_answer("hibernation 0 fast startup 1"), Some((false, true)));
        assert_eq!(
            read_answer("WARNING: something\r\nhibernation 1 fast startup 0\r\n\r\n"),
            Some((true, false))
        );
        assert_eq!(read_answer(""), None);
        assert_eq!(read_answer("hibernation  fast startup 0"), None);
        assert_eq!(read_answer("The term 'Get-ItemProperty' is not recognized"), None);
    }

    #[test]
    fn the_question_reads_powercfgs_value_then_windows_default_and_fast_startups_switch() {
        let asked = question();
        let (set, default) =
            (asked.find("$power.HibernateEnabled;").unwrap(), asked.find("HibernateEnabledDefault").unwrap());
        assert!(set < default, "{asked}");
        assert!(asked.contains(r"'HKLM:\SYSTEM\CurrentControlSet\Control\Power'"), "{asked}");
        assert!(asked.contains(
            r"'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Power' -ea 0).HiberbootEnabled"
        ));
        assert!(
            !asked.contains("Set-") && !asked.contains("New-") && !asked.contains("powercfg"),
            "it only reads"
        );
    }

    #[test]
    fn the_refusal_names_what_is_on_and_how_to_turn_it_off() {
        assert!(refusal(true).starts_with("Fast Startup is on in the Windows on the drive"));
        assert!(refusal(false).starts_with("Hibernation is on"));
        assert!(refusal(false).contains("Run powercfg /h off as administrator in that Windows"));
    }
}
