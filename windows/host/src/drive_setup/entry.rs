//! The one-time boot entry that runs Guesthouse's setup in a drive machine's system (owner,
//! 2026-12-05: "one time boot entry is approved"): how its loader boots it, read from the EFI
//! partition, and the text written there. The kernel command line is the system's own with
//! `systemd.run=` added, which runs `guesthouse/setup-boot.sh` from the EFI partition and powers the
//! machine off after. That script first takes every change listed in `guesthouse/esp-undo` back, so
//! the boot after is the system's own even if nothing else runs; the host takes them back too.

use super::check::{EspTree, Fs, FsFacts, NoBoot, PartFacts};
use guesthouse_control::Support;

/// The entry's file, which systemd-boot names it by.
pub const SYSTEMD_BOOT_ENTRY: &str = "loader/entries/guesthouse-setup.conf";
pub const LOADER_CONF: &str = "loader/loader.conf";
/// The script the entry runs, on the EFI partition.
pub const BOOTSTRAP: &str = "guesthouse/setup-boot.sh";
/// What was changed on the EFI partition, a line each: `restore PATH` (its original is
/// `PATH.before-guesthouse`) or `remove PATH`.
pub const ESP_UNDO: &str = "guesthouse/esp-undo";
/// What an original file is kept as beside the one written in its place.
pub const BEFORE: &str = ".before-guesthouse";
const TITLE: &str = "Guesthouse setup (one time)";
/// After the setup, the machine powers off whether it worked or not: the host reads how it went
/// from the setup's disk.
const ACTIONS: &str = "systemd.run_success_action=poweroff systemd.run_failure_action=poweroff";
/// Words of the system's own command line left out of the setup's boot: one that picks a target
/// stops `systemd.run=` from running, and a quiet boot hides the setup's progress.
const LEFT_OUT: [&str; 4] = ["systemd.unit=", "quiet", "splash", "rhgb"];

/// How the one-time boot is booted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Boot {
    SystemdBoot(SystemdBootPlan),
    Grub(GrubPlan),
}

/// A systemd-boot entry made from the system's default one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdBootPlan {
    /// The default entry's file, which this copies.
    pub from: String,
    pub linux: String,
    pub initrds: Vec<String>,
    pub options: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrubPlan {
    /// The distribution's small grub.cfg on the EFI partition (`EFI/ubuntu/grub.cfg`), which finds
    /// its /boot by UUID and reads GRUB's real settings from there. It's put aside for one that
    /// boots the setup straight from that /boot.
    Stub {
        path: String,
        /// Its `search` line, as it is, which sets `variable` to the device /boot is on.
        search: String,
        variable: String,
        /// Where /boot's files are in that file system: `/boot`, or empty for a /boot of its own.
        boot_dir: String,
        boot_uuid: String,
        /// The root's UUID, file system and btrfs subvolume, once the root is known.
        root_uuid: Option<String>,
        root_fs: Option<Fs>,
        subvolume: Option<String>,
        family_fedora: bool,
    },
    /// GRUB's own settings on the EFI partition (`grub/grub.cfg`, the partition being /boot): put
    /// aside for ones that boot its first entry with the setup added.
    OnEsp { path: String, body: Vec<String> },
}

impl Boot {
    pub fn loader_words(&self) -> &'static str {
        match self {
            Boot::SystemdBoot(_) => "systemd-boot",
            Boot::Grub(_) => "GRUB",
        }
    }

    /// The system's own kernel command line, where the EFI partition holds it.
    pub fn options(&self) -> Option<String> {
        match self {
            Boot::SystemdBoot(plan) => Some(plan.options.clone()),
            Boot::Grub(GrubPlan::OnEsp { body, .. }) => {
                body.iter().find_map(|line| linux_line(line).map(|(_, options)| options.to_owned()))
            }
            Boot::Grub(GrubPlan::Stub { .. }) => None,
        }
    }

    /// The UUID of a /boot of its own, which isn't the root.
    pub fn separate_boot(&self) -> Option<&str> {
        match self {
            Boot::Grub(GrubPlan::Stub { boot_dir, boot_uuid, .. }) if boot_dir.is_empty() => Some(boot_uuid),
            _ => None,
        }
    }

    /// With what's known of the root, where the entry needs it.
    pub fn with_root(self, fs: Option<&FsFacts>) -> Boot {
        match self {
            Boot::Grub(GrubPlan::Stub {
                path, search, variable, boot_dir, boot_uuid, family_fedora, ..
            }) => {
                let root_uuid = fs.map(|fs| fs.uuid.clone()).filter(|uuid| !uuid.is_empty());
                let root_fs = fs.map(|fs| fs.kind.clone());
                let subvolume = subvolume_of(&boot_dir, root_fs.as_ref(), family_fedora);
                Boot::Grub(GrubPlan::Stub {
                    path,
                    search,
                    variable,
                    boot_dir,
                    boot_uuid,
                    root_uuid,
                    root_fs,
                    subvolume,
                    family_fedora,
                })
            }
            other => other,
        }
    }
}

