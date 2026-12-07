//! The dialog that makes a machine from an ISO. Looking inside the ISO decides what it will be. A
//! macOS machine has no ISO to look into: its installer comes from Apple.

use crate::common::{choose_file, choose_folder, in_background};
use crate::disk_place_row::DiskPlaceRow;
use crate::driver_row::DriverRow;
use crate::recipe_dialog;
use crate::rows::{bottom_bar, choice_row, number_row, row_button};
use crate::settings::SettingsDialog;
use crate::window::Window;
use adw::prelude::*;
use gtk::glib;
use guesthouse_app_core::account::{default_user, name_problem, password_problem};
use guesthouse_app_core::actions::android_card_of;
use guesthouse_app_core::android_setup::{
    ANDROID_SIZES, ANDROID_TITLE, MIN_ANDROID_DATA_GIB, NewAndroid, PLAY_NOTE, create_android,
};
use guesthouse_app_core::card_choice::{CardChoice, default_choice, windows_card_choices};
use guesthouse_app_core::defaults::{NO_GPU, account_name, sizes_for_disc, suggested_name};
use guesthouse_app_core::display::DriverPackage;
use guesthouse_app_core::downloads::{
    android_image_here, fetch_android_image, fetch_checked, ubuntu_disc, ubuntu_disc_here,
};
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::gpu_support::{kind_offered, plain_reason, read_disc, ubuntu_note};
use guesthouse_app_core::host::{RamField, physical_cores};
use guesthouse_app_core::iso::Iso;
use guesthouse_app_core::lean::what_it_does;
use guesthouse_app_core::library::{
    Extras, MAX_DISK_GIB, MIN_PLAIN_DISK_GIB, MIN_WINDOWS_DISK_GIB, NewMachine, create_with,
};
use guesthouse_app_core::machine::{Kind, MIN_CORES, MIN_RAM_GIB, Machine};
use guesthouse_app_core::machine::{SettingsChanges, settings_changes};
use guesthouse_app_core::macos_setup::{
    MACOS_SIZES, MACOS_TITLE, MIN_MACOS_DISK_GIB, NewMac, create_macos, how_it_installs,
};
use guesthouse_app_core::recipe::{
    Chosen, Entry, SettingsAsked, Source, Usual, fit, list_for, origin_text, what_it_will_run,
};
use guesthouse_app_core::remote_access::{Access, Service, ssh_problem};
use guesthouse_app_core::scan_exclusions::{self, WHAT_IT_MEANS};
use guesthouse_app_core::settings::max_vram_gib_for;
use guesthouse_app_core::setup::amd::NO_AMD_SETUP;
use guesthouse_app_core::setup::checks::machine_gpu_warning;
use guesthouse_app_core::setup::guest_driver::guest_driver;
use guesthouse_app_core::setup::intel::NO_INTEL_SETUP;
use guesthouse_app_core::tasks::no_slot_text;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

mod steps;

const DISPLAY_DRIVER_NOTE: &str =
    "Guesthouse adds its own display driver to Windows, signed with a certificate made on this machine.";
const WINDOWS_ACCOUNT_NOTE: &str = "Windows signs in by itself. The password is for permission prompts, Remote \
                                    Desktop and SSH. Leave it empty for a random one, kept in the machine's \
                                    folder.";
const LINUX_ACCOUNT_NOTE: &str = "For a console login if the desktop won't start. Leave the password empty for a \
                                  random one, kept in the machine's folder.";
const DISK_NOTE: &str = "The most it can hold. Its file starts small and grows as the guest fills it.";
const ACCESS_NOTE: &str = "Only a port forward from this PC reaches them, whatever the network. The machine's \
                           settings can change them later.";
const REMOTE_DESKTOP_NOTE: &str = "Windows' own, on guest port 3389. Sign in with the account above.";
const SSH_NOTE: &str = "OpenSSH Server on guest port 22, for the account above. Your public keys from ~/.ssh go \
                        in too.";
