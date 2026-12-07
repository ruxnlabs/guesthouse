//! The window's text fields: where each one's value lives in the model, and what Enter in it asks
//! for. An area's fields are its own (`areas/`); this file hands them over.

use crate::areas;
use crate::model::{AppModel, UiAction};
use crate::text_input::TextFieldId;

pub(crate) fn read(model: &AppModel, field: TextFieldId) -> String {
    match field {
        TextFieldId::PaletteSearch => model.palette.query.clone(),
        TextFieldId::NewMachineName => model.new_machine.name.clone(),
        TextFieldId::NewMachineInstaller => model.new_machine.installer_path.clone(),
        TextFieldId::NewMachineUser => model.new_machine.user.clone(),
        TextFieldId::NewMachineLocation => model.new_machine.location.clone(),
        TextFieldId::NewMachineShareFolder => model.new_machine.share_folder.clone(),
        TextFieldId::ReportNote => model.report.note.clone(),
        TextFieldId::ReportContact => model.report.contact.clone(),
        TextFieldId::CustomBgColor => model.custom_theme.bg.clone(),
        TextFieldId::CustomSurfaceColor => model.custom_theme.surface.clone(),
        TextFieldId::CustomTextColor => model.custom_theme.text.clone(),
        TextFieldId::CustomAccentColor => model.custom_theme.accent.clone(),
        TextFieldId::SnapshotName => {
            model.current_machine().map(|m| m.storage.snapshot_name_input.clone()).unwrap_or_default()
        }
        TextFieldId::PortForwardHost => {
            model.current_machine().map(|m| m.network.new_host_port.clone()).unwrap_or_default()
        }
        TextFieldId::PortForwardGuest => {
            model.current_machine().map(|m| m.network.new_guest_port.clone()).unwrap_or_default()
        }
        area => areas::read_field(model, area).unwrap_or_default(),
    }
}

pub(crate) fn write(model: &mut AppModel, field: TextFieldId, value: String) {
    match field {
        TextFieldId::PaletteSearch => model.palette.query = value,
        TextFieldId::NewMachineName => model.new_machine.name = value,
        TextFieldId::NewMachineInstaller => model.new_machine.installer_path = value,
        TextFieldId::NewMachineUser => model.new_machine.user = value,
        TextFieldId::NewMachineLocation => model.new_machine.location = value,
        TextFieldId::NewMachineShareFolder => model.new_machine.share_folder = value,
        TextFieldId::ReportNote => model.report.note = value,
        TextFieldId::ReportContact => model.report.contact = value,
        TextFieldId::CustomBgColor => model.custom_theme.bg = value,
        TextFieldId::CustomSurfaceColor => model.custom_theme.surface = value,
        TextFieldId::CustomTextColor => model.custom_theme.text = value,
        TextFieldId::CustomAccentColor => model.custom_theme.accent = value,
        TextFieldId::SnapshotName => {
            if let Some(m) = model.current_machine_mut() {
                m.storage.snapshot_name_input = value;
            }
        }
        TextFieldId::PortForwardHost => {
            if let Some(m) = model.current_machine_mut() {
                m.network.new_host_port = value;
            }
        }
        TextFieldId::PortForwardGuest => {
            if let Some(m) = model.current_machine_mut() {
                m.network.new_guest_port = value;
            }
        }
        area => {
            areas::write_field(model, area, value);
        }
    }
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(field: TextFieldId) -> Option<UiAction> {
    match field {
        TextFieldId::SnapshotName => Some(UiAction::TakeSnapshot),
        TextFieldId::NewMachineName => Some(UiAction::SubmitNewMachine),
        area => areas::submit(area),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MachineVm;

    #[test]
    fn a_field_reads_what_was_written_on_the_shown_machine() {
        let mut model = AppModel {
            machines: vec![
                MachineVm { name: "a".into(), ..MachineVm::default() },
                MachineVm { name: "b".into(), ..MachineVm::default() },
            ],
            selected_machine: Some("b".into()),
            ..AppModel::default()
        };
        write(&mut model, TextFieldId::SnapshotName, "before".into());
        assert_eq!(read(&model, TextFieldId::SnapshotName), "before");
        assert_eq!(model.machines[1].storage.snapshot_name_input, "before");
        assert!(model.machines[0].storage.snapshot_name_input.is_empty());
        write(&mut model, TextFieldId::ReportNote, "it froze".into());
        assert_eq!(read(&model, TextFieldId::ReportNote), "it froze");
    }

    #[test]
    fn enter_takes_a_snapshot_or_creates_and_nothing_else() {
        assert_eq!(submit(TextFieldId::SnapshotName), Some(UiAction::TakeSnapshot));
        assert_eq!(submit(TextFieldId::NewMachineName), Some(UiAction::SubmitNewMachine));
        assert_eq!(submit(TextFieldId::ReportNote), None);
    }
}