/// The btrfs subvolume the root is mounted from: the first part of /boot's path when /boot is in
/// one (`/@/boot`), or Fedora's `root` beside a /boot of its own; otherwise the default.
fn subvolume_of(boot_dir: &str, root_fs: Option<&Fs>, fedora: bool) -> Option<String> {
    if root_fs != Some(&Fs::Btrfs) {
        return None;
    }
    if let Some(rest) = boot_dir.strip_prefix('/')
        && let Some((first, _)) = rest.split_once('/')
        && first != "boot"
    {
        return Some(first.to_owned());
    }
    (boot_dir.is_empty() && fedora).then(|| "root".to_owned())
}

/// A `linux` line's kernel and command line.
fn linux_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.trim().strip_prefix("linux")?;
    let rest = rest.strip_prefix("efi").unwrap_or(rest);
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let rest = rest.trim_start();
    Some(rest.split_once([' ', '\t']).map_or((rest, ""), |(kernel, options)| (kernel, options.trim())))
}

/// A systemd-boot entry's keys and values; `initrd` and `options` may come more than once.
fn entry_fields(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let (key, value) = line.split_once([' ', '\t'])?;
            Some((key.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

/// loader.conf's `default`, which may hold `*` and `?`.
fn default_pattern(loader_conf: &str) -> Option<String> {
    entry_fields(loader_conf).into_iter().rev().find(|(key, _)| key == "default").map(|(_, value)| value)
}

/// Whether `name` matches systemd-boot's glob `pattern`.
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob(&pattern[1..], name) || (!name.is_empty() && glob(pattern, &name[1..])),
        (Some(b'?'), Some(_)) => glob(&pattern[1..], &name[1..]),
        (Some(p), Some(n)) if p.eq_ignore_ascii_case(n) => glob(&pattern[1..], &name[1..]),
        _ => false,
    }
}

/// The system's own boot, which the setup's copies: its loader's default entry, or its first that
/// isn't a fallback or a rescue. Also that entry's title, which may name the distribution.
pub fn boot_of(esp: &EspTree, parts: &[PartFacts]) -> Result<(Boot, String), NoBoot> {
    let mut entries: Vec<&str> = esp
        .in_folder("loader/entries")
        .filter(|path| path.to_ascii_lowercase().ends_with(".conf"))
        .filter(|path| !path.eq_ignore_ascii_case(SYSTEMD_BOOT_ENTRY))
        .collect();
    entries.sort();
    if !entries.is_empty() {
        let pattern = esp.text(LOADER_CONF).and_then(default_pattern);
        let name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();
        let chosen = pattern
            .and_then(|pattern| {
                entries.iter().find(|path| {
                    let file = name(path);
                    glob(pattern.as_bytes(), file.as_bytes())
                        || glob(pattern.as_bytes(), file.trim_end_matches(".conf").as_bytes())
                })
            })
            .or_else(|| {
                entries.iter().find(|path| {
                    let lower = path.to_ascii_lowercase();
                    !lower.contains("fallback") && !lower.contains("rescue")
                })
            })
            .unwrap_or(&entries[0]);
        return systemd_boot_plan(esp, chosen);
    }
    if esp.in_folder("EFI/Linux").any(|path| path.to_ascii_lowercase().ends_with(".efi")) {
        return Err(NoBoot {
            loader: "systemd-boot",
            support: Support::Unknown,
            reason: "Its kernels are unified images (EFI/Linux), which the one-time entry can't add the setup to yet."
                .into(),
        });
    }
    for path in ["grub/grub.cfg", "boot/grub/grub.cfg", "grub2/grub.cfg"] {
        if let Some(text) = esp.text(path) {
            let (title, body) = first_menu_entry(text);
            if body.iter().any(|line| linux_line(line).is_some()) {
                let path = esp.find(path).unwrap_or(path).to_owned();
                return Ok((Boot::Grub(GrubPlan::OnEsp { path, body: with_fallback(esp, body) }), title));
            }
        }
    }
    let stubs: Vec<&str> = esp
        .efi_folders()
        .iter()
        .filter_map(|folder| esp.find(&format!("EFI/{folder}/grub.cfg")))
        .filter(|path| !path.to_ascii_lowercase().starts_with("efi/boot/"))
        .collect();
    for path in stubs {
        if let Some(plan) = esp.text(path).and_then(|text| stub_plan(path, text, parts)) {
            let folder = path.split('/').nth(1).unwrap_or_default().to_owned();
            return Ok((Boot::Grub(plan), folder));
        }
    }
    let grub = esp.efi_folders().iter().any(|folder| {
        esp.in_folder(&format!("EFI/{folder}")).any(|path| path.to_ascii_lowercase().ends_with("grubx64.efi"))
    });
    Err(if grub {
        NoBoot {
            loader: "GRUB",
            support: Support::NotSupported,
            reason: "GRUB's settings are on the system's own partition, which Windows can't write, and not on its EFI partition, where Guesthouse puts its one-time entry.".into(),
        }
    } else {
        NoBoot {
            loader: "",
            support: Support::NotSupported,
            reason: "Its EFI partition has no systemd-boot entries and no GRUB settings Guesthouse knows."
                .into(),
        }
    })
}

fn systemd_boot_plan(esp: &EspTree, path: &str) -> Result<(Boot, String), NoBoot> {
    let fields = entry_fields(esp.text(path).unwrap_or_default());
    let all = |key: &str| fields.iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone()).collect::<Vec<_>>();
    let title = all("title").into_iter().next().unwrap_or_default();
    let Some(linux) = all("linux").into_iter().next() else {
        return Err(NoBoot {
            loader: "systemd-boot",
            support: Support::Unknown,
            reason: format!(
                "Its default entry ({path}) starts a unified image, which the one-time entry can't add the setup to yet."
            ),
        });
    };
    let initrds = all("initrd").iter().map(|initrd| fallback_of(esp, initrd)).collect();
    let options = all("options").join(" ");
    Ok((Boot::SystemdBoot(SystemdBootPlan { from: path.to_owned(), linux, initrds, options }), title))
}