const NO_RECIPE: &str = "Nothing extra";
const LEAN_TITLE: &str = "Lean Windows";
const SKIP_SCANNING_TITLE: &str = "Leave Folders Out of Virus Scanning";
const LEAN_NOTE: &str = "Leaves out apps Windows adds for every account, and keeps some programs from running in \
                         the background. Show lists all of it, and what it leaves alone.";
const RECIPE_NOTE: &str = "A recipe sets a few of the machine's settings and gives it software once it is installed. \
                           Nothing runs in the machine until it is.";
const WIDTH: i32 = 520;
const HEIGHT: i32 = 720;
const NOTE_MARGIN: i32 = 12;
const CARD_TITLE: &str = "Card";
const PREVIEW: &str = "Preview";
const MACOS_NAME: &str = "macOS";
const ANDROID_ROW_NOTE: &str = "Download Guesthouse's Android, about 1.4 GB, or choose an image of your own.";
const NO_DISC_YET: &str = "None chosen yet.";
const UBUNTU_DOWNLOAD: &str = "Download Ubuntu Server 26.04 from Ubuntu, about 3 GB, or choose your own.";
/// What a draft's files are called, so its settings show what a machine of its kind has.
const DRAFT_MARK: &str = "draft";
const DETAILS: &str = "details";
const HEADING_SPACING: i32 = 4;
const HEADING_MARGIN: i32 = 12;
const GROUP_SPACING: i32 = 18;
const PAGE_WIDTH: i32 = 560;
const CARD_SPACING: i32 = 10;
const CARD_ICON_SIZE: i32 = 32;
const ANDROID_NAME: &str = "Android";
const ANDROID_DISK_NOTE: &str =
    "For Android's apps and their data. Its file starts small and grows as they fill it.";
/// Said plainly until a guest on an AMD card has drawn with it.
const AMD_NOT_FINISHED: &str = "starts on the AMD card. GPU-PV on AMD is not finished, so Windows may have no \
                                GPU there yet";
/// Said plainly, as one card has drawn Windows' desktop and the rest are untried.
const INTEL_NOT_FINISHED: &str = "starts on the Intel card. Intel support is experimental: the card draws Windows' \
                                  desktop on an Arc B580, and other cards are untried";
const CARD_NOTE: &str = "Windows is installed for this card's maker. It can move to another card of the same maker \
                         later, but not to another maker's.";

struct Parts {
    window: Window,
    dialog: adw::Dialog,
    create_button: gtk::Button,
    iso_row: adw::ActionRow,
    /// Fetches Ubuntu's disc, for an Ubuntu machine, in place of choosing one.
    download: gtk::Button,
    /// The Android image, in the disc's place for an Android machine.
    image_row: adw::ActionRow,
    android_download: gtk::Button,
    /// Play services through microG, for Android.
    play: adw::SwitchRow,
    /// What was changed there, applied to the machine once it's made.
    settings_changes: RefCell<SettingsChanges>,
    /// The group with the disc or image, which macOS has no need of.
    disc: adw::PreferencesGroup,
    /// The two steps: what the machine runs, then its details.
    navigation: adw::NavigationView,
    details: adw::NavigationPage,
    /// Whether macOS was chosen, and not a disc.
    macos: Cell<bool>,
    /// The Android image chosen in place of a disc.
    android_image: RefCell<Option<String>>,
    /// What the chosen disc or system makes, as the details' heading and the line under it.
    verdict_title: gtk::Label,
    verdict_text: gtk::Label,
    hardware: adw::PreferencesGroup,
    name: adw::EntryRow,
    account: adw::PreferencesGroup,
    user: adw::EntryRow,
    password: adw::PasswordEntryRow,
    /// Remote Desktop and SSH, for a Windows machine.
    access: adw::PreferencesGroup,
    remote_desktop: adw::SwitchRow,
    ssh: adw::SwitchRow,
    /// Lean Windows, for a Windows machine. Off unless the user or the chosen recipe turns it on.
    lean_group: adw::PreferencesGroup,
    lean: adw::SwitchRow,
    /// The switch is on because the recipe turned it on, and goes off with the recipe.
    lean_from_recipe: Cell<bool>,
    /// Folders the chosen recipe names for Defender to leave out. There only when it names some, and
    /// off whatever the recipe says, as only the user turns it on.
    skip_scanning_group: adw::PreferencesGroup,
    skip_scanning: adw::SwitchRow,
    cores: adw::SpinRow,
    ram: adw::SpinRow,
    disk: adw::SpinRow,
    disk_place: DiskPlaceRow,
    /// Which card a Windows machine runs on, there only when this PC has more than one to choose.
    card: adw::ComboRow,
    cards: Vec<CardChoice>,
    driver_row: DriverRow,
    /// What the machine is for, there only when a recipe exists for the disc's kind.
    recipes_group: adw::PreferencesGroup,
    recipe_row: adw::ComboRow,
    recipe_show: gtk::Button,
    /// The recipes behind the row's choices after "Nothing extra", for the disc's kind.
    recipes: RefCell<Vec<Entry>>,
    /// The sizes are a recipe's, and go back to the disc's own when it is taken off.
    recipe_sized: Cell<bool>,
    note: gtk::Label,
    iso_path: RefCell<Option<String>>,
    iso: RefCell<Option<Iso>>,
    /// The name last offered, to tell it from one the user typed.
    suggested: RefCell<String>,
    no_driver: Cell<bool>,
    /// This PC can't give the machine the RAM it needs, which the RAM setting says.
    no_room: Cell<bool>,
    vm_running: Cell<bool>,
}

