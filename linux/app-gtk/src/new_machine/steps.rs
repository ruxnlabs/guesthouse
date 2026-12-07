//! New Machine's steps after the first page: the kind picked, its disc or image read, the account,
//! the card and the recipe, and the machine made.

use super::*;

impl NewMachineDialog {
    /// Takes this ISO as if it had been chosen. It's public for the page checks, where no file dialog
    /// can be answered.
    /// macOS in place of a disc: nothing to read, and sizes it runs well with.
    pub(super) fn choose_macos(&self) {
        let parts = &self.0;
        let context = parts.window.context();
        parts.macos.set(true);
        *parts.android_image.borrow_mut() = None;
        parts.disk.set_subtitle(DISK_NOTE);
        *parts.iso_path.borrow_mut() = Some(String::new());
        parts.iso_row.set_subtitle("Choose the disc to install from.");
        self.show_verdict(MACOS_TITLE, &how_it_installs(&context));
        let field = RamField::for_plain(&context, 1, MACOS_SIZES.ram);
        parts.cores.adjustment().set_lower(1.0);
        parts.cores.set_value(MACOS_SIZES.cores.min(physical_cores(&context.cpus)).into());
        parts.ram.adjustment().set_lower(field.lower as f64);
        parts.ram.adjustment().set_upper(field.upper as f64);
        parts.ram.set_value(field.value as f64);
        parts.ram.set_sensitive(field.fits);
        parts.ram.set_subtitle(&field.subtitle);
        parts.no_room.set(!field.fits);
        parts.disk.adjustment().set_lower(MIN_MACOS_DISK_GIB.into());
        parts.disk.set_value(MACOS_SIZES.disk.into());
        parts.card.set_visible(false);
        parts.account.set_visible(false);
        parts.lean_group.set_visible(false);
        self.fill_recipes(Kind::Plain);
        parts.no_driver.set(false);
        if keeps_following_the_disc(&parts.name.text(), &parts.suggested.borrow()) {
            parts.name.set_text(MACOS_NAME);
        }
        *parts.suggested.borrow_mut() = MACOS_NAME.to_owned();
        let title = MACOS_TITLE.to_owned();
        *parts.iso.borrow_mut() =
            Some(Iso { kind: Kind::Plain, title, edition: String::new(), windows_disc: false });
        parts.hardware.set_sensitive(true);
        self.update();
    }

    pub(super) fn on_choose_android(&self) {
        let window = self.0.window.clone();
        let failing = window.clone();
        let this = self.clone();
        choose_folder(
            window.widget(),
            "Choose an Android image",
            move |path| this.choose_android(path),
            move |text| failing.problem(&text),
        );
    }

    /// An Android image in place of a disc. It needs no install, and the disk is Android's data.
    pub fn choose_android(&self, image: String) {
        let parts = &self.0;
        let context = parts.window.context();
        parts.macos.set(false);
        *parts.android_image.borrow_mut() = Some(image.clone());
        *parts.iso_path.borrow_mut() = Some(String::new());
        parts.iso_row.set_subtitle("Choose the disc to install from.");
        let probe = guesthouse_app_core::machine::Machine::new("", "", "", "");
        let shown = std::path::Path::new(&image)
            .file_name()
            .map_or(image.clone(), |name| name.to_string_lossy().into_owned());
        parts.image_row.set_subtitle(&shown);
        let verdict = match android_card_of(&context, &probe) {
            Ok(card) => format!(
                "Starts at Android's setup, drawing on the {} card through the virtio GPU.",
                card.maker.name()
            ),
            Err(failure) => failure.0,
        };
        self.show_verdict(ANDROID_TITLE, &verdict);
        let field = RamField::for_plain(&context, 1, ANDROID_SIZES.ram);
        parts.cores.adjustment().set_lower(1.0);
        parts.cores.set_value(ANDROID_SIZES.cores.min(physical_cores(&context.cpus)).into());
        parts.ram.adjustment().set_lower(field.lower as f64);
        parts.ram.adjustment().set_upper(field.upper as f64);
        parts.ram.set_value(field.value as f64);
        parts.ram.set_sensitive(field.fits);
        parts.ram.set_subtitle(&field.subtitle);
        parts.no_room.set(!field.fits);
        parts.disk.adjustment().set_lower(MIN_ANDROID_DATA_GIB.into());
        parts.disk.set_value(ANDROID_SIZES.disk.into());
        parts.disk.set_subtitle(ANDROID_DISK_NOTE);
        parts.card.set_visible(false);
        parts.account.set_visible(false);
        parts.lean_group.set_visible(false);
        self.fill_recipes(Kind::Plain);
        parts.no_driver.set(false);
        if keeps_following_the_disc(&parts.name.text(), &parts.suggested.borrow()) {
            parts.name.set_text(ANDROID_NAME);
        }
        *parts.suggested.borrow_mut() = ANDROID_NAME.to_owned();
        *parts.iso.borrow_mut() = Some(Iso {
            kind: Kind::Plain,
            title: ANDROID_TITLE.to_owned(),
            edition: String::new(),
            windows_disc: false,
        });
        parts.hardware.set_sensitive(true);
        self.update();
    }