/// Arch's fallback image in place of its default one, when it's there: it has every driver, Hyper-V's
/// included, which the default one made for this machine's own hardware may not.
fn fallback_of(esp: &EspTree, initrd: &str) -> String {
    let Some(stem) = initrd.strip_suffix(".img").filter(|stem| stem.contains("initramfs-")) else {
        return initrd.to_owned();
    };
    if stem.ends_with("-fallback") {
        return initrd.to_owned();
    }
    let fallback = format!("{stem}-fallback.img");
    if esp.find(fallback.trim_start_matches('/')).is_some() { fallback } else { initrd.to_owned() }
}

fn with_fallback(esp: &EspTree, body: Vec<String>) -> Vec<String> {
    body.into_iter()
        .map(|line| {
            let trimmed = line.trim_start();
            match trimmed.strip_prefix("initrd").filter(|rest| rest.starts_with([' ', '\t'])) {
                Some(rest) => {
                    let images: Vec<String> =
                        rest.split_whitespace().map(|image| fallback_of(esp, image)).collect();
                    format!("{}initrd {}", &line[..line.len() - trimmed.len()], images.join(" "))
                }
                None => line,
            }
        })
        .collect()
}

/// The title of grub.cfg's first `menuentry 'TITLE' ... { ... }` and the lines inside it.
fn first_menu_entry(text: &str) -> (String, Vec<String>) {
    let mut lines = text.lines();
    let Some(opening) = lines
        .by_ref()
        .find(|line| line.trim_start().starts_with("menuentry ") && line.trim_end().ends_with('{'))
    else {
        return (String::new(), Vec::new());
    };
    let title = opening.split(['\'', '"']).nth(1).unwrap_or_default().to_owned();
    let mut depth = 1;
    let mut body = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.ends_with('{') {
            depth += 1;
        } else if trimmed.starts_with('}') {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
        body.push(line.to_owned());
    }
    (title, body)
}

