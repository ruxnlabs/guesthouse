# guesthouse-kosm-panel

Kosmodrom's settings in a Linux guest on a Mac, in a small window: in the app menu as Kosmodrom. `guest/drivers/linux-pvg/README.md` ("The Kosmodrom window") says what it shows and changes; the Linux driver package's `kosm-mesa` carries it, with its root half `kosm-panel-helper`, the polkit action and the desktop file (`guest/drivers/linux-pvg/package/kosm-pkg/`).

It is drawn with GPUI in the pieces of the Guesthouse app's window (`shared/ui`): the install window's titlebar, frame, cards, rows and buttons, the app's tabs, switches, chips and its colours, in the desktop's light or dark. A guest has no Guesthouse preferences, so the look is the app's before anyone chose.

| File | What it is |
|---|---|
| `src/main.rs` | The program: one look at the guest, then the window; where no window can open, the status as text on stdout, why on stderr, and exit 1 |
| `src/guest.rs` | What the guest is, read only: Kosmodrom's state (sysfs `kosm`), the graphics device by its PCI ids, the driver package's version, the driver files, FEX, FEX's rule, and the status page's rows |
| `src/conf.rs` | `/etc/guesthouse/graphics.conf` read and written back as `route.c` reads it (`guest/drivers/linux-pvg/package/mesa-pkg/route.c`), each rule with its comments |
| `src/fex.rs` | FEX's rule, and FEX's Vulkan thunk for one program in the account's `~/.fex-emu/AppConfig`; a file the panel did not write is left alone |
| `src/steam.rs` | Plasma's `guesthouse-steam-quiet` switch |
| `src/root.rs` | `pkexec kosm-panel-helper graphics` and `fex on\|off`, and what the helper's end means |
| `src/window.rs` | The GPUI window: its size, its app id, the desktop's button layout |
| `src/view.rs` | The view: what is shown, what each control does, the text fields' keys. Looking and asking root run off the window's thread |
| `src/pages.rs` | The three pages: Status, Programs, x86-64 programs |
| `src/field.rs` | A one-line text field in the shared window's look, on `guesthouse_ui::line_edit` |

The window is a Linux guest's, so GPUI and `guesthouse-ui` are Linux dependencies. Elsewhere the files that read and write the settings still build, and their tests run:

```sh
cargo test -p guesthouse-kosm-panel
```

On Linux it needs GPUI's development files (`guest/drivers/linux-pvg/package/vm-packages.sh` lists them), and `cargo build --release -p guesthouse-kosm-panel` makes `target/release/guesthouse-kosm-panel`. `guest/drivers/linux-pvg/package/vm-panel.sh` is how the package builds it.
