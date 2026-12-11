# guesthouse-kosm-panel

Open **Kosmodrom** from the Linux app menu or the Windows 11 ARM64 Start menu in a Guesthouse guest on macOS. Both versions use GPUI and the Guesthouse window components in `shared/ui`, follow the desktop's appearance, and use the same navy and turquoise K icon.

On Linux, the `kosm-mesa` driver package includes the panel, its desktop entry, the helper and its polkit action. The panel shows driver status and lets you change graphics routing, FEX and supported Steam settings. See [The Kosmodrom window](../../drivers/linux-pvg/README.md#the-kosmodrom-window).

The Windows graphics-driver package installs the app under `%ProgramFiles%\Guesthouse\Kosmodrom` and creates a Start menu shortcut for all users. The panel reads the Kosmodrom display adapter's Plug and Play status, driver service and version, and current display mode. **Display** opens Windows Settings for resolution, scaling and supported HDR. **Graphics** opens per-app graphics preferences. Use **Look again** to refresh the adapter details after making a change.

| File | What it is |
|---|---|
| `src/main.rs` | Opens the guest's panel. On Linux, prints the status on stdout and the error on stderr if opening a window fails |
| `src/guest.rs` | What the guest is, read only: Kosmodrom's state (sysfs `kosm`), the graphics device by its PCI ids, the driver package's version, the driver files, FEX, FEX's rule, and the status page's rows |
| `src/conf.rs` | `/etc/guesthouse/graphics.conf` read and written back as `route.c` reads it (`guest/drivers/linux-pvg/package/mesa-pkg/route.c`), each rule with its comments |
| `src/fex.rs` | FEX's rule, and FEX's Vulkan thunk for one program in the account's `~/.fex-emu/AppConfig`; a file the panel did not write is left alone |
| `src/steam.rs` | Plasma's `guesthouse-steam-quiet` switch |
| `src/root.rs` | `pkexec kosm-panel-helper graphics` and `fex on\|off`, and what the helper's end means |
| `src/window.rs` | The GPUI window: its size, its app id, the desktop's button layout |
| `src/view.rs` | The view: what is shown, what each control does, the text fields' keys. Looking and asking root run off the window's thread |
| `src/pages.rs` | The three pages: Status, Programs, x86-64 programs |
| `src/windows.rs` | Windows adapter query, display status and links to Windows Settings |
| `src/field.rs` | A one-line text field in the shared window's look, on `guesthouse_ui::line_edit` |

Run the panel's tests from the workspace root with

```sh
cargo test -p guesthouse-kosm-panel
```

On Linux it needs GPUI's development files (`guest/drivers/linux-pvg/package/vm-packages.sh` lists them), and `cargo build --release -p guesthouse-kosm-panel` makes `target/release/guesthouse-kosm-panel`. `guest/drivers/linux-pvg/package/vm-panel.sh` is how the package builds it.

For a native Windows build, use an ARM64 MSVC toolchain and the Windows SDK. From the workspace root, run

```sh
cargo build --release --locked --target aarch64-pc-windows-msvc -p guesthouse-kosm-panel
```

The executable is `target/aarch64-pc-windows-msvc/release/guesthouse-kosm-panel.exe`. Its embedded icon is also the running window's taskbar icon.