/// A distribution's small grub.cfg: its `search ... --fs-uuid` line and `set prefix=` line.
fn stub_plan(path: &str, text: &str, parts: &[PartFacts]) -> Option<GrubPlan> {
    let search = text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("search") && (line.contains("fs-uuid") || line.contains("fs_uuid")))?;
    let words: Vec<&str> = search.split_whitespace().collect();
    let (uuid, variable) = if words[0] == "search.fs_uuid" {
        (words.get(1)?.to_string(), words.get(2).copied().unwrap_or("root").to_owned())
    } else {
        let variable = words.iter().find_map(|word| word.strip_prefix("--set=")).unwrap_or("root").to_owned();
        let uuid = words[1..].iter().rev().find(|word| !word.starts_with('-'))?.to_string();
        (uuid, variable)
    };
    let prefix = text.lines().map(str::trim).find_map(|line| line.strip_prefix("set prefix="))?;
    let prefix: String = prefix.chars().filter(|c| *c != '\'' && *c != '"').collect();
    let inside = prefix
        .strip_prefix(&format!("(${variable})"))
        .or_else(|| prefix.strip_prefix(&format!("(${{{variable}}})")))?;
    let boot_dir = inside.trim_end_matches('/').rsplit_once('/').map(|(dir, _)| dir.to_owned())?;
    // /boot's file system must be one of the chosen partitions, or the machine can't reach it.
    let lower = uuid.to_ascii_lowercase();
    parts.iter().find(|part| part.fs.as_ref().is_some_and(|fs| fs.uuid == lower))?;
    Some(GrubPlan::Stub {
        path: path.to_owned(),
        search: search.to_owned(),
        variable,
        boot_dir,
        boot_uuid: lower,
        root_uuid: None,
        root_fs: None,
        subvolume: None,
        family_fedora: path.to_ascii_lowercase().contains("/fedora/"),
    })
}

/// The command line's words that run the setup: `systemd.run=` and what follows it. systemd-boot
/// passes them as they are, so the command can look for the script where the partition may be
/// mounted (/efi, /boot, /boot/efi); GRUB's words take no quotes, so the path is the one its
/// distributions mount the EFI partition on.
pub fn setup_words(boot: &Boot) -> String {
    let run = match boot {
        Boot::SystemdBoot(_) => {
            let tries: Vec<String> = ["/efi", "/boot"]
                .iter()
                .map(|at| format!("test -f {at}/{BOOTSTRAP} && exec /bin/sh {at}/{BOOTSTRAP}"))
                .chain([format!("exec /bin/sh /boot/efi/{BOOTSTRAP}")])
                .collect();
            format!("systemd.run=\"/bin/sh -c '{}'\"", tries.join("; "))
        }
        Boot::Grub(GrubPlan::Stub { .. }) => format!("systemd.run=/boot/efi/{BOOTSTRAP}"),
        // GRUB's settings on the EFI partition: the partition is /boot.
        Boot::Grub(GrubPlan::OnEsp { .. }) => format!("systemd.run=/boot/{BOOTSTRAP}"),
    };
    format!("{run} {ACTIONS}")
}

/// The system's own command line without what would stop the setup, with the setup's words after.
pub fn command_line(own: &str, boot: &Boot) -> String {
    let kept: Vec<&str> = own
        .split_whitespace()
        .filter(|word| {
            !LEFT_OUT.iter().any(|out| if out.ends_with('=') { word.starts_with(out) } else { word == out })
        })
        .collect();
    let mut line = kept.join(" ");
    if !line.is_empty() {
        line.push(' ');
    }
    line + &setup_words(boot)
}

/// The text of each file written on the EFI partition for the one-time boot, by path, and what
/// `ESP_UNDO` says to take back. `loader_conf` is loader.conf as it is, if it's there; `original` is
/// the file a GRUB plan puts aside.
pub fn esp_files(boot: &Boot, loader_conf: Option<&str>, bootstrap: &str) -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut undo = Vec::new();
    match boot {
        Boot::SystemdBoot(plan) => {
            files.push((SYSTEMD_BOOT_ENTRY.to_owned(), systemd_boot_entry(plan, boot)));
            undo.push(format!("remove {SYSTEMD_BOOT_ENTRY}"));
            files.push((LOADER_CONF.to_owned(), loader_conf_with_default(loader_conf.unwrap_or_default())));
            undo.push(if loader_conf.is_some() {
                format!("restore {LOADER_CONF}")
            } else {
                format!("remove {LOADER_CONF}")
            });
        }
        Boot::Grub(plan) => {
            let path = match plan {
                GrubPlan::Stub { path, .. } | GrubPlan::OnEsp { path, .. } => path.clone(),
            };
            files.push((path.clone(), grub_text(plan, boot)));
            undo.push(format!("restore {path}"));
        }
    }
    files.push((BOOTSTRAP.to_owned(), bootstrap.to_owned()));
    files.push((ESP_UNDO.to_owned(), undo.iter().map(|line| format!("{line}\n")).collect()));
    files
}