    pub(super) fn create_android(&self, image: String) {
        let parts = &self.0;
        parts.create_button.set_sensitive(false);
        let new = NewAndroid {
            name: parts.name.text().to_string(),
            cores: parts.cores.value() as u32,
            ram_gib: parts.ram.value() as u32,
            data_gib: parts.disk.value() as u32,
            play: parts.play.is_active(),
            image: image.into(),
        };
        let context = parts.window.context();
        let working = context.clone();
        let changes = self.0.settings_changes.borrow().clone();
        let this = self.clone();
        in_background(
            &context,
            move || create_android(&working, &new).and_then(|made| apply_changes(&working, made, &changes)),
            move |result| match result {
                Ok(machine) => {
                    this.0.window.add_machine(machine);
                    this.0.dialog.close();
                }
                Err(text) => {
                    this.0.window.problem(&text);
                    this.update();
                }
            },
        );
    }

    pub(super) fn create_macos(&self) {
        let parts = &self.0;
        parts.create_button.set_sensitive(false);
        let new = NewMac {
            name: parts.name.text().to_string(),
            cores: parts.cores.value() as u32,
            ram_gib: parts.ram.value() as u32,
            disk_gib: parts.disk.value() as u32,
        };
        let context = parts.window.context();
        let working = context.clone();
        let changes = self.0.settings_changes.borrow().clone();
        let this = self.clone();
        in_background(
            &context,
            move || create_macos(&working, &new).and_then(|made| apply_changes(&working, made, &changes)),
            move |result| match result {
                Ok(machine) => {
                    let window = &this.0.window;
                    window.add_machine(machine.clone());
                    window.launch("install", &machine, &[], None);
                    this.0.dialog.close();
                }
                Err(text) => {
                    this.0.window.problem(&text);
                    this.update();
                }
            },
        );
    }

    pub fn read_iso(&self, path: String) {
        // A disc chosen with no kind picked first, as the page checks do, goes straight to the details.
        if self.0.navigation.visible_page().and_then(|page| page.tag()).as_deref() != Some(DETAILS) {
            self.0.navigation.push(&self.0.details);
        }
        self.0.disc.set_visible(true);
        self.0.iso_row.set_visible(true);
        self.0.image_row.set_visible(false);
        self.0.play.set_visible(false);
        self.0.macos.set(false);
        *self.0.android_image.borrow_mut() = None;
        self.0.disk.set_subtitle(DISK_NOTE);
        *self.0.iso_path.borrow_mut() = Some(path.clone());
        *self.0.iso.borrow_mut() = None;
        self.0.iso_row.set_subtitle(&path);
        self.0.hardware.set_sensitive(false);
        self.show_verdict("Reading the ISO", "");
        self.update();
        let context = self.0.window.context();
        let this = self.clone();
        let reading = path.clone();
        let reader = context.clone();
        in_background(
            &context,
            move || read_disc(&reader, &reading),
            move |result| {
                // Another choice may have come since. Only the newest counts.
                if this.0.iso_path.borrow().as_deref() != Some(&path) {
                    return;
                }
                match result {
                    Ok(iso) => this.show_iso(&path, iso),
                    Err(text) => this.show_verdict(&text, ""),
                }
            },
        );
    }

    pub(super) fn show_verdict(&self, title: &str, subtitle: &str) {
        self.0.verdict_title.set_label(title);
        self.0.verdict_text.set_label(subtitle);
        self.0.verdict_text.set_visible(!subtitle.is_empty());
    }