/// A name the user typed stays when they choose another disc. One this dialog offered goes with its
/// disc, or a machine ends up named after the disc they changed their mind about.
fn keeps_following_the_disc(name: &str, suggested: &str) -> bool {
    name.is_empty() || name == suggested
}

#[derive(Clone)]
pub struct NewMachineDialog(Rc<Parts>);

/// A row with a problem says so, in red and in its tooltip.
fn mark_problem(row: &gtk::Widget, problem: Option<&str>) {
    if problem.is_some() {
        row.add_css_class("error");
    } else {
        row.remove_css_class("error");
    }
    row.set_tooltip_text(problem);
}

fn hardware_row(group: &adw::PreferencesGroup, title: &str, lowest: f64, highest: f64) -> adw::SpinRow {
    let row = number_row(title, lowest, lowest, highest);
    group.add(&row);
    row
}

/// The machine as made, with the settings chosen before it was made applied and saved.
fn apply_changes(
    context: &guesthouse_app_core::context::Context,
    made: Machine,
    changes: &SettingsChanges,
) -> guesthouse_app_core::failure::Result<Machine> {
    if changes.is_empty() {
        return Ok(made);
    }
    let changed = made.with_changes(changes)?;
    changed.save(context)?;
    Ok(changed)
}

/// What the first step offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    Windows,
    Ubuntu,
    Android,
    Macos,
    Other,
    Import,
}

impl Pick {
    const ALL: [Pick; 6] =
        [Self::Windows, Self::Ubuntu, Self::Android, Self::Macos, Self::Other, Self::Import];

    fn title(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Ubuntu => "Ubuntu",
            Self::Android => ANDROID_TITLE,
            Self::Macos => MACOS_NAME,
            Self::Other => "Another System",
            Self::Import => "Import",
        }
    }

    fn note(self) -> &'static str {
        match self {
            Self::Windows => "With the GPU. From a Windows disc.",
            Self::Ubuntu => "Installs itself, with the GPU.",
            Self::Android => "Its own image. Play services if you want them.",
            Self::Macos => "Apple's installer is downloaded.",
            Self::Other => "Any disc, installed by hand.",
            Self::Import => "A machine exported from Guesthouse.",
        }
    }

    /// What the details say before a disc is chosen.
    fn disc_note(self) -> &'static str {
        match self {
            Self::Windows => "Choose a Windows 10 or 11 disc. Its edition and language are read from it.",
            Self::Ubuntu => "It installs with no hands, and gets the GPU.",
            _ => "Choose the disc to install from. A system Guesthouse doesn't know runs on the CPU.",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Windows => crate::application::own_icon::WINDOW,
            Self::Ubuntu => crate::application::own_icon::TERMINAL,
            Self::Android => crate::application::own_icon::PHONE,
            Self::Macos => crate::application::own_icon::DISPLAY,
            Self::Other => crate::application::own_icon::DISC,
            Self::Import => crate::application::own_icon::IMPORT,
        }
    }

    fn preview(self) -> bool {
        matches!(self, Self::Android | Self::Macos)
    }
}

