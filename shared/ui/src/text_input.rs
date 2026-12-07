//! Lightweight single-line text editing helpers for GPUI keystrokes.

use crate::areas::{
    devices::DevicesField, dialogs::DialogsField, display::DisplayField, network::NetworkField,
    new_machine::NewMachineField, storage::StorageField,
};

/// Stable identifier for every editable text field rendered by the shared UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextFieldId {
    PaletteSearch,
    NewMachineName,
    NewMachineInstaller,
    NewMachineUser,
    NewMachineLocation,
    NewMachineShareFolder,
    SnapshotName,
    PortForwardHost,
    PortForwardGuest,
    ReportNote,
    ReportContact,
    CustomBgColor,
    CustomSurfaceColor,
    CustomTextColor,
    CustomAccentColor,
    /// Each area's own fields (`areas/`): an area adds variants to its enum, never here.
    Display(DisplayField),
    Storage(StorageField),
    Network(NetworkField),
    Devices(DevicesField),
    NewMachine(NewMachineField),
    Dialogs(DialogsField),
}

/// Active focus and selection state passed to text-field renderers.
#[derive(Clone, Copy, Debug, Default)]
pub struct FieldFocus {
    pub active: Option<TextFieldId>,
    pub select_all: bool,
}

/// Outcome of handling one `KeyDownEvent` against an active text buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEditOutcome {
    /// Text changed; caller should sync the updated string.
    Changed,
    /// Selection / modifier action handled without text mutation (e.g. Ctrl+A).
    Handled,
    /// Enter pressed while this field was focused.
    Submit,
    /// Escape pressed while this field was focused.
    Escape,
    /// Key was not consumed by text editing.
    Ignored,
}

/// Applies a keyboard event to `text`, managing `select_all` and `clipboard_text` paste.
pub fn apply_key_edit(
    text: &mut String,
    select_all: &mut bool,
    key: &str,
    key_char: Option<&str>,
    ctrl: bool,
    alt: bool,
    clipboard_text: Option<&str>,
) -> KeyEditOutcome {
    if key == "enter" {
        *select_all = false;
        return KeyEditOutcome::Submit;
    }
    if key == "escape" {
        *select_all = false;
        return KeyEditOutcome::Escape;
    }
    if ctrl && !alt {
        match key {
            "a" => {
                *select_all = !text.is_empty();
                return KeyEditOutcome::Handled;
            }
            "v" => {
                if let Some(pasted) = clipboard_text {
                    let clean: String = pasted.chars().filter(|c| !c.is_control() || *c == ' ').collect();
                    if *select_all {
                        text.clear();
                        *select_all = false;
                    }
                    text.push_str(&clean);
                    return KeyEditOutcome::Changed;
                }
                return KeyEditOutcome::Handled;
            }
            "backspace" => {
                text.clear();
                *select_all = false;
                return KeyEditOutcome::Changed;
            }
            _ => return KeyEditOutcome::Ignored,
        }
    }
    if key == "backspace" {
        *select_all = false;
        if text.pop().is_some() {
            return KeyEditOutcome::Changed;
        }
        return KeyEditOutcome::Handled;
    }
    if let Some(ch) = key_char {
        let filtered: String = ch.chars().filter(|c| !c.is_control()).collect();
        if !filtered.is_empty() {
            if *select_all {
                text.clear();
                *select_all = false;
            }
            text.push_str(&filtered);
            return KeyEditOutcome::Changed;
        }
    }
    KeyEditOutcome::Ignored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_and_select_all_replace() {
        let mut buf = String::from("win");
        let mut sel = false;
        assert_eq!(
            apply_key_edit(&mut buf, &mut sel, "1", Some("1"), false, false, None),
            KeyEditOutcome::Changed
        );
        assert_eq!(buf, "win1");

        assert_eq!(apply_key_edit(&mut buf, &mut sel, "a", None, true, false, None), KeyEditOutcome::Handled);
        assert!(sel);

        assert_eq!(
            apply_key_edit(&mut buf, &mut sel, "u", Some("u"), false, false, None),
            KeyEditOutcome::Changed
        );
        assert_eq!(buf, "u");
        assert!(!sel);
    }

    #[test]
    fn paste_strips_newlines_and_backspace_deletes() {
        let mut buf = String::from("abc");
        let mut sel = false;
        assert_eq!(
            apply_key_edit(&mut buf, &mut sel, "v", None, true, false, Some("def\r\n")),
            KeyEditOutcome::Changed
        );
        assert_eq!(buf, "abcdef");

        assert_eq!(
            apply_key_edit(&mut buf, &mut sel, "backspace", None, false, false, None),
            KeyEditOutcome::Changed
        );
        assert_eq!(buf, "abcde");
    }
}