    /// The machine as it will be made, as far as this dialog knows it, for its settings to start from.
    pub(super) fn draft_seed(&self) -> Machine {
        let parts = &self.0;
        let kind = parts.iso.borrow().as_ref().map_or(Kind::Plain, |iso| iso.kind);
        let android = parts.android_image.borrow().is_some();
        let macos = parts.macos.get();
        Machine {
            kind: if android || macos { Kind::Plain } else { kind },
            cores: parts.cores.value() as u32,
            ram_gib: parts.ram.value() as u32,
            android_data: if android { DRAFT_MARK.to_owned() } else { String::new() },
            android_play: android && parts.play.is_active(),
            opencore: if macos { DRAFT_MARK.to_owned() } else { String::new() },
            ..Machine::new("", parts.name.text().trim(), "", "")
        }
    }

    /// Fetches Ubuntu's server disc from Ubuntu, checked against the checksum it publishes, and reads it
    /// as if it had been chosen. A disc fetched before is used as it is.
    pub(super) fn download_ubuntu(&self) {
        let parts = &self.0;
        parts.download.set_sensitive(false);
        parts.create_button.set_sensitive(false);
        let (progress, steps) = async_channel::unbounded::<String>();
        let row = parts.iso_row.clone();
        glib::spawn_future_local(async move {
            while let Ok(step) = steps.recv().await {
                row.set_subtitle(&step);
            }
        });
        let context = parts.window.context();
        let working = context.clone();
        let this = self.clone();
        in_background(
            &context,
            move || {
                let disc = ubuntu_disc(&working.paths)?;
                let what = format!("Downloading {}", disc.name);
                fetch_checked(&disc.url, &disc.sha256, &disc.file, &what, &|step| {
                    let _ = progress.try_send(step.to_owned());
                })?;
                Ok(disc.file)
            },
            move |result| {
                this.0.download.set_sensitive(true);
                match result {
                    Ok(file) => this.read_iso(file.to_string_lossy().into_owned()),
                    Err(text) => {
                        this.0.iso_row.set_subtitle(UBUNTU_DOWNLOAD);
                        this.0.window.problem(&text);
                    }
                }
            },
        );
    }

    /// Fetches Guesthouse's Android image from files.ruxn.com, checked against the SHA-256 the app knows,
    /// and takes it as if it had been chosen. One fetched before is used as it is.
    pub(super) fn download_android(&self) {
        let parts = &self.0;
        parts.android_download.set_sensitive(false);
        parts.create_button.set_sensitive(false);
        let (progress, steps) = async_channel::unbounded::<String>();
        let row = parts.image_row.clone();
        glib::spawn_future_local(async move {
            while let Ok(step) = steps.recv().await {
                row.set_subtitle(&step);
            }
        });
        let context = parts.window.context();
        let working = context.clone();
        let this = self.clone();
        in_background(
            &context,
            move || {
                fetch_android_image(&working.paths, &|step| {
                    let _ = progress.try_send(step.to_owned());
                })
            },
            move |result| {
                this.0.android_download.set_sensitive(true);
                match result {
                    Ok(image) => this.choose_android(image.to_string_lossy().into_owned()),
                    Err(text) => {
                        this.0.image_row.set_subtitle(ANDROID_ROW_NOTE);
                        this.0.window.problem(&text);
                    }
                }
            },
        );
    }

    /// Every setting of the machine to be, on the settings' own pages. What changes there is kept and
    /// applied once the machine is made; the sizes and the switches on this page follow it.
    pub(super) fn open_all_settings(&self) {
        let parts = &self.0;
        parts.cores.update();
        parts.ram.update();
        let seed = self.draft_seed();
        let start = seed.with_changes(&parts.settings_changes.borrow()).unwrap_or_else(|_| seed.clone());
        let access = Access {
            remote_desktop: Some(parts.remote_desktop.is_active()),
            ssh: Some(parts.ssh.is_active()),
        };
        let settings = SettingsDialog::draft(&parts.window, start, access);
        settings.present_over(&parts.dialog);
        let this = self.clone();
        let reading = settings.clone();
        settings.dialog().connect_closed(move |_| {
            let edited = reading.machine();
            let parts = &this.0;
            let mut changes = settings_changes(&seed, &edited);
            // This page's own rows hold these, and stay what's used.
            changes.retain(|(key, _)| !matches!(key.as_str(), "cores" | "ram_gib" | "android_play"));
            *parts.settings_changes.borrow_mut() = changes;
            parts.cores.set_value(edited.cores.into());
            parts.ram.set_value(edited.ram_gib.into());
            parts.play.set_active(edited.android_play);
            if let Some(access) = reading.access() {
                parts.remote_desktop.set_active(access.remote_desktop.unwrap_or(false));
                parts.ssh.set_active(access.ssh.unwrap_or(false));
            }
        });
    }

