//! Registers AMD's Media Foundation transforms and COM classes in the guest from the INF in its
//! unpacked driver folder. Runs once Windows' desktop is up; what fails is logged without failing
//! the start, matching NVIDIA's transform registration.

use super::Task;
use crate::agent::guest_script;
use crate::failure::Result;
use crate::linux::amd::amd_card;
use crate::log::write_log;
use crate::setup::amd_media_foundation::transforms_json;
use crate::setup::guest_driver::guest_driver;
use crate::text::base64_encode;

const SCRIPT: &str = "amd-media-foundation.ps1";
const TIMEOUT_SECONDS: u64 = 30;
const UNCHANGED: [&str; 2] = ["kept", "nothing to register"];

/// Registers the transforms the INF lists for this machine's AMD card.
pub(super) fn register_amd_media_transforms(task: &mut Task) -> Result<()> {
    let Some(pci) = task.machine.windows_card_address() else { return Ok(()) };
    let Some(card) = amd_card(task.context, pci) else {
        write_log(
            task.context,
            "media transforms: the machine's AMD card isn't here, so none are registered",
        )?;
        return Ok(());
    };
    let Ok(driver) = guest_driver(task.context, &task.machine) else { return Ok(()) };
    let json = match transforms_json(&driver.folder, card.device) {
        Ok(Some(json)) => json,
        Ok(None) => return Ok(()),
        Err(why) => {
            write_log(task.context, &format!("media transforms: {why}"))?;
            return Ok(());
        }
    };
    let script = match guest_script(task.context, SCRIPT) {
        Ok(script) => script,
        Err(failure) => {
            write_log(task.context, &format!("media transforms: {}", failure.0))?;
            return Ok(());
        }
    };
    let payload = base64_encode(json.as_bytes());
    let said = task.ask_guest(&format!("$payload = '{payload}'\n{script}"), TIMEOUT_SECONDS);
    if !UNCHANGED.iter().any(|prefix| said.trim().starts_with(prefix)) {
        write_log(task.context, &format!("media transforms: {}", said.trim()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{machine, plain_task_context};
    use super::*;
    use crate::agent::stand_in::ScriptedAgent;
    use crate::gpu_maker::GpuMaker;
    use crate::log::read_log;
    use crate::setup::amd::write_amd_setup;
    use crate::setup::amd_guest_folder::stand_in::lay_out_driver;
    use crate::setup::amd_package::stand_in::{INF_NAME, inf, lay_out_package};
    use crate::testing::Scratch;
    use crate::vm_host::stand_in::RecordingHost;
    use std::fs;
    use std::sync::Arc;

    fn fake_amd_drm(scratch: &Scratch, device_hex: &str) {
        let dev = scratch.path("drm/renderD128/device");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("vendor"), "0x1002\n").unwrap();
        fs::write(dev.join("device"), format!("{device_hex}\n")).unwrap();
        let pci = scratch.path("pci/0000:7c:00.0");
        fs::create_dir_all(&pci).unwrap();
        std::os::unix::fs::symlink(&pci, scratch.path("drm/renderD128/device_tmp")).ok();
        fs::remove_dir_all(&dev).unwrap();
        std::os::unix::fs::symlink(&pci, &dev).unwrap();
        fs::write(pci.join("vendor"), "0x1002\n").unwrap();
        fs::write(pci.join("device"), format!("{device_hex}\n")).unwrap();
    }

    fn amd_inf_with_transform() -> String {
        let base = inf("B026716", &[0x7551]);
        format!(
            "{base}\n\
             [Strings]\nREG_DWORD = 0x00010001\n\
             [ati2mtag_X]\nAddReg = MFT_Sec\n\
             [MFT_Sec]\n\
             HKCR,\"MediaFoundation\\Transforms\\11111111-2222-3333-4444-555555555555\",MFTFlags,%REG_DWORD%,0x00000004\n"
        )
    }

    fn setup_amd_task(
        scratch: &Scratch,
        answers: &[&str],
    ) -> (crate::context::Context, Arc<ScriptedAgent>, crate::machine::Machine) {
        let mut context = plain_task_context(scratch);
        context.drm_class = scratch.path("drm");
        fake_amd_drm(scratch, "0x7551");
        lay_out_driver(scratch, "Display/WT6A_INF", "B026716", false);
        lay_out_package(scratch, "Display/WT6A_INF", "B026716");
        fs::write(scratch.path(&format!("Display/WT6A_INF/{INF_NAME}")), amd_inf_with_transform()).unwrap();
        write_amd_setup(&context, &scratch.path("Display/WT6A_INF/B026716"), "32.0.32015.12012").unwrap();
        scratch.write("program/guest/amd-media-foundation.ps1", "register amd transforms");
        let agent = Arc::new(ScriptedAgent::answering(answers));
        context.agent = agent.clone();
        let mut amd = machine(&context);
        amd.use_windows_card(GpuMaker::Amd, "0000:7c:00.0");
        crate::agent::make_token(&context, &amd).unwrap();
        (context, agent, amd)
    }

    #[test]
    fn kept_reply_is_silent_and_registered_reply_is_logged() {
        let scratch = Scratch::new();
        let (context, agent, amd) = setup_amd_task(&scratch, &["kept 1 values of 1 transforms in 10 ms\r\n"]);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", amd);
        register_amd_media_transforms(&mut task).unwrap();
        assert_eq!(task.error, "");
        assert_eq!(agent.requests.lock().unwrap().len(), 1);
        assert!(!read_log(&context).contains("media transforms:"));

        let (context2, _, amd2) =
            setup_amd_task(&scratch, &["registered 1 of 1 values of 1 transforms, failed 0, in 12 ms\r\n"]);
        let mut task2 = Task::new(&context2, &host, "start", amd2);
        register_amd_media_transforms(&mut task2).unwrap();
        assert!(read_log(&context2).contains("media transforms: registered 1 of 1"));
    }

    #[test]
    fn missing_card_or_script_logs_without_failing_start() {
        let scratch = Scratch::new();
        let mut context = plain_task_context(&scratch);
        let agent = Arc::new(ScriptedAgent::answering(&[]));
        context.agent = agent.clone();
        let mut amd = machine(&context);
        amd.use_windows_card(GpuMaker::Amd, "0000:7c:00.0");
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", amd);
        register_amd_media_transforms(&mut task).unwrap();
        assert_eq!(task.error, "");
        assert!(agent.requests.lock().unwrap().is_empty());
        assert!(read_log(&context).contains("AMD card isn't here"));
    }
}