/// One choice of the first step: its icon, name and one line, with a mark for a preview.
fn kind_card(pick: Pick) -> gtk::Button {
    let column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).build();
    let icon = gtk::Image::builder()
        .icon_name(pick.icon())
        .pixel_size(CARD_ICON_SIZE)
        .halign(gtk::Align::Start)
        .build();
    column.append(&icon);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let title = gtk::Label::builder().label(pick.title()).xalign(0.0).build();
    title.add_css_class("heading");
    top.append(&title);
    if pick.preview() {
        let preview = gtk::Label::new(Some(PREVIEW));
        preview.add_css_class("preview-tag");
        preview.add_css_class("caption-heading");
        top.append(&preview);
    }
    column.append(&top);
    let note = gtk::Label::builder().label(pick.note()).xalign(0.0).wrap(true).max_width_chars(18).build();
    note.add_css_class("dim-label");
    note.add_css_class("caption");
    column.append(&note);
    let button = gtk::Button::builder().child(&column).build();
    button.add_css_class("kind-card");
    button
}

/// The first step: a grid of what a machine can run, and the buttons each answers to.
fn kind_page(cancel: &gtk::Button) -> (adw::NavigationPage, Vec<(Pick, gtk::Button)>) {
    let grid = gtk::Grid::builder()
        .column_spacing(CARD_SPACING)
        .row_spacing(CARD_SPACING)
        .column_homogeneous(true)
        .margin_top(HEADING_MARGIN)
        .margin_bottom(HEADING_MARGIN)
        .margin_start(HEADING_MARGIN * 2)
        .margin_end(HEADING_MARGIN * 2)
        .build();
    let mut buttons = Vec::new();
    for (at, pick) in Pick::ALL.into_iter().enumerate() {
        let card = kind_card(pick);
        grid.attach(&card, (at % 2) as i32, (at / 2) as i32, 1, 1);
        buttons.push((pick, card));
    }
    let title = gtk::Label::builder()
        .label("New Machine")
        .xalign(0.0)
        .margin_top(HEADING_MARGIN)
        .margin_start(HEADING_MARGIN * 2)
        .build();
    title.add_css_class("page-title");
    let lead = gtk::Label::builder()
        .label("Choose what it will run.")
        .xalign(0.0)
        .margin_start(HEADING_MARGIN * 2)
        .build();
    lead.add_css_class("dim-label");
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.append(&title);
    column.append(&lead);
    column.append(&grid);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
    toolbar.set_content(Some(&gtk::ScrolledWindow::builder().child(&column).vexpand(true).build()));
    toolbar.add_bottom_bar(&bottom_bar(&[cancel]));
    (adw::NavigationPage::builder().title("New Machine").child(&toolbar).build(), buttons)
}