    /// The first step's choice: the details for that kind, and for a disc or an image, the chooser at once.
    pub(super) fn pick(&self, kind: Pick) {
        let parts = &self.0;
        // Settings chosen for another kind don't carry over.
        parts.settings_changes.borrow_mut().clear();
        if kind == Pick::Import {
            parts.dialog.close();
            crate::import::ask(&parts.window);
            return;
        }
        parts.navigation.push(&parts.details);
        let disc = matches!(kind, Pick::Windows | Pick::Ubuntu | Pick::Other);
        parts.disc.set_visible(kind != Pick::Macos);
        parts.iso_row.set_visible(disc);
        parts.image_row.set_visible(kind == Pick::Android);
        parts.play.set_visible(kind == Pick::Android);
        parts.download.set_visible(kind == Pick::Ubuntu);
        match kind {
            Pick::Macos => self.choose_macos(),
            Pick::Android => {
                self.show_verdict(ANDROID_TITLE, ANDROID_ROW_NOTE);
                let context = parts.window.context();
                match android_image_here(&context.paths) {
                    Some(image) => self.choose_android(image.to_string_lossy().into_owned()),
                    None => parts.image_row.set_subtitle(ANDROID_ROW_NOTE),
                }
            }
            Pick::Import => {}
            Pick::Ubuntu => {
                self.show_verdict(kind.title(), kind.disc_note());
                let context = parts.window.context();
                match ubuntu_disc_here(&context.paths) {
                    Some(disc) => self.read_iso(disc.to_string_lossy().into_owned()),
                    None => parts.iso_row.set_subtitle(UBUNTU_DOWNLOAD),
                }
            }
            Pick::Windows | Pick::Other => {
                self.show_verdict(kind.title(), kind.disc_note());
            }
        }
    }

    /// `reason` says why this disc is only a plain VM here, if it is.
    pub(super) fn describe(&self, iso: &Iso, reason: &str) {
        let context = self.0.window.context();
        let windows = iso.kind == Kind::Windows;
        if iso.kind == Kind::Linux {
            self.show_verdict(&iso.title, ubuntu_note(&context));
            return;
        }
        let missing_driver = if windows { guest_driver(&context, &self.chosen_card()).err() } else { None };
        self.0.no_driver.set(missing_driver.is_some());
        // The maker whose installer the row asks for, when it's that driver that is missing.
        let installer_for = match missing_driver {
            Some(missing) if missing == NO_AMD_SETUP => Some(GpuMaker::Amd),
            Some(missing) if missing == NO_INTEL_SETUP => Some(GpuMaker::Intel),
            _ => None,
        };
        self.0.driver_row.show_for(installer_for.map(|maker| (maker, self.chosen_device())));
        if let Some(missing) = missing_driver {
            self.show_verdict(&iso.title, missing);
        } else if windows {
            let maker = self.chosen_choice().map_or(GpuMaker::Nvidia, |choice| choice.maker);
            // The warning is about NVIDIA's card and setup, so the start's own rule says who hears it.
            let warning = machine_gpu_warning(&context, &self.chosen_card())
                .map_or_else(String::new, |text| format!(" {text}"));
            // A build from source has no driver to add, so it says nothing about one.
            let display = DriverPackage::find(&context).map_or("", |_| DISPLAY_DRIVER_NOTE);
            let gpu = match maker {
                GpuMaker::Nvidia => "starts with GPU-PV",
                GpuMaker::Amd => AMD_NOT_FINISHED,
                GpuMaker::Intel => INTEL_NOT_FINISHED,
            };
            let said = format!("Installs by itself and {gpu}. {display}{warning}");
            self.show_verdict(&iso.title, said.trim());
        } else {
            self.show_verdict(
                &format!("{}: a plain VM", iso.title),
                format!("You install it by hand. {NO_GPU} {reason}").trim(),
            );
        }
    }