const HEADER: &str = "# Guesthouse: a one-time boot that sets this system up as a guest, then powers off. It takes\n\
                      # itself off again first (guesthouse/esp-undo), and Guesthouse takes it off after that boot.\n";

pub fn systemd_boot_entry(plan: &SystemdBootPlan, boot: &Boot) -> String {
    let mut text = format!("{HEADER}title   {TITLE}\nlinux   {}\n", plan.linux);
    for initrd in &plan.initrds {
        text.push_str(&format!("initrd  {initrd}\n"));
    }
    text.push_str(&format!("options {}\n", command_line(&plan.options, boot)));
    text
}

/// loader.conf with the setup's entry as the default, its other lines as they were.
pub fn loader_conf_with_default(original: &str) -> String {
    let id = SYSTEMD_BOOT_ENTRY.rsplit('/').next().unwrap_or(SYSTEMD_BOOT_ENTRY);
    let mut placed = false;
    let mut text = String::new();
    for line in original.lines() {
        let key = line.split_whitespace().next().unwrap_or_default();
        if key == "default" {
            if !placed {
                text.push_str(&format!("default {id}\n"));
                placed = true;
            }
            continue;
        }
        text.push_str(line);
        text.push('\n');
    }
    if !placed {
        text.push_str(&format!("default {id}\n"));
    }
    text
}

fn grub_text(plan: &GrubPlan, boot: &Boot) -> String {
    let mut text = format!("{HEADER}set timeout=0\nset default=0\n");
    match plan {
        GrubPlan::OnEsp { body, .. } => {
            text.push_str(&format!("menuentry \"{TITLE}\" {{\n"));
            for line in body {
                match linux_line(line) {
                    Some((kernel, options)) => {
                        let indent = &line[..line.len() - line.trim_start().len()];
                        text.push_str(&format!("{indent}linux {kernel} {}\n", command_line(options, boot)));
                    }
                    None => text.push_str(&format!("{line}\n")),
                }
            }
            text.push_str("}\n");
        }
        GrubPlan::Stub { search, variable, boot_dir, root_uuid, subvolume, .. } => {
            let mut own = format!("root=UUID={} ro", root_uuid.as_deref().unwrap_or("unknown"));
            if let Some(subvolume) = subvolume {
                own.push_str(&format!(" rootflags=subvol={subvolume}"));
            }
            let options = command_line(&own, boot);
            for module in ["part_gpt", "ext2", "btrfs", "xfs", "regexp"] {
                text.push_str(&format!("insmod {module}\n"));
            }
            text.push_str(&format!("{search}\nset gh_boot=(${variable}){boot_dir}\n"));
            text.push_str(&format!(
                "menuentry \"{TITLE}\" {{\n\
                 \x20   if [ -f $gh_boot/vmlinuz ]; then\n\
                 \x20       linux $gh_boot/vmlinuz {options}\n\
                 \x20       initrd $gh_boot/initrd.img\n\
                 \x20   else\n\
                 \x20       # The last kernel by name that isn't a rescue one, and its initramfs.\n\
                 \x20       for gh_kernel in $gh_boot/vmlinuz-*; do\n\
                 \x20           if regexp --set=1:gh_found '/vmlinuz-([^/]*)$' \"$gh_kernel\"; then\n\
                 \x20               if regexp rescue \"$gh_found\"; then true; else set gh_version=\"$gh_found\"; fi\n\
                 \x20           fi\n\
                 \x20       done\n\
                 \x20       linux $gh_boot/vmlinuz-$gh_version {options}\n\
                 \x20       if [ -f $gh_boot/initramfs-$gh_version.img ]; then\n\
                 \x20           initrd $gh_boot/initramfs-$gh_version.img\n\
                 \x20       else\n\
                 \x20           initrd $gh_boot/initrd.img-$gh_version\n\
                 \x20       fi\n\
                 \x20   fi\n\
                 }}\n"
            ));
        }
    }
    text
}