impl NewMachineDialog {
    pub fn new(window: &Window) -> Self {
        let context = window.context();
        let create_button = gtk::Button::builder().label("Create").sensitive(false).build();
        create_button.add_css_class("suggested-action");
        let cancel = gtk::Button::with_label("Cancel");
        let cancel_choice = gtk::Button::with_label("Cancel");
        let header = adw::HeaderBar::builder().show_title(false).build();
        // One column that scrolls whole, heading and all, so there's no scroller inside the dialog.
        let page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(GROUP_SPACING)
            .margin_top(HEADING_MARGIN)
            .margin_bottom(HEADING_MARGIN * 2)
            .margin_start(HEADING_MARGIN)
            .margin_end(HEADING_MARGIN)
            .build();
        let disc = adw::PreferencesGroup::new();
        page.append(&disc);
        let iso_row = adw::ActionRow::builder().title("Disc").subtitle(NO_DISC_YET).build();
        let download = row_button("Download");
        download.set_visible(false);
        iso_row.add_suffix(&download);
        let choose = row_button("Choose");
        iso_row.add_suffix(&choose);
        disc.add(&iso_row);
        let image_row =
            adw::ActionRow::builder().title("Image").subtitle(ANDROID_ROW_NOTE).visible(false).build();
        let android_download = row_button("Download");
        image_row.add_suffix(&android_download);
        let choose_android = row_button("Choose");
        image_row.add_suffix(&choose_android);
        disc.add(&image_row);
        let play = adw::SwitchRow::builder()
            .title("Play Services")
            .subtitle("Through microG, open source")
            .visible(false)
            .build();
        crate::rows::explain(&play, PLAY_NOTE);
        disc.add(&play);
        let verdict_title = gtk::Label::builder().xalign(0.0).wrap(true).build();
        verdict_title.add_css_class("page-title");
        let verdict_text = gtk::Label::builder().xalign(0.0).wrap(true).build();
        verdict_text.add_css_class("dim-label");
        let hardware = adw::PreferencesGroup::new();
        hardware.set_sensitive(false);
        page.append(&hardware);
        let name = adw::EntryRow::builder().title("Name").build();
        hardware.add(&name);
        let cores = hardware_row(&hardware, "Cores", 1.0, physical_cores(&context.cpus).max(1).into());
        let ram = hardware_row(&hardware, "RAM in GiB", 1.0, 1.0);
        let disk = hardware_row(&hardware, "Disk in GiB", MIN_PLAIN_DISK_GIB.into(), MAX_DISK_GIB.into());
        disk.set_subtitle(DISK_NOTE);
        let disk_place = DiskPlaceRow::new(window, &hardware);
        let all_settings = adw::ActionRow::builder()
            .title("All Settings")
            .subtitle("Display, network, sharing and more")
            .build();
        let open_settings = row_button("Open");
        all_settings.add_suffix(&open_settings);
        hardware.add(&all_settings);
        let account = adw::PreferencesGroup::builder().title("Account").visible(false).build();
        page.append(&account);
        let user = adw::EntryRow::builder().title("User name").build();
        account.add(&user);
        let password = adw::PasswordEntryRow::builder().title("Password").build();
        account.add(&password);
        let access = adw::PreferencesGroup::builder()
            .title("Remote Access")
            .description(ACCESS_NOTE)
            .visible(false)
            .build();
        page.append(&access);
        let remote_desktop = adw::SwitchRow::builder()
            .title(Service::RemoteDesktop.name())
            .subtitle(REMOTE_DESKTOP_NOTE)
            .active(Access::NEW.is_on(Service::RemoteDesktop))
            .build();
        access.add(&remote_desktop);
        // A build without OpenSSH's installer can't give a guest SSH, and says so rather than fail later.
        let no_openssh = ssh_problem(&context);
        let ssh = adw::SwitchRow::builder()
            .title(Service::Ssh.name())
            .subtitle(no_openssh.unwrap_or(SSH_NOTE))
            .active(Access::NEW.is_on(Service::Ssh) && no_openssh.is_none())
            .sensitive(no_openssh.is_none())
            .build();
        access.add(&ssh);
        let lean_group = adw::PreferencesGroup::builder().visible(false).build();
        page.append(&lean_group);
        let lean = adw::SwitchRow::builder().title(LEAN_TITLE).subtitle(LEAN_NOTE).build();
        let lean_show = row_button("Show");
        lean.add_suffix(&lean_show);
        lean_group.add(&lean);
        let skip_scanning_group = adw::PreferencesGroup::builder().visible(false).build();
        page.append(&skip_scanning_group);
        let skip_scanning = adw::SwitchRow::builder()
            .title(SKIP_SCANNING_TITLE)
            .subtitle(WHAT_IT_MEANS)
            .subtitle_lines(0)
            .build();
        let skip_scanning_show = row_button("Show");
        skip_scanning.add_suffix(&skip_scanning_show);
        skip_scanning_group.add(&skip_scanning);
        let cards = windows_card_choices(&context);
        let labels: Vec<&str> = cards.iter().map(|choice| choice.label.as_str()).collect();
        let card = choice_row(CARD_TITLE, &labels);
        card.set_subtitle(CARD_NOTE);
        card.set_selected(default_choice(&context, &cards) as u32);
        card.set_visible(false);
        hardware.add(&card);
        let driver_row = DriverRow::new(window, &hardware);
        let recipes_group = adw::PreferencesGroup::builder().description(RECIPE_NOTE).visible(false).build();
        page.append(&recipes_group);
        let recipe_row = choice_row("Set up for", &[NO_RECIPE]);
        let recipe_show = row_button("Show");
        recipe_show.set_sensitive(false);
        recipe_row.add_suffix(&recipe_show);
        recipes_group.add(&recipe_row);
        let note = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .margin_start(NOTE_MARGIN)
            .margin_end(NOTE_MARGIN)
            .margin_bottom(NOTE_MARGIN)
            .build();
        note.add_css_class("dim-label");
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let heading = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(HEADING_SPACING)
            .margin_top(HEADING_MARGIN)
            .margin_start(HEADING_MARGIN * 2)
            .margin_end(HEADING_MARGIN * 2)
            .build();
        heading.append(&verdict_title);
        heading.append(&verdict_text);
        let scrolled = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scrolled.append(&heading);
        scrolled.append(&adw::Clamp::builder().child(&page).maximum_size(PAGE_WIDTH).build());
        let scroller = gtk::ScrolledWindow::builder()
            .child(&scrolled)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        column.append(&scroller);
        // Only there when it has something to say, so it leaves no gap above the buttons.
        note.set_visible(false);
        column.append(&note);
        let toolbar = adw::ToolbarView::new();
        toolbar.set_content(Some(&column));
        toolbar.add_top_bar(&header);
        toolbar.add_bottom_bar(&bottom_bar(&[&cancel, &create_button]));
        let details = adw::NavigationPage::builder().title("Details").tag(DETAILS).child(&toolbar).build();
        let (start, kinds) = kind_page(&cancel_choice);
        let navigation = adw::NavigationView::new();
        navigation.replace(&[start]);
        let dialog = adw::Dialog::builder()
            .title("New Machine")
            .content_width(WIDTH)
            .content_height(HEIGHT)
            .child(&navigation)
            .build();
        let this = Self(Rc::new(Parts {
            window: window.clone(),
            dialog,
            create_button,
            iso_row,
            download: download.clone(),
            image_row,
            android_download: android_download.clone(),
            play,
            settings_changes: RefCell::default(),
            disc,
            navigation,
            details,
            macos: Cell::new(false),
            android_image: RefCell::default(),
            verdict_title,
            verdict_text,
            hardware,
            name,
            account,
            user,
            password,
            access,
            remote_desktop,
            ssh,
            lean_group,
            lean,
            lean_from_recipe: Cell::new(false),
            skip_scanning_group,
            skip_scanning,
            cores,
            ram,
            disk,
            disk_place,
            card,
            cards,
            driver_row,
            recipes_group,
            recipe_row,
            recipe_show,
            recipes: RefCell::default(),
            recipe_sized: Cell::new(false),
            note,
            iso_path: RefCell::default(),
            iso: RefCell::default(),
            suggested: RefCell::default(),
            no_driver: Cell::new(false),
            no_room: Cell::new(false),
            vm_running: Cell::new(false),
        }));
        this.set_vm_running(window.vm_running());
        this.connect(&cancel, &choose);
        let dialog = this.0.dialog.clone();
        lean_show.connect_clicked(move |_| recipe_dialog::show(&dialog, LEAN_TITLE, &what_it_does()));
        let handle = this.clone();
        skip_scanning_show.connect_clicked(move |_| {
            if let Some(entry) = handle.chosen_recipe() {
                let text = scan_exclusions::what_it_does(&entry.recipe.scan_exclusions);
                recipe_dialog::show(&handle.0.dialog, SKIP_SCANNING_TITLE, &text);
            }
        });
        let handle = this.clone();
        choose_android.connect_clicked(move |_| handle.on_choose_android());
        let handle = this.clone();
        android_download.connect_clicked(move |_| handle.download_android());
        let handle = this.clone();
        open_settings.connect_clicked(move |_| handle.open_all_settings());
        let handle = this.clone();
        download.connect_clicked(move |_| handle.download_ubuntu());
        let dialog = this.0.dialog.clone();
        cancel_choice.connect_clicked(move |_| {
            dialog.close();
        });
        for (kind, button) in kinds {
            let handle = this.clone();
            button.connect_clicked(move |_| handle.pick(kind));
        }
        this
    }