    pub(super) fn set_sizes(&self, iso: &Iso) {
        let context = self.0.window.context();
        let windows = iso.kind == Kind::Windows;
        let sizes = sizes_for_disc(iso);
        let field = if windows {
            RamField::for_gpu(&context, context.slot, MIN_RAM_GIB.into(), sizes.ram)
        } else {
            RamField::for_plain(&context, 1, sizes.ram)
        };
        let parts = &self.0;
        let cores = physical_cores(&context.cpus);
        parts.cores.adjustment().set_lower(if windows { MIN_CORES.into() } else { 1.0 });
        parts.cores.set_value(sizes.cores.min(cores).into());
        parts.ram.adjustment().set_lower(field.lower as f64);
        parts.ram.adjustment().set_upper(field.upper as f64);
        parts.ram.set_value(field.value as f64);
        parts.ram.set_sensitive(field.fits);
        parts.ram.set_subtitle(&field.subtitle);
        parts.no_room.set(!field.fits);
        let least = if windows { MIN_WINDOWS_DISK_GIB } else { MIN_PLAIN_DISK_GIB };
        parts.disk.adjustment().set_lower(least.into());
        parts.disk.set_value(sizes.disk.into());
    }

    pub(super) fn show_iso(&self, path: &str, iso: Iso) {
        let context = self.0.window.context();
        let reason = plain_reason(&context, iso.kind);
        let iso = Iso { kind: kind_offered(&context, iso.kind), ..iso };
        self.describe(&iso, reason);
        self.set_sizes(&iso);
        self.0.card.set_visible(iso.kind == Kind::Windows && self.0.cards.len() > 1);
        let suggestion = suggested_name(iso.kind, path);
        if keeps_following_the_disc(&self.0.name.text(), &self.0.suggested.borrow()) {
            self.0.name.set_text(&suggestion);
        }
        *self.0.suggested.borrow_mut() = suggestion;
        self.show_account(iso.kind);
        self.fill_recipes(iso.kind);
        self.0.access.set_visible(iso.kind == Kind::Windows);
        self.0.lean_group.set_visible(iso.kind == Kind::Windows);
        *self.0.iso.borrow_mut() = Some(iso);
        self.0.hardware.set_sensitive(true);
        self.update();
    }

    /// The account rows, for a disc that installs by itself. The name starts as the one the guest
    /// scripts have always used, and a name the user typed stays through a change of disc.
    pub(super) fn show_account(&self, kind: Kind) {
        let parts = &self.0;
        let note = match kind {
            Kind::Windows => WINDOWS_ACCOUNT_NOTE,
            Kind::Linux => LINUX_ACCOUNT_NOTE,
            Kind::Plain => {
                parts.account.set_visible(false);
                return;
            }
        };
        let typed = parts.user.text();
        let was_default = [default_user(Kind::Windows), default_user(Kind::Linux)].contains(&typed.as_str());
        if typed.is_empty() || was_default {
            parts.user.set_text(default_user(kind));
        }
        parts.account.set_description(Some(note));
        parts.account.set_visible(true);
    }

    /// Says on the row what's wrong with its text, if anything, and whether something is.
    pub(super) fn account_problems(&self) -> bool {
        let parts = &self.0;
        let Some(kind) = parts.iso.borrow().as_ref().map(|iso| iso.kind) else { return false };
        if kind == Kind::Plain {
            return false;
        }
        let name = name_problem(kind, parts.user.text().trim());
        let password = password_problem(&parts.password.text());
        mark_problem(parts.user.upcast_ref(), name.as_deref());
        mark_problem(parts.password.upcast_ref(), password.as_deref());
        name.is_some() || password.is_some()
    }

    /// The PCI address of the card chosen, empty for NVIDIA's, as a machine keeps it.
    pub(super) fn chosen_card_pci(&self) -> String {
        self.chosen_choice().map(|choice| choice.pci.clone()).unwrap_or_default()
    }

    pub(super) fn chosen_choice(&self) -> Option<&CardChoice> {
        self.0.cards.get(self.0.card.selected() as usize)
    }

    pub(super) fn chosen_device(&self) -> u32 {
        self.0.cards.get(self.0.card.selected() as usize).map_or(0, |choice| choice.device)
    }

