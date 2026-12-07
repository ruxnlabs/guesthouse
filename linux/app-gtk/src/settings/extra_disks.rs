//! Extra virtual disks (`qcow2`) attached to a machine beside its main disk.

use super::{Shared, is_off};
use crate::common::{choose_file, choose_folder, in_background};
use crate::rows::{boxed_rows, icon_button, number_row, on_yes, question, row_button};
use adw::prelude::*;
use guesthouse_app_core::disk_image::disk_size_gib;
use guesthouse_app_core::extra_disks::{
    add_virtual_disk, attach_virtual_disk, can_have_extra_disks, grow_virtual_disk, remove_virtual_disk,
};
use guesthouse_app_core::library::{MAX_DISK_GIB, MIN_PLAIN_DISK_GIB};
use guesthouse_app_core::machine::{ExtraDisk, MAX_DRIVES};
use guesthouse_app_core::tasks::Status;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const WIDTH: i32 = 460;
const SHORT: &str = "Extra qcow2 disks for this machine. Snapshots and Throwaway keep to the main disk.";
const HELP: &str = "Additional virtual disks kept as qcow2 files. Up to 3 extra disks (including host \
                    drives) can be attached. Snapshots and Throwaway apply to the main disk only.";
const OFF_ONLY: &str = "Shut the VM down to change virtual disks.";
const INSTALLING: &str = "Virtual disks can be added once the install finishes.";
const AT_MOST: &str = "A machine can have 3 drives at most.";

struct Parts {
    shared: Shared,
    group: adw::PreferencesGroup,
    add: gtk::Button,
    rows: RefCell<Vec<adw::ActionRow>>,
    sizes: RefCell<HashMap<String, String>>,
    status: RefCell<Status>,
    closed: Cell<bool>,
}

#[derive(Clone)]
pub struct ExtraDisks(Rc<Parts>);

impl ExtraDisks {
    pub fn new(shared: &Shared, page: &adw::PreferencesPage) -> Self {
        let draft = shared.is_draft();
        let visible = !draft && can_have_extra_disks(&shared.machine.borrow());
        let group = adw::PreferencesGroup::builder()
            .title("Virtual Disks")
            .description(SHORT)
            .visible(visible)
            .build();
        page.add(&group);
        let add = row_button("Add Disk");
        group.set_header_suffix(Some(&super::header_with(HELP, &add)));
        let this = Self(Rc::new(Parts {
            shared: shared.clone(),
            group,
            add,
            rows: RefCell::default(),
            sizes: RefCell::default(),
            status: RefCell::default(),
            closed: Cell::new(false),
        }));
        let handle = this.clone();
        this.0.add.connect_clicked(move |_| handle.on_add());
        let handle = this.clone();
        shared.dialog.connect_closed(move |_| handle.0.closed.set(true));
        if visible {
            this.read();
        }
        this
    }

    fn read(&self) {
        let context = self.0.shared.window.context();
        let paths: Vec<String> =
            self.0.shared.machine.borrow().extra_disks.iter().map(|disk| disk.path.clone()).collect();
        if paths.is_empty() {
            self.0.sizes.borrow_mut().clear();
            self.show();
            return;
        }
        let this = self.clone();
        in_background(
            &context,
            move || {
                let mut found = HashMap::new();
                for path in paths {
                    let label = match disk_size_gib(&path) {
                        Ok(size) => format!("{size} GiB"),
                        Err(_) => "Missing".to_owned(),
                    };
                    found.insert(path, label);
                }
                Ok(found)
            },
            move |result| {
                if this.0.closed.get() {
                    return;
                }
                if let Ok(found) = result {
                    *this.0.sizes.borrow_mut() = found;
                }
                this.show();
            },
        );
    }

    fn show(&self) {
        let parts = &self.0;
        for row in parts.rows.borrow_mut().drain(..) {
            parts.group.remove(&row);
        }
        let disks = parts.shared.machine.borrow().extra_disks.clone();
        let rows: Vec<adw::ActionRow> = disks.iter().map(|disk| self.row_for(disk)).collect();
        for row in &rows {
            parts.group.add(row);
        }
        *parts.rows.borrow_mut() = rows;
        self.set_add();
    }