    fn connect(&self, cancel: &gtk::Button, choose: &gtk::Button) {
        let this = self.clone();
        self.0.name.connect_changed(move |_| this.update());
        let this = self.clone();
        self.0.user.connect_changed(move |_| this.update());
        let this = self.clone();
        self.0.password.connect_changed(move |_| this.update());
        let dialog = self.0.dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
        let this = self.clone();
        choose.connect_clicked(move |_| this.on_choose());
        let this = self.clone();
        self.0.create_button.connect_clicked(move |_| this.on_create());
        let this = self.clone();
        self.0.card.connect_selected_notify(move |_| this.card_changed());
        let this = self.clone();
        self.0.recipe_row.connect_selected_notify(move |_| this.recipe_changed());
        let this = self.clone();
        self.0.recipe_show.connect_clicked(move |_| this.show_recipe());
        let this = self.clone();
        self.0.driver_row.connect_ready(move || this.card_changed());
        let window = self.0.window.clone();
        let driver_row = self.0.driver_row.clone();
        self.0.dialog.connect_closed(move |_| {
            driver_row.stop();
            window.new_machine_closed();
        });
    }

    pub fn present(&self) {
        self.0.dialog.present(Some(self.0.window.widget()));
    }

    pub fn set_vm_running(&self, running: bool) {
        self.0.vm_running.set(running);
        let note = if running {
            format!("{} Shut one down first.", no_slot_text(&self.0.window.context()))
        } else {
            String::new()
        };
        self.0.note.set_visible(!note.is_empty());
        self.0.note.set_label(&note);
        self.update();
    }

    fn on_choose(&self) {
        let window = self.0.window.clone();
        let failing = window.clone();
        let this = self.clone();
        choose_file(
            window.widget(),
            "Choose an ISO",
            "Disc images",
            "iso",
            move |path| this.read_iso(path),
            move |text| failing.problem(&text),
        );
    }
}

/// The refresh rate of the monitor a window is on, in whole Hz. GTK gives it in thousandths, as a
/// monitor runs at 59.94 Hz or 143.98 Hz as often as at a round number.
fn monitor_hz(window: &impl IsA<gtk::Widget>) -> Option<u32> {
    let surface = window.native()?.surface()?;
    let monitor = surface.display().monitor_at_surface(&surface)?;
    let millihertz = u32::try_from(monitor.refresh_rate()).ok()?;
    Some((millihertz + 500) / 1000).filter(|hz| *hz > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suggested_name_goes_with_its_disc() {
        assert!(keeps_following_the_disc("", ""));
        assert!(keeps_following_the_disc("win11-eval", "win11-eval"));
    }

    #[test]
    fn a_typed_name_stays() {
        assert!(!keeps_following_the_disc("My VM", "win11-eval"));
        assert!(!keeps_following_the_disc("My VM", ""));
    }
}