    /// A Windows machine on the card chosen, to ask what it would need.
    pub(super) fn chosen_card(&self) -> Machine {
        let mut machine = Machine::new("", "", "", "");
        if let Some(choice) = self.chosen_choice() {
            machine.use_windows_card(choice.maker, &choice.pci);
        }
        machine
    }

    /// Another card can need another maker's driver, which may not be here.
    pub(super) fn card_changed(&self) {
        let Some(iso) = self.0.iso.borrow().clone() else { return };
        let context = self.0.window.context();
        self.describe(&iso, plain_reason(&context, iso.kind));
        self.update();
    }

    /// The recipes for a disc of this kind. With none, there is no row, and the dialog is as it was.
    pub(super) fn fill_recipes(&self, kind: Kind) {
        let parts = &self.0;
        let listing = list_for(&parts.window.context(), kind);
        let mut names = vec![NO_RECIPE.to_owned()];
        names.extend(listing.entries.iter().map(|entry| entry.recipe.name.clone()));
        let labels: Vec<&str> = names.iter().map(String::as_str).collect();
        parts.recipe_row.set_model(Some(&gtk::StringList::new(&labels)));
        parts.recipes_group.set_visible(!listing.entries.is_empty());
        parts.recipe_sized.set(false);
        *parts.recipes.borrow_mut() = listing.entries;
        parts.recipe_row.set_selected(0);
        let unread = listing.problems.len();
        let subtitle = match unread {
            0 => String::new(),
            1 => "One file in your recipes folder could not be read.".to_owned(),
            more => format!("{more} files in your recipes folder could not be read."),
        };
        parts.recipe_row.set_subtitle(&subtitle);
    }

    /// The recipe chosen, if one is.
    pub(super) fn chosen_recipe(&self) -> Option<Entry> {
        let index = self.0.recipe_row.selected() as usize;
        self.0.recipes.borrow().get(index.checked_sub(1)?).cloned()
    }

    /// The recipe's own sizes go in the rows, as far as this PC allows, and the rows are the user's to
    /// change after. Taking it off puts the disc's own sizes back.
    pub(super) fn recipe_changed(&self) {
        let parts = &self.0;
        let Some(iso) = parts.iso.borrow().clone() else { return };
        if parts.lean_from_recipe.replace(false) {
            parts.lean.set_active(false);
        }
        // Never carried from one recipe to the next: each time, the user turns it on for these folders.
        parts.skip_scanning.set_active(false);
        let named = self.chosen_recipe().is_some_and(|entry| !entry.recipe.scan_exclusions.is_empty());
        parts.skip_scanning_group.set_visible(named);
        let Some(entry) = self.chosen_recipe() else {
            parts.recipe_show.set_sensitive(false);
            parts.recipe_row.set_subtitle("");
            if parts.recipe_sized.replace(false) {
                self.set_sizes(&iso);
            }
            return;
        };
        let context = parts.window.context();
        let recipe = &entry.recipe;
        parts.recipe_show.set_sensitive(true);
        // As with the sizes, the recipe's choice goes in the row, and the row is the user's after.
        if recipe.lean && !parts.lean.is_active() {
            parts.lean.set_active(true);
            parts.lean_from_recipe.set(true);
        }
        let usual = Usual {
            cores: parts.cores.value() as u32,
            ram_gib: parts.ram.value() as u32,
            disk_gib: parts.disk.value() as u32,
        };
        let fitted = fit(&context, iso.kind, &recipe.settings, usual, self.recipe_vram_limit());
        parts.recipe_sized.set(true);
        parts.cores.set_value(fitted.cores.into());
        parts.ram.set_value(fitted.ram_gib.into());
        parts.disk.set_value(fitted.disk_gib.into());
        let origin = origin_text(entry.source, &entry.file.display().to_string());
        parts
            .recipe_row
            .set_subtitle([recipe.description.as_str(), &origin, &fitted.notes.join(" ")].join(" ").trim());
    }

    /// The most video memory the machine's card allows, for a recipe that caps it.
    pub(super) fn recipe_vram_limit(&self) -> u32 {
        max_vram_gib_for(&self.0.window.context(), &self.chosen_card())
    }

    pub(super) fn show_recipe(&self) {
        if let Some(entry) = self.chosen_recipe() {
            let text = what_it_will_run(&entry.recipe, entry.source, &entry.file.display().to_string());
            recipe_dialog::show(&self.0.dialog, &entry.recipe.name, &text);
        }
    }