    fn row_for(&self, disk: &ExtraDisk) -> adw::ActionRow {
        let name = Path::new(&disk.path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| disk.path.clone());
        let size_note =
            self.0.sizes.borrow().get(&disk.path).cloned().unwrap_or_else(|| "Reading".to_owned());
        let title = format!("{name} ({size_note})");
        let off = is_off(&self.0.status.borrow());
        let installing = self.0.shared.machine.borrow().installing;
        let editable = off && !installing;
        let row = adw::ActionRow::builder()
            .title(&title)
            .subtitle(&disk.path)
            .subtitle_lines(2)
            .use_markup(false)
            .build();
        let grow = row_button("Grow");
        grow.set_sensitive(editable && size_note != "Missing");
        grow.set_tooltip_text((!editable).then_some(OFF_ONLY));
        let (this, path) = (self.clone(), disk.path.clone());
        grow.connect_clicked(move |_| this.on_grow(&path));
        row.add_suffix(&grow);
        let remove = icon_button("user-trash-symbolic", "Remove Virtual Disk");
        remove.set_sensitive(off);
        remove.set_tooltip_text((!off).then_some(OFF_ONLY));
        let (this, path) = (self.clone(), disk.path.clone());
        remove.connect_clicked(move |_| this.on_remove(&path));
        row.add_suffix(&remove);
        row
    }

    fn set_add(&self) {
        let parts = &self.0;
        let off = is_off(&parts.status.borrow());
        let machine = parts.shared.machine.borrow();
        let full = machine.drives.len() + machine.extra_disks.len() >= MAX_DRIVES;
        let installing = machine.installing;
        drop(machine);
        parts.add.set_sensitive(off && !full && !installing);
        let reason = if installing {
            INSTALLING
        } else if !off {
            OFF_ONLY
        } else if full {
            AT_MOST
        } else {
            ""
        };
        parts.add.set_tooltip_text(Some(reason).filter(|text| !text.is_empty()));
    }

    fn default_folder(&self) -> PathBuf {
        let machine = self.0.shared.machine.borrow();
        if !machine.disk_folder.is_empty() {
            return PathBuf::from(&machine.disk_folder);
        }
        machine.folder(&self.0.shared.window.context())
    }

    fn on_add(&self) {
        let dialog = adw::Dialog::builder().title("Add Virtual Disk").content_width(WIDTH).build();
        let size = number_row("Size", 50.0, MIN_PLAIN_DISK_GIB.into(), MAX_DISK_GIB.into());
        size.set_subtitle("In GiB");
        let chosen_folder = Rc::new(RefCell::new(self.default_folder()));
        let folder_row = adw::ActionRow::builder()
            .title("Folder")
            .subtitle(chosen_folder.borrow().display().to_string())
            .subtitle_lines(2)
            .use_markup(false)
            .build();
        let pick_folder = row_button("Choose");
        folder_row.add_suffix(&pick_folder);
        let window = self.0.shared.window.clone();
        let folder_state = chosen_folder.clone();
        let row_ref = folder_row.clone();
        pick_folder.connect_clicked(move |_| {
            let folder_state = folder_state.clone();
            let row_ref = row_ref.clone();
            let err_window = window.clone();
            choose_folder(
                window.widget(),
                "Choose Folder for Virtual Disk",
                move |path| {
                    row_ref.set_subtitle(&path);
                    *folder_state.borrow_mut() = PathBuf::from(path);
                },
                move |text| err_window.problem(&text),
            );
        });
        let list = boxed_rows(&[size.upcast_ref(), folder_row.upcast_ref()]);
        let create = gtk::Button::builder().label("Create Disk").build();
        create.add_css_class("suggested-action");
        let attach = gtk::Button::builder().label("Attach Existing…").build();
        let buttons = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(12).build();
        buttons.set_halign(gtk::Align::End);
        buttons.append(&attach);
        buttons.append(&create);

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();
        body.append(&list);
        body.append(&buttons);
        let content = adw::ToolbarView::new();
        content.add_top_bar(&adw::HeaderBar::new());
        content.set_content(Some(&body));
        dialog.set_child(Some(&content));

        let this = self.clone();
        let closing = dialog.clone();
        create.connect_clicked(move |_| {
            size.update();
            let gib = size.value() as u32;
            let folder = chosen_folder.borrow().clone();
            closing.close();
            this.create_disk(gib, folder);
        });

        let this = self.clone();
        let closing = dialog.clone();
        attach.connect_clicked(move |_| {
            closing.close();
            this.on_attach();
        });

        dialog.present(Some(&self.0.shared.dialog));
    }

