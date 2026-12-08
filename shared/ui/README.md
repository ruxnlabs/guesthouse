# guesthouse-ui

The app's window, drawn with GPUI, for the Windows app and the Linux app. A host builds an
`AppModel`, sends a new one whenever something changes, and gets back a `UiAction` for whatever the
person does (`WindowLaunch` and `run_window` in `src/lib.rs`). The window keeps nothing of its own
but what is on screen: which field has the caret, what is typed and not yet sent.

To look at it without a host, run the preview with made-up machines:

```sh
GUESTHOUSE_APP_PREVIEW=linux-host GUESTHOUSE_APP_THEME=dark cargo run -p guesthouse-ui --example preview
```

`examples/preview/fixture.rs` lists the states it can show.

## What differs between hosts

All of it comes from the model, and the default of each is what the Windows app shows:

- `AppModel::host` (`HostText`): the few words that name the host. `HostText::linux()` has the
  Linux app's.
- `AppModel::tabs`: the tabs of a machine's page, in their order. `None` is the Windows app's five.
- Sections that only some hosts have are `Option`s and show nothing when `None`, like
  `MachineVm::console`.
- `AppModel::areas` and `MachineVm::areas`: what the areas below show. The Windows app leaves them
  at their default, which shows nothing.
- `AppModel::path_request`: a file or folder chooser the host wants open, answered with
  `UiAction::PathsChosen`. It is the desktop's own (the XDG portal on Linux).

And a few things the window works out itself on Linux: the titlebar's buttons follow the desktop's
button layout (`window_buttons.rs` draws them, the same on every OS; Windows keeps its own strip
unless `APP_BUTTONS_ON_WINDOWS` says otherwise), Frosted Glass and Subtle draw as Solid where the
compositor blurs nothing (`desktop.rs`), and a floating window has round corners. A Linux host calls
`check_window()` before `run_window`, which turns no display or no Vulkan into an `Err` instead of
GPUI's panic.

## The areas

The Linux app's pages are built in areas, each one person's at a time. An area is two files in
`src/areas/`:

| Area | Files | Where it shows |
|---|---|---|
| Display | `display.rs`, `display_view.rs` | a machine's tabs |
| Storage | `storage.rs`, `storage_view.rs` | a machine's tabs |
| Network and access | `network.rs`, `network_view.rs` | a machine's tabs |
| Devices, apps and advanced | `devices.rs`, `devices_view.rs` | a machine's tabs |
| New Machine and first run | `new_machine.rs`, `new_machine_view.rs` | a modal |
| Dialogs | `dialogs.rs`, `dialogs_view.rs` | a modal |

The model file holds what the area shows (`DisplayArea` and so on: a struct of `Option`s), what its
controls ask (`DisplayAction`, reached as `UiAction::Display`), and its text fields (`DisplayField`,
reached as `TextFieldId::Display`). The view file draws it from a `PageCx`: the whole model, the
colours, and helpers for a click that sends an action (`on`), a row of choices (`choices`) and a text
field (`text_field`). `src/areas/mod.rs` registers each area once; adding to an area does not touch
it, nor any other area's files.

## How to add a page

Adding a section to an area takes three edits in its two files, and one in the host. The Display
tab's Screen Size row was added this way; read it alongside (`display.rs`, `display_view.rs`).

1. **Model** (`AREA.rs`). Add the section to the area's struct as an `Option`, with a struct of what
   it shows:

   ```rust
   pub struct DisplayArea {
       pub screen: Option<ScreenSizeVm>,
   }
   pub struct ScreenSizeVm { pub sizes: Vec<String>, pub chosen: usize, pub can_edit: bool }
   ```

2. **Actions** (`AREA.rs`). Add a variant for each thing its controls ask the host to do:

   ```rust
   pub enum DisplayAction {
       ChooseScreenSize(usize),
   }
   ```

   A text field adds a variant to `DisplayField` instead, and an arm to `read_field`,
   `write_field` and, if Enter does something, `submit`. The host hears what is typed as
   `UiAction::TextChanged { field: TextFieldId::Display(..), value }`.

3. **View** (`AREA_view.rs`). In `sections`, push a card when the tab is the one it belongs on and
   the section is `Some` (`modal` for the app-level areas):

   ```rust
   if tab == TabId::Display && let Some(screen) = &area.screen {
       let sizes = cx.choices("display-screen", &screen.sizes, screen.chosen, screen.can_edit, |n| {
           UiAction::Display(DisplayAction::ChooseScreenSize(n))
       });
       out.push(card(cx.p).child(card_header("Display", None, cx.p))
           .child(setting_row("Screen Size", "", sizes.into_any_element(), cx.p)).into_any_element());
   }
   ```

   **Where a card sits.** On a tab that more than one area draws on, cards come in the areas'
   order unless they name a place. To name one, `sections` takes `out: &mut Cards` instead of a
   `Vec<AnyElement>`, and each card is pushed with its place: `out.push(place::OVERVIEW_GPU, card)`.
   Lower comes first; the same place keeps the areas' order; `Cards::UNPLACED` (and every card of
   an area that pushes plain elements) comes after all named ones. The places, in the GTK app's
   order of its groups, are the constants in `src/areas/mod.rs`'s `place`: Overview token 10,
   the card's sharing 15, figures 20, GPU 30, Guest 40, Machine 50; Advanced Processor and Memory
   10, Graphics 20, Network 30, Security 40; Devices Sharing 10, AI / MCP 20 (USB after them). The Windows app fills no area, so it draws as before.

4. **Host.** Fill the section in the model (`machine.areas.display.screen = Some(..)`) and answer
   `UiAction::Display(DisplayAction::ChooseScreenSize(n))`. A page on a tab the host doesn't list
   needs the tab in `AppModel::tabs`.

5. **Preview.** Fill it in `examples/preview/fixture.rs`'s `linux_host`, then look at it:
   `GUESTHOUSE_APP_PREVIEW=linux-host GUESTHOUSE_APP_SECTION=Display`.

Use the words of the GTK app's row where there is one. That app was removed after `acedb42c`: `git show acedb42c:linux/app-gtk/src/settings/` lists its files, and the areas' comments still name its paths.

The Windows app matches `UiAction::Display(_)` and `TextFieldId::Display(_)` with one arm that does
nothing, so a new variant needs no change there. A new area (rare) is a new pair of files and one
line in each list of `src/areas/mod.rs`, a variant in `UiAction` and `TextFieldId`, and the same
in the Windows app's two arms.