    pub(super) fn update(&self) {
        let parts = &self.0;
        let ready = parts.iso.borrow().is_some()
            && !parts.name.text().trim().is_empty()
            && !self.account_problems()
            && !parts.vm_running.get()
            && !parts.no_driver.get()
            && !parts.no_room.get();
        parts.create_button.set_sensitive(ready);
    }

    pub(super) fn on_create(&self) {
        let parts = &self.0;
        // A number typed and not yet entered is only taken when its field is told to.
        for field in [&parts.cores, &parts.ram, &parts.disk] {
            field.update();
        }
        if parts.macos.get() {
            return self.create_macos();
        }
        if let Some(image) = parts.android_image.borrow().clone() {
            return self.create_android(image);
        }
        let Some(entry) = self.chosen_recipe() else { return self.create(None) };
        // A recipe of the user's own was read by nobody but them, so what it runs is shown first. The
        // app's own are shown by the row's button.
        if entry.source == Source::Yours && !entry.recipe.steps.is_empty() {
            let text = what_it_will_run(&entry.recipe, entry.source, &entry.file.display().to_string());
            let heading = entry.recipe.name.clone();
            let this = self.clone();
            return recipe_dialog::ask(&parts.dialog, &heading, &text, "Create", move || {
                this.create(Some(entry.clone()));
            });
        }
        self.create(Some(entry));
    }

    /// Makes the machine, with the recipe if one was chosen.
    pub(super) fn create(&self, entry: Option<Entry>) {
        let parts = &self.0;
        let (Some(iso), Some(path)) = (parts.iso.borrow().clone(), parts.iso_path.borrow().clone()) else {
            return;
        };
        parts.create_button.set_sensitive(false);
        let new = NewMachine {
            name: parts.name.text().to_string(),
            iso: path,
            kind: iso.kind,
            windows_disc: iso.windows_disc,
            cores: parts.cores.value() as u32,
            ram_gib: parts.ram.value() as u32,
            disk_gib: parts.disk.value() as u32,
            refresh_hz: monitor_hz(parts.window.widget()),
            user: account_name(iso.kind, parts.user.text().trim()),
            password: parts.password.text().to_string(),
            amd_gpu: (iso.kind == Kind::Windows).then(|| self.chosen_card_pci()),
            disk_place: parts.disk_place.chosen(),
            gpu_maker: self.chosen_choice().map(|choice| choice.maker),
            access: Access {
                remote_desktop: Some(parts.remote_desktop.is_active()),
                ssh: Some(parts.ssh.is_active()),
            },
        };
        let context = parts.window.context();
        // The video memory cap is the one setting here that has no row, so it comes from the recipe,
        // held to what the card allows.
        let lean = iso.kind == Kind::Windows && parts.lean.is_active();
        let skipped = match &entry {
            Some(entry) if iso.kind == Kind::Windows && parts.skip_scanning.is_active() => {
                entry.recipe.scan_exclusions.clone()
            }
            _ => Vec::new(),
        };
        let extras = entry.map_or_else(Extras::default, |entry| {
            let asked =
                SettingsAsked { vram_gib: entry.recipe.settings.vram_gib, ..SettingsAsked::default() };
            let usual = Usual { cores: new.cores, ram_gib: new.ram_gib, disk_gib: new.disk_gib };
            let vram = fit(&context, iso.kind, &asked, usual, self.recipe_vram_limit()).vram_gib;
            let file = entry.file.display().to_string();
            Extras {
                vram_gib: vram,
                recipe: Some(Chosen { source: entry.source, file, recipe: entry.recipe }),
                ..Extras::default()
            }
        });
        let extras = Extras { lean, scan_exclusions: skipped, ..extras };
        let working = context.clone();
        let changes = self.0.settings_changes.borrow().clone();
        let this = self.clone();
        in_background(
            &context,
            move || {
                create_with(&working, &new, &extras).and_then(|made| apply_changes(&working, made, &changes))
            },
            move |result| match result {
                Ok(machine) => {
                    let window = &this.0.window;
                    let action = if machine.installing { "install" } else { "start" };
                    window.add_machine(machine.clone());
                    window.launch(action, &machine, &[], None);
                    this.0.dialog.close();
                }
                Err(text) => {
                    this.0.window.problem(&text);
                    this.update();
                }
            },
        );
    }
}