    fn create_disk(&self, gib: u32, folder: PathBuf) {
        let context = self.0.shared.window.context();
        let working = context.clone();
        let shared = self.0.shared.clone();
        shared.window.catch_up_machine(&shared.machine);
        let mut machine = shared.machine.borrow().clone();
        let this = self.clone();
        in_background(
            &context,
            move || {
                add_virtual_disk(&working, &mut machine, gib, Some(&folder))?;
                Ok(machine)
            },
            move |result| {
                if this.0.closed.get() {
                    return;
                }
                match result {
                    Ok(updated) => {
                        let id = updated.id.clone();
                        *this.0.shared.machine.borrow_mut() = updated;
                        this.0.shared.window.machine_saved(&id);
                        this.0.shared.window.refresh();
                        this.read();
                    }
                    Err(text) => this.0.shared.window.problem(&text),
                }
            },
        );
    }

    fn on_attach(&self) {
        let parent = self.0.shared.window.widget().clone();
        let shared = self.0.shared.clone();
        let this = self.clone();
        let failed = shared.clone();
        choose_file(
            &parent,
            "Attach Virtual Disk",
            "qcow2 disks",
            "qcow2",
            move |path| {
                shared.change(|context, machine| attach_virtual_disk(context, machine, &path).map(|_| ()));
                this.read();
            },
            move |text| failed.window.problem(&text),
        );
    }

    fn on_grow(&self, path: &str) {
        let Ok(current) = disk_size_gib(path) else { return };
        let smallest = current.trunc() + 1.0;
        let size = number_row("New Size", smallest, smallest, MAX_DISK_GIB.into());
        size.set_subtitle("In GiB");
        let dialog = question(
            "Grow Virtual Disk?",
            "The guest will not use the new space until you extend its volume. The disk cannot shrink again.",
            "Grow",
            adw::ResponseAppearance::Destructive,
        );
        dialog.set_extra_child(Some(&boxed_rows(&[size.upcast_ref()])));
        let shared = self.0.shared.clone();
        let this = self.clone();
        let path = path.to_owned();
        on_yes(&dialog, move || {
            size.update();
            let gib = size.value() as u32;
            let context = shared.window.context();
            let working = context.clone();
            let machine = shared.machine.borrow().clone();
            let target = path.clone();
            let shared_done = shared.clone();
            let this_done = this.clone();
            in_background(
                &context,
                move || grow_virtual_disk(&working, &machine, &target, gib),
                move |result| {
                    if this_done.0.closed.get() {
                        return;
                    }
                    match result {
                        Ok(()) => this_done.read(),
                        Err(text) => shared_done.window.problem(&text),
                    }
                },
            );
        });
        dialog.present(Some(&self.0.shared.dialog));
    }

    fn on_remove(&self, path: &str) {
        let dialog = adw::AlertDialog::new(
            Some("Remove Virtual Disk?"),
            Some(&format!("Detach {path} from this machine, or delete the qcow2 file too?")),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("detach", "Detach Only");
        dialog.add_response("delete", "Delete File");
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        let shared = self.0.shared.clone();
        let this = self.clone();
        let path = path.to_owned();
        dialog.connect_response(None, move |_, response| {
            let delete = match response {
                "detach" => false,
                "delete" => true,
                _ => return,
            };
            shared.change(|context, machine| remove_virtual_disk(context, machine, &path, delete));
            this.read();
        });
        dialog.present(Some(&self.0.shared.dialog));
    }

    pub fn set_status(&self, status: &Status) {
        *self.0.status.borrow_mut() = status.clone();
        let parts = &self.0;
        let installing = parts.shared.machine.borrow().installing;
        let text = if installing {
            INSTALLING
        } else if !is_off(status) {
            OFF_ONLY
        } else {
            SHORT
        };
        parts.group.set_description(Some(text));
        self.show();
    }
}
