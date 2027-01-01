# Running machines without a window

`guesthouse-vm` makes, starts and stops machines from a terminal. It has no window, so it runs on a PC with no desktop, over ssh. It's in the same folder as the app, which is `~/.local/lib/guesthouse/current` after `install.sh`. `install.sh` also puts a `guesthouse-vm` command in `~/.local/bin`, so it runs by name where that folder is on your PATH. It makes the same calls the app does, so a machine made or started here is the app's too, and the other way round.

```
guesthouse-vm list [--json]
guesthouse-vm status NAME [--json]
guesthouse-vm start NAME [--no-wait] [--json]
guesthouse-vm stop NAME [--json]
guesthouse-vm off NAME [--lease LEASE] [--json]
guesthouse-vm pause NAME [--json]
guesthouse-vm continue NAME [--json]
guesthouse-vm log NAME
guesthouse-vm command NAME
guesthouse-vm backend NAME [native|qemu [--keep-old]]
guesthouse-vm old-disk NAME [go-back|forget] [--yes]
guesthouse-vm snapshots NAME [--json]
guesthouse-vm take-snapshot NAME SNAPSHOT [--json]
guesthouse-vm go-back NAME [SNAPSHOT] [--yes] [--json]
guesthouse-vm delete-snapshot NAME SNAPSHOT [--yes] [--json]
guesthouse-vm refresh-clean NAME [--json]
guesthouse-vm idle NAME [--minutes N] [--json]
guesthouse-vm windows NAME [--json]
guesthouse-vm app NAME PROGRAM [--start-menu] [--json]
guesthouse-vm apps NAME [--json]
guesthouse-vm launcher NAME list [--json]
guesthouse-vm launcher NAME add PROGRAM [--json]
guesthouse-vm launcher NAME remove PROGRAM [--json]
guesthouse-vm share [--json]
guesthouse-vm host-ram [desktop|server] [--json]
guesthouse-vm exec NAME [--timeout DUR] [--cwd DIR] [--env K|K=V] [--admin|--desktop] [--stdin] [--lens [auto|on|off]] [--lens-depth light|deep] [--lens-pdb-path PATH]... [--wait [DUR]] [--json] -- CMD [ARGS...]
guesthouse-vm cp [-r|-R|--recursive] SRC DST [--wait [DUR]] [--json]
guesthouse-vm mcp-agent NAME
guesthouse-vm mcp-folder NAME list [--json]
guesthouse-vm mcp-folder NAME add FOLDER PATH read|write|read-write [--hidden] [--json]
guesthouse-vm mcp-folder NAME remove FOLDER [--json]

guesthouse-vm new NAME --iso PATH [--kind windows|ubuntu|plain] [--disk GIB] [--disk-folder PATH]
                       [--cores N] [--ram GIB] [--user NAME] [--amd-card PCI]
                       [--amd-driver PATH] [--intel-driver PATH]
                       [--remote-desktop on|off] [--ssh on|off]
                       [--set-up-for RECIPE [--yes]] [--lean on|off]
                       [--skip-scanning on|off] [--windows-server-index INDEX]
                       [--backend native|qemu] [--json]
guesthouse-vm new NAME --kind macos [--disk GIB] [--cores N] [--ram GIB] [--json]
guesthouse-vm new NAME --kind android [--iso IMAGE] [--play on|off] [--disk GIB] [--cores N] [--ram GIB] [--json]
guesthouse-vm install NAME [--no-wait] [--json]
guesthouse-vm remove NAME [--yes] [--lease LEASE] [--json]
guesthouse-vm recipes [--json]
guesthouse-vm recipe NAME [--no-wait] [--json]
guesthouse-vm duplicate NAME [--name NAME] [--throwaway [--delete-when-stopped] [--lease new|LEASE]] [--no-wait] [--json]
guesthouse-vm export NAME FILE [--no-wait] [--json]
guesthouse-vm import FILE [--name NAME] [--json]
guesthouse-vm lean NAME [--no-wait] [--json]
guesthouse-vm scan-all NAME [--no-wait] [--json]

guesthouse-vm show NAME [--json]
guesthouse-vm set NAME SETTING VALUE [--json]
guesthouse-vm set NAME cores|ram|vram VALUE --lease LEASE [--json]
guesthouse-vm old-disk NAME [go-back|forget] [--yes] [--json]
guesthouse-vm forward NAME add|remove tcp|udp HOST GUEST [--json]
guesthouse-vm disk NAME list|add GIB [--folder PATH]|attach PATH|grow PATH GIB|remove PATH [--delete] [--json]
guesthouse-vm pci list [NAME]|add NAME BDF|remove NAME BDF [--json]
guesthouse-vm pci setup BDF

guesthouse-vm setup [--driver PATH] [--card PCI] [--json]
```

NAME is a machine's id, or its name in any case. If a name fits two machines, it lists them, and the id picks one.

## Plugins

On Linux, install a ZIP or a folder for this account, then review its permissions separately on each machine. The [plugin guide](plugins.md) covers package layout and the v1 link.

```text
guesthouse-vm plugins list [MACHINE] [--json]
guesthouse-vm plugins install ZIP_OR_FOLDER [--json]
guesthouse-vm plugins enable MACHINE ID [--yes --sha256 HASH] [--json]
guesthouse-vm plugins set MACHINE ID KEY VALUE [--json]
guesthouse-vm plugins logs MACHINE ID
guesthouse-vm plugins disable MACHINE ID [--json]
guesthouse-vm plugins remove ID [--yes] [--json]
```

Run `enable` first without confirmation. After reviewing the permissions, repeat with `--yes --sha256 HASH` using the digest printed by Guesthouse. It covers the unpacked files, including private dependencies. Replacing any file requires a fresh review. Disabling applies to one machine. Removing a package affects every machine using this account's copy.

## Starting and stopping

- `list` has a line for each machine: its name, id, kind and what it's doing.
- `start` does what Start does in the app, and prints each step as the task writes it to the log. It ends when the machine is ready, with exit code 0, or prints what went wrong and exits with 1. A start that fails after Windows has booted turns the VM off. A Windows that asks for a password or PIN is the exception: once it is up at its sign-in screen, `start` leaves the VM on, says so in a note and exits with 0. You sign in by Remote Desktop, or on its screen in the app, and its display and shared folder are set up then. `--no-wait` returns as soon as the start is under way, and `status` says how far it is.
- `stop` asks the guest to shut down and waits. If the guest doesn't shut down in time, the VM is turned off and it says so. `off` is Force Off: the power is cut and the guest gets no chance to save anything.
- A Windows machine with `auto-snapshot` on takes a snapshot first at a start when a change that can leave Windows unable to come up is due, as the app's Start does. See [A snapshot before a risky start](#a-snapshot-before-a-risky-start).
- `log` says where the log is and shows the end of it. The log is one file for every machine, so the lines aren't sorted by machine.

### Pausing on a full host disk

On Linux, when the host has no space left for a write, a machine on the native backend pauses and holds the write back. `status` and the app name the disk. Free space on the host, then continue the machine, and the write is tried again. That works too while the machine is starting or shutting down. If `stop` runs out of time over it, the machine stays paused: continue it, then stop it again. `off` loses the write.

While Windows Setup or Ubuntu's installer runs, the guest gets the write error instead.

If the host only finds out at a flush that there is no space, the guest still gets an error, and the app reports what could not be saved when the VM ends.

To have the guest get the error at any time, set `GUESTHOUSE_VMM_PAUSE_ON_FULL_DISK=0` for one start. `1` has an install wait for room too. Its task still waits only as long as it always does, and what it leaves then can be a paused machine:

```sh
GUESTHOUSE_VMM_PAUSE_ON_FULL_DISK=0 guesthouse-vm start NAME
```

### Trying Hyper-V sockets on Linux

For a Windows machine using the native x86_64 VMM, set `GUESTHOUSE_VMM_HVSOCK=1` for one start. The default is off. When the machine also carries an `agent-v2` note and `GUESTHOUSE_AGENT_V2` is not `0`, Guesthouse tries `hv-agent.sock` first for sealed `gh-agent-2` agent requests and falls back to sealed TCP if the socket is unavailable or does not verify before a request starts; without both, and for the clipboard and shared folder, the app reaches the guest as before.

```sh
GUESTHOUSE_VMM_HVSOCK=1 guesthouse-vm start NAME
```

When running `guesthouse-vmm` directly, add `--hvsock 1` and give it a private `--run-dir` (mode `0700`). Keep Hyper-V enabled. The sockets work with `--no-net 1`. The VMM binds these Unix stream sockets in that folder with mode `0600` before entering its sandbox. Each accepts only peers running as the same user.

| Socket | Service | Port | Who connects over VMBus |
| --- | --- | ---: | --- |
| `hv-agent.sock` | Agent | 8765 | Host to guest |
| `hv-clipboard.sock` | Clipboard | 8766 | Host to guest |
| `hv-session.sock` | Windows session helper | 18249 | Host to guest |
| `hv-share.sock` | Windows Plan 9 share | 50001 | Guest to host |

A Windows program uses `AF_HYPERV` with the port as eight hexadecimal digits followed by `-facb-11e6-bd58-64006a7986d3`. On Linux, connect to the Unix socket and exchange raw bytes. For the first three services start the guest listener first. For the share, connect the local server to `hv-share.sock` first, once per connection, then have the guest connect to `HV_GUID_PARENT`. The VMM refuses other services and share requests without a waiting server. A successful Unix connect only queues the local end. The application still has to check its peer before sending secrets.

A machine accepts up to 32 simultaneous connections. Each Unix socket queues up to 32 more. Every service keeps at least four slots; host-initiated services allow at most four unopened or unreleased offers at once. Each service holds up to 32 live waiting peers before leaving further peers in the socket backlog, while closed waiting peers are dropped promptly. Waiting clients have no VMM timeout; the ten-second open timeout starts only once the VMM sends an offer to the guest, so host programs need a timeout on `connect` (such as `SO_SNDTIMEO` or a nonblocking connect). The VMM allows 60 seconds without progress for a blocked or half-closed stream. Paused time does not count. A guest restart disconnects existing and waiting clients. The [echo test](../shared/vmm/tests/hvsock/README.md) exercises both directions without a network card.

**Check the full response before closing the write side.** Give each request and response a length or an explicit end marker. A Unix socket can report EOF even when Windows closed the channel without a FIN, a timeout expired or the guest restarted. Treat an early EOF as a failed transfer. The VMM logs the first missing guest FIN. For long commands, keep both directions open until the reply is complete.

### Sealed agent requests on Linux

Set `GUESTHOUSE_AGENT_V2=1` to use the `gh-agent-2` protocol on a Windows machine's agent port. It works with both QEMU and the native backend, independently of `GUESTHOUSE_VMM_HVSOCK`. Each end proves it holds the machine's token with fresh per-connection nonces before any script or answer is sent, and each request and answer frame is authenticated and encrypted under one-use keys for that connection.

```sh
GUESTHOUSE_AGENT_V2=1 guesthouse-vm start NAME
```

The default is off for machines without a note. Once a non-throwaway Windows machine's guest tools are up to date under `GUESTHOUSE_AGENT_V2=1` and answer a direct sealed check, Guesthouse writes an empty `agent-v2` file (mode `0600`) beside `guest.token`.

| `GUESTHOUSE_AGENT_V2` | Without `agent-v2` | With `agent-v2` |
| --- | --- | --- |
| unset | older single-line format | sealed requests only |
| `1` | try sealed first, fall back if an older agent closes without a reply | sealed requests only |
| `0` | older single-line format | older single-line format |

Snapshots, throwaway clean states, copies, exports and Windows on a drive of this PC carry `agent-v2` with the disk state it belongs to, and reinstalling Windows removes it. If Windows or its tools were put back or installed by an older Guesthouse or outside of it and are older than `agent-v2` says, starting the machine stops with a message naming that file. Moving `agent-v2` away returns the machine to the older single-line format until a start with `GUESTHOUSE_AGENT_V2=1` writes it again. On the native x86_64 VMM started with `GUESTHOUSE_VMM_HVSOCK=1`, a machine using sealed requests only (`agent-v2` present and `GUESTHOUSE_AGENT_V2` not `0`) tries `hv-agent.sock` before TCP; the older single-line format never uses Hyper-V sockets.

## Pausing a machine

```
guesthouse-vm pause NAME
guesthouse-vm continue NAME
```

- `pause` holds a running machine where it is: its processors stop, and its memory, QEMU and its GPU's daemon stay as they are, so it takes no time to go on. It is listed as Paused. A second `pause` changes nothing. A machine being installed isn't paused, and nor is one on an Intel card, as pause has only been tried on AMD's and NVIDIA's so far. A machine with no GPU and a macOS machine can be paused.
- A Windows machine's GPU daemon is told it is paused once QEMU holds the guest, so none of the time limits on the guest's GPU work runs out however long it stays paused. Once work already on the card finishes, the daemon moves the guest's video memory into host RAM when enough host RAM is available, and back to the card on continue. It says it is paused first and moves the memory in steps, so a machine with a lot of it can be continued at any time. On NVIDIA cards what is smaller than 1 MiB stays, and so do the screen's buffers, what the guest's CPU has locked, and what NVIDIA's driver keeps for each program. All of it is back before the machine goes on there, which takes about a second for each 9 GiB on an RTX 5090. What finds no room, as when a game on this PC has filled the card meanwhile, stays in host RAM and is slower there, until a later pause and continue finds room for it. If the daemon does not answer, the pause fails and the machine runs on, as a guest held with its limits running would have its GPU work stopped.
- `continue` lets it go on. A Windows machine's GPU daemon is told first; if it does not answer, the machine goes on all the same and `continue` says so in a note, and the app, while it is open, tells the daemon again once it answers. The guest's clock is behind by as long as it was paused, so Guesthouse sets a Windows guest's clock through its agent and that of an Ubuntu guest it installed through SSH; if that fails, the machine runs all the same and `continue` says so in a note. Other guests set theirs with their own time service.
- While a machine is paused with `pause`, `stop` continues it first so the guest hears the shutdown, and `off` cuts the power as it is. What needs the guest to answer, such as `idle`, `windows`, `app` or `recipe`, says the machine is paused rather than wait.
- The app leaves a machine paused this way alone. One that QEMU holds for another reason is resumed by the app, as before. A paused machine that was let go some other way, such as `cont` sent to QEMU's monitor by hand, is brought back in line by both the app and `guesthouse-vm`.
- Per-machine pause triggers can be set with `guesthouse-vm set NAME on-close default|keep|pause|shutdown`, `pause-on-sleep on|off` (holds a systemd-logind delay lock while the app is open), `idle-action off|pause|shutdown` (off by default; runs a detached watcher that outlives the app and never forces a shut down), and `idle-minutes 5..1440`. `idle-action` is only for a Windows machine, as no other guest says when it was last used. A machine that was continued has its whole `idle-minutes` before it counts as idle again. A setting that would pause a machine that can't be paused is refused.

## Reading how busy a machine is

`idle` reads a running machine and says in plain words whether it would count as idle. It acts on nothing: no machine is paused or stopped, and no setting changes. `idle-action` uses the same reading to pause or shut down a machine nobody uses. A reading takes a few seconds.

For a Windows machine it reads five things:

- the last keyboard or mouse input in the user's session, or that nobody is logged in
- the Remote Desktop sessions that are connected (one that was left disconnected doesn't count)
- what programs have asked Windows to stay awake, from `powercfg /requests`, for the display, the system, away mode and execution
- how much its network cards carry a second, so that a download no program asks to stay awake for counts too
- the guest's CPU time on this PC, as a share of one core over two seconds before the guest is asked anything, which the host reads from QEMU's own process and needs nothing from the guest

Windows words its own output in the PC's language, so none of it is read by a word. The guest says its sessions by Windows' numbers and station names, and `powercfg`'s text is read by its layout. If that layout isn't what was expected, the reading says it could not be read.

A machine counts as idle only when every one of those was read and every one was quiet. Any one that says busy makes it busy, whatever else could not be read. A reading that could not be taken, such as an agent that did not answer, is never idle: it says it cannot tell. `--minutes N` is how old the last input must be to count as quiet, and is 30 by default. The CPU limit is a few percent of one core. Both are first guesses that no idle Windows has been measured against. More than 100 KB a second on the network counts as busy.

For an Ubuntu machine, a plain VM or a macOS machine, only the CPU time can be read, as nothing in them answers Guesthouse. That is not enough to call one idle, so it says it cannot tell, and says busy if the CPU time is.

Idle checks execute `guest/windows/idle.ps1` via the agent, running a temporary probe through the user-session helper inside `C:\Program Files\Guesthouse` to observe session input before removing the script.

`windows` lists the app windows a running Windows machine has, one line each: the guest's handle for it, program, title, size and position of the window itself, and in brackets whether it has the focus, is minimized or hidden under an overflow cell, which popup it is of which window, and where its picture is on the guest's screen when that is not where the window is. `--json` prints the helper's last layout as it sent it, which also has each window's process id, class, the title bar's height and the width of its buttons, and whether it can be resized. It is the first step towards showing one program of a guest as a window of its own.

`app NAME PROGRAM` starts a program in a running Windows machine, by its path or name in the guest, such as `C:\Windows\notepad.exe`, and says what the helper answered. With `--start-menu` PROGRAM is the id of a Start menu program instead, as `apps` lists them. It starts the program in the guest only: the guest keeps the window where its helper parks it. `guesthouse --app` does the rest as well.

Both need `set NAME app-windows on` first, which is off for every machine until then, and both say so if it is off. With it on, QEMU gets a forward of its own from a loopback port of this PC it picks, to port 8769 in the guest, as the files helper has one, and the machine needs a start for that. A machine that was started before it was turned on has no such forward, and the commands say to restart it. A helper in the user's session, Guesthouse's own program in the guest (`guesthouse-guest.exe viewer app-windows`, from `guest/windows/app`), answers: the app and the helper first show each other they have the key of the helper's start, which the start's answer gave the app, then both sides send lines of JSON. If it isn't running, `app` starts it through the agent and leaves it running, and `windows` starts it for the look and ends it after, so no helper that a look started is left running. It takes a few seconds more then. With nobody logged in to the guest there is no session for the helper, and the command says so. The helper takes one connection at a time, and a second one replaces the first, so running either command while a window of the machine's own app windows is open makes that one connect again a moment later.

The helper leaves out what no user would call an app window. Menus, tooltips and drop-downs are windows of their own, and are listed as popups with the window they belong to.

`share` prints how each card with a running machine is shared, in the words of the library page's Sharing the Card panel: the whole card, then each machine's GPU time and video memory. It looks twice, a second apart, as AMD's and Intel's engine times need two looks. On NVIDIA each machine's time is the driver's last one-second sample of its processes, and its video memory is shown twice: what the guest allocated against its cap, and what the driver charges its processes with, which is more, as it includes the daemon's own work. It only reads.

### One step from a click to a window

`guesthouse --app NAME PROGRAM [--start-menu]` is the app's own program, not `guesthouse-vm`, as it starts the window viewer. It does everything in one go. It starts the machine if it is off, the same way `start` does, and continues it if it is paused, and says each step. It waits for the helper in the guest to answer, which includes a guest that has only just come up and has no session yet. It starts the program, and then makes sure the machine has one viewer for its app windows: if none is running it starts `guesthouse --app-windows NAME` for it, and if one is, it only starts the program and ends. It needs no display itself, so a failure goes to the terminal and to the log, in words. It refuses at once, before it starts anything, for a machine that is not Windows or has app-windows off.

The viewer is one for each machine, whatever starts it. It holds a lock in the machine's run folder as long as it lives, and a viewer that finds it taken says so and ends, so two launches at the same moment leave one viewer. The viewer ends when the machine stops. When the last window of a program closes the viewer stays, with no windows, and the next `guesthouse --app` for the machine finds it and reuses it. A machine that `guesthouse --app` started or continued is paused again once it has had no window for a minute and is quiet by the measure of `idle`. `on-close` changes that for a machine, and [App windows](app-windows.md#a-machine-that-is-there-when-you-need-it) says how.

`apps NAME` lists the programs of a running Windows machine, one line each: the id and the name. The id is the shortcut's place in the Start menu, or `aumid:` and Windows' own ID for a packaged program, such as Notepad, Calculator or one from the Store. Uninstallers and help files are marked. A program that is neither is started by its path.

### Launcher entries

`launcher NAME add PROGRAM` puts a program of the machine in this desktop's menu, as `Notepad (Office PC)`, with an entry that runs `guesthouse --app`. PROGRAM is the id or the name of a program as `apps` lists it, which also gives the entry the program's icon, or else a path or name in the guest, which has none. A machine that is off cannot be asked, so there PROGRAM is taken as a path or name, and the command says so; add it again with the machine running to get the Start menu's name and icon. `list` shows the entries and `remove PROGRAM` takes one away, by its name, its program or its id.

The entries are `guesthouse-ID-PROGRAM.desktop` in `$XDG_DATA_HOME/applications` (`~/.local/share/applications`) and the icons are in `$XDG_DATA_HOME/icons/hicolor/48x48/apps`. Nothing is written anywhere else, and what the guest says of a program cannot make a file name or a second line in an entry. Removing a machine, in the app or with `remove`, removes its entries and their icons, and no other machine's.

The file's name is also the app id that the program's windows carry in the viewer, so the desktop's task bar puts the windows of one program under one entry, with that entry's name and icon. A program that has no entry of the user's gets a hidden one (`NoDisplay=true`) written by the viewer, which has the same effect and does not show in the menu. A program that has no Start menu shortcut has no icon yet.

## A PC that only runs machines

```
guesthouse-vm host-ram server
```

A GPU machine's RAM is claimed whole when it starts, and what the GPU uses of it can't be swapped out, so Guesthouse keeps some of the PC's RAM from the machines. How much is right depends on what else the PC does, and it can't tell that by itself:

| | Keeps | 32 GB PC | 64 GB PC |
|---|---|---|---|
| `desktop`, until you say otherwise | a quarter, at least 6 GiB and at most 16 | about 8 GiB | about 16 GiB |
| `server` | a tenth, at least 3 GiB and at most 16 | about 3 GiB | about 6 GiB |

`server` is for a Linux that only runs machines, with no desktop, browser or viewer of its own. It makes no difference whether that Linux is a PC or itself a VM: what counts is the RAM it sees. `host-ram` with no word says which it is and what that comes to.

It's one setting for the whole PC, the app goes by it too, and it counts from the next start of a machine. A start still checks what is free at that moment, and refuses a machine that doesn't fit. A machine with no GPU can have its RAM in swap, so free swap counts for it too. On Proxmox VE, where Proxmox starts the VMs, it changes nothing: the hookscript there only asks that 2 GiB stay free.

## Making a machine

The disc decides what the machine is, as it does in the app's New Machine dialog: a disc with Windows 11 Pro or Windows 11 IoT Enterprise LTSC is a Windows machine with GPU-PV, an Ubuntu server disc is Ubuntu, and anything else is a plain VM that you install by hand. `new` says which it found. `--kind` is there to say what you expect, and it refuses if the disc is something else here. Windows needs the GPU part for its guided install. Ubuntu needs the guest setup files and can start with a plain screen if the GPU is unavailable.

On Linux x86-64 with KVM, you can choose the native backend for a guided Ubuntu Server install. It needs `guesthouse-vmm`, `guesthouse-bus-helper`, OVMF and internet access. For example, with the Ubuntu Server 26.04 live ISO in the current folder, run

```sh
guesthouse-vm new desk --kind ubuntu --backend native --iso "$PWD/ubuntu-26.04.1-live-server-amd64.iso"
guesthouse-vm install desk
guesthouse-vm status desk
```

The installer uses 8 GiB of RAM and shuts down when it finishes. Guesthouse then starts Ubuntu from its raw disk with the RAM chosen for the machine. The guest installs desktop packages on its first boot and restarts. SSH goes to guest port 22 through a loopback port on this PC, 2228 plus the slot number. To use a different port, set `SSH_PORT` for the install and subsequent commands.

With `install desk --no-wait`, you can close the terminal and follow the same install with `status desk`. If you cut the power during installation, `install desk` starts the install over and replaces the unfinished disk.

To try **Windows Server 2025** with GPU-PV, pass `--windows-server-index INDEX` to `new` with `--iso PATH` and `--kind windows`. Use the numeric WIM image index for x64 Standard or Datacenter with Desktop Experience, including Evaluation. Server Core is outside this path. Supply trusted media that can install without an interactive product key. The selected image must be build 26100.

This is experimental. The installer records the index and edition, checks them again on retry and asks the guest agent to confirm the installed edition. The Windows 11 selection stays the default. Server drivers and the unattended installation still need testing on actual media.

An Android machine, a [preview](android.md), needs no disc. Without `--iso` it downloads Guesthouse's Android image, or uses the one downloaded before. `--iso` takes an image you built yourself, and `--play on` gives it Play services through microG.

What you don't give, you get as the dialog would start you: the sizes for that kind, with RAM as high as this PC allows, and for Windows the NVIDIA card setup chose, or another card by its address with `--amd-card`: another NVIDIA card, or an AMD or Intel card. For an AMD card, `--amd-driver` takes AMD's installer and unpacks the card's driver from it, as the dialog does when it asks for the installer, and `--intel-driver` does the same with Intel's for an Intel card. `--amd-driver` takes the place of an AMD driver that was unpacked before, and every AMD machine on this PC uses the one that's there. Whatever else would stop the machine, like its sizes or too little room for the install, is said before either installer is read, so a `new` that's refused leaves the driver as it was. The dialog's refusals come out as they are, in plain words, and nothing is made.

A Windows machine gets Remote Desktop and no SSH, as the dialog starts it. `--remote-desktop off` and `--ssh on` change that, and [Getting in](#getting-in) says how you reach either. SSH needs OpenSSH for Windows, which comes with a release. A build from source may not have it, and then `new` refuses `--ssh on` and says why.

`--disk-folder` keeps the disk on another drive. The disk gets a folder of its own inside the one you name, and `remove` takes it with the machine. The disk's file starts small and grows as the guest fills it, so `--disk` is the most it can hold, not what it takes at once.

`new` makes the disk and its settings and stops there. A Windows or Ubuntu machine is then installed with `install`, which follows the install step by step like `start`. The guest account's password is made at the install and kept in the machine's folder. There's no way to choose it here.

`--set-up-for` makes a Windows or Ubuntu machine for a [recipe](recipes.md): it prints the whole recipe first, takes the recipe's sizes unless you typed your own, and runs the recipe's steps once the install has finished and the machine is up. `recipes` lists them, and `recipe NAME` runs a machine's steps again. A recipe of your own that has steps goes ahead only with `--yes` after you've read it.

`--lean on` makes a Windows machine as [lean Windows](recipes.md#lean-windows), without the apps Windows adds for every account, and prints all it takes out and switches off first. It's off unless you say so or the recipe turns it on, and `--lean off` turns a recipe's off. `show` says `lean on` for a machine made with it, and which apps it took out, and `lean NAME` does it again in the running guest.

`--skip-scanning on` has Defender leave out of its real-time scanning the folders the recipe names, and prints what that means first. It's off unless you say it, a recipe can't turn it on, and it needs a recipe that names folders. [Recipes](recipes.md#leaving-folders-out-of-virus-scanning) says what it means and doesn't. `show` says on its `defender` line which folders Defender leaves out, for as long as it does, and `scan-all NAME` has Defender scan them again.

`remove` says what it would delete, and does it when you add `--yes`. A machine whose disk is outside its folder only loses its entry, and the disk stays.

`duplicate` copies a machine that is off. It says what the copy costs, then follows the copy like `start`, and the copy is called NAME Copy unless `--name` says otherwise. `--throwaway` makes the copy a throwaway, which starts clean every time, and `--delete-when-stopped` has it deleted once it has run and stopped, as `set NAME throwaway on` does for any installed machine. [Copies](copies.md) says what a copy keeps and what's new, and how a throwaway works.

### Copies a program makes for itself

A program that makes a copy, and is to take it away again by itself, can't go by the copy's name or id: by then they can be another machine's, or somebody can have the copy to keep. `duplicate NAME --throwaway --lease new` gives the copy a lease, a random word that is kept in its folder and comes back as `lease` with `--json`. `show ID --json` says it too, for as long as the copy has it.

`set ID cores|ram|vram VALUE --lease LEASE`, `off ID --lease LEASE` and `remove ID --yes --lease LEASE` do their work only if the machine still has that lease. They take the copy's id, not its name. They look and do the work in one go: from the look on, nobody can change the machine or make it one to keep until they are done.

Guesthouse deletes such a copy only if everything of it lies in its own folder: its disk, its firmware settings, its extra disks and all else that is the copy's own. What it only reads or shares, such as an ISO, a backing file or a shared folder, isn't the copy's, and no deletion touches it. So `duplicate` with `--lease` or `--delete-when-stopped` refuses a machine whose copy would have its disk on another drive, before anything is copied. With `--json` the answer has `"reason":"disk_elsewhere"` beside `"error":"failed"`. Make that copy without them, and delete it yourself.

If a file of a copy comes to be elsewhere later, as by a link in its place or a drive mounted in its folder, `off` still turns the copy off. `remove` with the lease then deletes nothing, says that the copy stays and why, ends the lease and exits with code `3`. `remove` without a lease is a person's own word, and deletes such a machine as ever.

The lease ends for good with the first thing that isn't known to say nothing of the copy's being kept:

- any change of its settings without the lease, such as turning Throwaway off, which turning it on again doesn't undo, or giving it another name,
- any change of them by something else than this Guesthouse: an earlier version, an editor, or a backup that is put back,
- a copy, an export or a snapshot of it, a refresh of its clean state, an install, a larger disk or another backend,
- adding one of its programs to the desktop's menu, or changing what is kept beside its settings, such as its app windows or its plugins.

Starting, stopping, pausing and using it leaves the lease, also where a start moves the disk to another controller, and so does what the program sets with it. So does a `duplicate` of the copy that has a `--lease` itself, as that is a program's own copy again. No copy and no export has the original's lease.

The lease and what `--delete-when-stopped` asks for are one file in the copy's folder, `lease`, which names the settings file it was written for. Without it, or with settings that aren't those, nothing deletes the copy but its user. The folder leaves the library in one step and is looked at once more there before anything in it goes. If it changed at the last moment, it gets its place back whole.

After that, and once the machine is gone, `set`, `off` and `remove` with the lease do nothing and exit with code `3`. The program can forget the copy then. Any other failure exits with `1` as ever, one that leaves open whether the lease has ended too: the copy may still have it, so try again.

A program that has to find its copy even if it is ended while the copy is made can choose the lease itself, note it first, and pass it in place of `new`. It takes 32 to 64 digits of `0-9` and `a-f`. Use a new random one for each copy. The lease is no secret that protects anything: whoever can run `guesthouse-vm` can remove the machine without it.

`export` writes a machine that is off to one file, for Guesthouse on another PC, and follows the task like `start`. `import` makes a machine of such a file, called what it was called there unless `--name` says otherwise, and says what it changed on the way. [Copies](copies.md) says what goes in the file and how an import checks it.

## Switching between QEMU and the native backend on Linux

`guesthouse-vm backend NAME` shows the saved backend and the disk format. A guided Ubuntu machine stays on the backend chosen when it was made. QEMU, the default, installs for BIOS. The native backend installs for UEFI. To use the other backend, make a new Ubuntu machine.

Shut down the guest before switching. In the app, use **Advanced → Backend**. For a machine with raw disks, the following commands use the same main and extra disks throughout.

```sh
guesthouse-vm backend work qemu
guesthouse-vm start work
guesthouse-vm stop work
guesthouse-vm backend work native
```

Changes made in either guest run stay on the disks. Switching back does not undo them. `set NAME backend qemu` and `set NAME backend native` do the same thing. If a switch is interrupted, check `backend NAME` before deciding whether to repeat it. If `GUESTHOUSE_VMM_BACKEND` disagrees with the saved backend, a start is refused until you unset it. A switch still goes through and says so.

A machine made with `new --backend native` gets raw disks from the start, including when Windows Setup runs on QEMU. After the first Windows start, Guesthouse shuts it down and tries the native backend. If the first native start fails and the VM is safely off, Guesthouse can start the same installation on QEMU. A new QEMU machine normally gets qcow2 disks. Earlier Guesthouse versions cannot open the new settings, even after a return to the original backend.

To keep the previous state separately, choose **Switch and Keep Old Disks** or add `--keep-old`. For example, `guesthouse-vm backend work native --keep-old` makes a raw copy of each disk and preserves the previous disks, firmware settings and TPM state. This works without the experimental qcow2 helper. It needs space for the copies and requires disks without snapshots. `old-disk NAME` lists the previous disks. `old-disk NAME go-back --yes` returns to that state and keeps the newer disks in its place. `old-disk NAME forget --yes` drops the link to the previous state and leaves the disk files for you to delete. Resolve any previous pair before switching again.

For Windows on virtio, first run `guesthouse-vm set NAME virtio-disk off`, start Windows once on its current backend and shut it down. The next switch uses NVMe. If a Windows snapshot boots from virtio, restore it on the backend that created it. A machine on the native backend does not go back to a snapshot whose Windows has no driver yet for a network card there. Switch it to QEMU first. Guesthouse treats older raw snapshots as native and older qcow2 snapshots as QEMU.

If BitLocker is on in the guest, have its recovery key at hand before you switch. Guesthouse reminds you, but can't see how BitLocker is set up. The TPM and the firmware settings stay the machine's. `manage-bde -protectors -get C:` in the guest shows what BitLocker is bound to. Bound to Secure Boot, which shows as PCR 7 and 11, it has started on the other backend without asking. Bound to PCR 0, 2, 4 and 11, it can ask for the key at the first start after a switch, in either direction, and after going back to kept disks or to a snapshot from the other backend. On the native backend, a recovery screen nobody answers can turn the machine off after about a minute. To avoid the question, suspend BitLocker in the guest with the first of these as an administrator, shut it down and switch. Turn it on again with the second once Windows is up on the other backend:

```powershell
manage-bde -protectors -disable C: -RebootCount 1
manage-bde -protectors -enable C:
```

Raw snapshots keep a copy of the main disk, firmware settings and TPM state. Extra disks are separate. On ext4, each copy needs about as much space as the main disk currently uses. The app and `take-snapshot` show the estimate before copying. A direct switch keeps existing snapshots. When `--keep-old` leaves two raw disk sets, subsequent snapshots belong to the active one. Save any you need in an export and remove them before going back to the other set.

### Reusing qcow2 disks on the native backend

On x86-64 Linux, you can opt in to an experimental storage helper for existing qcow2 disks. Back up important data first. Shut down the machine and use the following commands. For the desktop app, set the same variable when starting Guesthouse.

```sh
GUESTHOUSE_VMM_QCOW2=1 guesthouse-vm backend work native
GUESTHOUSE_VMM_QCOW2=1 guesthouse-vm start work
guesthouse-vm stop work
guesthouse-vm backend work qemu
```

The option is off by default. Each native start with these disks needs the option, working isolation, `qemu-storage-daemon`, `bwrap` and an `env` that supports `--block-signal`, `--ignore-signal` and `--default-signal`. Guesthouse looks in `/usr/bin`, `/bin` and `/run/current-system/sw/bin`, then in absolute system directories on `PATH`. It checks that root owns the programs and their directories and that other users cannot replace them. A package can supply the tools from `/nix/store`, which Guesthouse mounts read-only in the storage sandbox when the daemon or its jail launcher runs from there.

Guesthouse checks the actual disks in a read-only sandbox before switching. If the check fails, keep using QEMU or choose a separate raw copy. You can switch back to QEMU with the option off or the storage helper uninstalled.

One isolated daemon opens each disk. Its single client is the native VMM. Backing files must be listed in the machine's settings and stay read-only. External qcow2 data files are unsupported. The switch preserves internal snapshots. Restore a snapshot on the backend that created it, especially for Windows on virtio. Allow the VM and its storage helpers to stop before using the images elsewhere. If Guesthouse reports that a save failed, check the disk before starting the machine again.

With [Throwaway](copies.md) on, the helper opens the main disk read-only. The native VMM keeps changes in a temporary file on the same drive until the run ends. The main disk can be up to 16 TiB. Extra disks keep their changes.

## Settings

`show` lists a machine's settings, with the port forwards. For a Windows machine it also says how its display driver stands and which vendor ID its next start shows Windows, as the settings page does. Going back to a snapshot puts both back as that disk had them, so `show` is how to check one. `set` changes one:

| Setting | Value | Machines |
|---|---|---|
| `cores` | a whole number, within what this PC allows. While [Use the entire CPU](guest-cpu-placement.md) is on, the cores follow this PC and `set` refuses `cores`, and `show` says so with the count kept for when it's off | all |
| `ram` | whole GiB within what this PC allows (at most 255 GiB on the native backend), or `auto` for installed Windows VMs | all |
| `vram` | the video memory cap in GiB, 0 for none | Windows |
| `sound` | on or off (PipeWire audio; on native plain/OwnLinux machines this toggles the audio helper) | Windows, macOS, Android, native plain |
| `microphone` | on or off | Windows |
| `window-speed` | on or off: whether programs in a window are shown without a copy of every frame, and on NVIDIA whether Vulkan and OpenGL present through DXGI | Windows |
| `dlss` | on or off: whether Guesthouse's NVAPI wrapper, which DLSS needs, is in System32 in place of NVIDIA's. Off for a game whose anti-cheat refuses the unsigned wrapper | Windows on an NVIDIA card |
| `start-unjailed` | on or off: on lets a machine start unjailed where the kernel can't jail it, as "Start without a jail" does in the app. Where it can, the machine is jailed either way | all |
| `throwaway` | on or off: on makes the machine start clean every time, from its disk as it is now, as Throwaway does in the app. [Copies](copies.md) says what goes and what stays. Only while it's off and installed | all |
| `screen` | 1920x1080, 2560x1440 or 3840x2160 | Windows or a powered-off [macOS machine](macos.md#screen-size-and-refresh-rate) with a compatible part |
| `refresh` | 30 to 360 Hz on Windows, [presets by screen size on macOS](macos.md#screen-size-and-refresh-rate) | Windows or a powered-off macOS machine with a compatible part |
| `network` | nat, none or bridged | not Ubuntu |
| `passt` | on or off, with NAT on QEMU (the native backend uses its own network helper instead of passt and refuses turning passt on) | not Ubuntu (QEMU) |
| `virtio-net` | on or off on plain machines: on QEMU, on makes the machine's network card a virtio one in place of the Intel e1000e, in the same slot. On the native backend a plain machine uses virtio, or Hyper-V NetVSP when `netvsp` is on, with no e1000e. Without `guesthouse-bus-helper` it uses Guesthouse-Net on plain NAT if `start-unjailed` is on, has no card if `network` is none and it has no port forwards, sound or shared folder, and otherwise the start can be refused. On Windows, takes `retry` to clear a failed virtio-net trial so the next QEMU start tries again. Only while it's off | plain, Windows (`retry`) |
| `netvsp` | on or off: on x86-64, uses the Hyper-V network card and Hyper-V settings on the native backend. Windows includes the driver (both for GPU-PV machines without NetKVM and for plain Windows VMs without GPU-PV); other guests need a Hyper-V NetVSP driver (such as Linux `hv_netvsc`). Requires `guesthouse-bus-helper`. Not for Ubuntu, macOS, Android, or Linux GPU machines. Older versions of Guesthouse can't open the machine while this is on, so turn it off before going back to one. Only while it's off | Windows, plain |
| `bridge` | the bridge's name | not Ubuntu |
| `only-through` | an interface's name such as wg0, or off, with NAT | not Ubuntu |
| `dns` | an IPv4 address, or auto | not Ubuntu |
| `share` | a folder, or `none`. Not one that holds a machine's disk, the files a disk is built on or its firmware settings, as the guest can change anything in it. A disc may be in it, as every disc is read as it is and never written. A start checks that again, for its own folder and every other machine's | not Ubuntu |
| `share-read-only` | on or off, with a shared folder: the guest can read the folder and not change it. `show` gives `share-address` too for a guest other than Windows, which the guest's WebDAV client opens | not Ubuntu |
| `auto-snapshot` | on or off: whether a start takes a snapshot first when it has a risky change to make | Windows |
| `remote-desktop` | on or off | Windows |
| `app-windows` | on or off: whether the machine gets a way in for the app windows helper, and the commands `windows` and `app` work. It counts from the next start. | Windows |
| `stream-clocks` | on or off: whether the card's memory clock is held up while another device views the machine, which makes the pictures sooner and costs the card's idle power. A running machine takes it at once. [NVIDIA](card-support.md#nvidia-caveats) | Windows on an NVIDIA card |
| `remote-view` | on or off: whether other devices on the network can view the machine through remoteman, a preview. A running machine is shared, or stops being shared, at once. Pairing a device is the app's. [Remote view](remote-view.md) | Windows |
| `ssh` | on or off | Windows |
| `vendor-id` | `retry`: a machine kept on Microsoft's vendor ID after starts without its GPU has its card maker's tried again at the next start. Some games will not start on Microsoft's. It counts from the next start. | Windows |
| `system-drive` | a whole drive of this PC to start from in place of the disk image, by its name under `/dev/disk/by-id` or any path to it, or `none` for the image. Only while it's off. See [Starting from a drive of this PC](#starting-from-a-drive-of-this-pc) | Windows on an NVIDIA card |
| `allow-mcp` | on or off: whether `ruxn-mcp` may see and control the machine's screen. Nothing below counts without it | all |
| `allow-mcp-exec` | on or off: whether `ruxn-mcp` may run commands in the guest. See [Commands and files for ruxn-mcp](#commands-and-files-for-ruxn-mcp) | all |
| `allow-mcp-admin` | on or off: whether those commands may ask for administrator rights, with `allow-mcp-exec` on | all |
| `mcp-cp-max-mib` | the largest file `ruxn-mcp` may copy, from 1 to 512 MiB, or `default` for 64 | all |
| `backing-files` | the files a disk built by hand on another file is built on, nearest first, with a colon between them, or `none`. See [A disk built on another file](#a-disk-built-on-another-file) | all |

These are the settings pages' own checks, and a running machine refuses what the page greys out, which is all of them except `screen` and `refresh` on Windows, `window-speed`, `dlss`, `remote-desktop`, `ssh`, `app-windows`, `remote-view`, `stream-clocks`, `vendor-id` and the ones for `ruxn-mcp`, which count from its next request. `app-windows` can be changed at any time, and a running machine has it from its next start. The first two take effect at once if Windows is up on the display driver, as they do in the app, and `window-speed` and `dlss` at the next start. `remote-desktop` and `ssh` reach Windows at once if it's running, and `set` waits for that and says how it went. Otherwise they reach it at the next start, or at the install of a machine that hasn't been installed yet. Everything else in a machine's settings is still the app's, such as HDR, core pinning, Use the entire CPU, the clipboard, USB devices and snapshots.

`auto-snapshot` can be changed at any time, and it counts from the next start. A machine that was never told is off, and `show` says which. A throwaway takes none, whatever it says, and `show` says so.

`forward` adds or removes a port on this PC that reaches a port in the guest. It can only be changed while the machine is off.

## A disk built on another file

The disks Guesthouse makes stand alone. A disk you built on another file yourself, with `qemu-img create -b` or `qemu-img rebase`, starts only once the machine's settings name that file: `set NAME backing-files FILE`, with each file it's built on, nearest first, if there are more. `set` takes them only if they are the files the disk's header names, and records each with its format. A start compares the header with the settings and refuses a disk whose header names anything else, as QEMU writes the disk, header and all. A machine from before this setting names none, so its first start after an update says which file its disk names, and `set` records it. A copy of the machine names the same files.

## Starting from a drive of this PC

A Windows machine on an NVIDIA card can start the Windows that is already on a drive of this PC, the one the PC also starts from by itself. **This has run with a pretend drive only, which had a copy of a virtual machine's Windows on it. It has not run with a PC's own drive yet.** Have a copy of what is on the drive before you try it.

```
guesthouse-vm set NAME system-drive DRIVE
guesthouse-vm set NAME system-drive none
```

DRIVE is the drive's name under `/dev/disk/by-id`, or any path to it. It has to be a whole drive with a GPT partition table, an EFI partition and a Windows on it. A drive this PC runs from, mounts or uses in any other way is refused, and so is one another machine has. `none` goes back to the disk image, which is as it was left. The app has the same as Starts From on the machine's Storage page. `show NAME` names the drive and says what stands against a start from it now.

### Before the first start

`set` prints these steps, with the token for the last one and where this PC keeps it. Start this PC from the drive, and in that Windows:

1. Run `powercfg /hibernate off` as administrator. It turns Fast Startup off too. With either on, Windows can save its session on the drive, and taken up on other hardware that damages what is on the drive. A start looks for a saved session on the drive before the VM has it, but can't see one on a drive that BitLocker locks, so don't leave this step out there.
2. If BitLocker is on, have its recovery key at hand. The key is in the PC's TPM, which the VM doesn't have, so Windows asks for the recovery key at each start in the VM, and again when a start restarts Windows. Or suspend BitLocker.
3. Install NVIDIA's driver of the version the machine uses, which `set` names.
4. Install Guesthouse Tools with this version's setup, and put the token in `C:\ProgramData\Guesthouse\token.txt`. The setup puts in Guesthouse's display driver too, so Windows may have one more screen when it starts the PC itself.
5. Turn it off with Shut down, and start this PC from its own drive again.

### What a start does to that Windows

It first asks Windows whether hibernation and Fast Startup are off. If either is on, or there is no clear answer, it shuts Windows down again and says what to run. Nothing is put in before that.

Then it looks after what is Guesthouse's own: its folders under `C:\Program Files` and `C:\ProgramData`, its service and tools, and a copy of NVIDIA's driver in `C:\Windows\System32\HostDriverStore`, which only a VM reads. The copy goes in at the first start and again when this PC's driver changes, and Windows restarts once for it. It leaves no scheduled task and nothing for the next boot, as that may be the PC's own.

It puts nothing in System32, SysWOW64, Windows' driver store or NVIDIA's profiles. It compares NVIDIA's files there with the machine's driver, and says which version to install if they differ, as programs may not find the GPU then. Guesthouse's display driver is used if Guesthouse Tools' setup put it in, and a start never adds, updates or removes it. The sign-in, Remote Desktop, SSH, Defender, the firewall and the 50 MB limit on a shared folder's files stay as they are.

Two things to know. The agent adds a word to the name Windows keeps for its basic display, as it does in every guest. And a Windows that takes the PC's clock for local time shows the time in UTC in the VM until it sets its clock from the internet.

A shutdown has ten minutes, as Windows may be in the middle of an update. If Windows took it and is still on after two, the VM's power button asks once more.

### What such a machine doesn't have

Until it's set back to its image, these are refused: snapshots, also the automatic ones, throwaway, `duplicate`, `export`, growing the disk, installing again, recipes, `lean`, `scan-all`, `backing-files`, and `command`, as nothing would hold the drive then. So are the settings that a start would put in Windows: `window-speed`, `dlss`, `remote-desktop`, `ssh`, `vendor-id`, `remote-view` and `app-windows`. Dropping files on its screen and this PC's printers are left out too, as they need a change to its firewall or its printers. Plugins put nothing in Windows. The image, its snapshots and its settings stay as they are.

An import never takes over the drive of another PC, and a [report](reporting.md) leaves the names of your drives out.

A machine set to a drive by 0.20 to 0.22 keeps its setting. Those versions didn't note which partition table the drive has, so choose the drive once more before the next start. `show` prints the command.

## A snapshot before a risky start

This is off until you turn it on for a machine, with `set NAME auto-snapshot on` or the switch in its Snapshots settings. A snapshot needs the machine off, so a Windows machine with it on takes it as `start` begins, before QEMU runs. It does so only if a change is due that can leave Windows unable to come up, and no successful start has met that change yet:

- Windows is to write the driver package for its card maker's vendor ID, or this is the first start that shows that ID.
- The disk is due to move to NVMe, or is on NVMe and has not started there yet.
- The disk is due to move to virtio, or is on virtio and has not started there yet.
- A new build, or a new host driver, has files to put in the guest.
- A new build of the display driver is to go into Windows.

A start with none of these due takes none, and costs a few small reads. The snapshot is the machine's own, named for what it is before and when, such as `Automatic: before the vendor ID, 23 Nov, 14:05`, and it replaces the one before it. Snapshots you took in the app are never touched. A snapshot that can't be taken, as something else has the disk open or there is no room, is said as a note and the start goes on. A disk that isn't a qcow2 file can't hold one, so it gets none, and the app's settings say so. It also holds the machine's notes about its guest (which vendor ID it shows, and where its disk is), so going back puts them back with the disk.

If that start then fails, `start` says so and tells you the snapshot, and `go-back NAME` goes back to it. It shows what is lost and does it with `--yes`. The machine must be off. A later start that works clears the offer, and so does going back. A start right after going back to a snapshot takes no automatic one, as the snapshot you went back to already is that disk: if the start fails, that snapshot is the one offered, and the automatic snapshot there was stays. `snapshots NAME` lists them all, with the automatic one marked.

## A performance profile

`set NAME profile light`, `balanced` or `gaming` sets the machine's cores, its RAM and Core Pinning in one go, sized for this PC, and says what they came to. The machine must be off. Light is a quarter of the cores (2 to 4) and an eighth of the memory (4 to 8 GiB), for a machine that runs beside your work. Balanced is half the cores (up to 8) and a quarter of the memory (8 to 16 GiB). Gaming pins the machine to the cores Core Pinning uses on this CPU, one core each, which on a CPU whose cores are all alike is every core but the two this PC keeps; it has half the memory (8 to 32 GiB). Each is held within what the machine may have on this PC. The app has it as Performance Profile in the machine's Hardware settings. While Use the entire CPU is on, the cores follow this PC, so `profile` is refused until it is turned off in the app.

Nothing is kept of the choice. `show NAME` says `profile` with the one whose three settings the machine has, and `custom` once `cores` or `ram` was set to something else.

## Set RAM automatically

With the VM off, `guesthouse-vm set NAME ram auto` turns on **Set RAM automatically** under
**Hardware → Processor and Memory**. On PCs with up to 32 GiB of effective RAM,
start with half, rounded down to whole GiB. Above 32 GiB, start with 16 GiB. Both targets
can be lower when Linux needs room. Of what is free, Linux keeps what
[`host-ram`](#a-pc-that-only-runs-machines) has it keep: a quarter of a desktop's RAM, a tenth of a
server's. Guesthouse also checks other VMs, visible cgroup v2 limits and current free space. If even
4 GiB for Windows will not fit, free some memory and try again. Regular builds keep this amount until shutdown.

`show NAME` includes `ram-manual`. While off, `ram-start-now` estimates the initial grant and
`ram-start-limit` shows the automatic startup limit after reserves. In the Windows live preview,
`ram-ceiling` shows the address limit after allowing for the GPU window and the Q35
PCI address range. With a 1 TiB host, a 16 GiB start and a GPU window at 1 TiB,
the preview can address up to 964 GiB. Only the initial 16 GiB is claimed at launch. In other builds
it reports the startup capacity. These estimates appear only if a start fits. They reserve
no pages. The actual grant depends on headroom and the memory device.
While running, `ram-this-run` gives the detected boot size. In a live session `ram-current`
shows the driver's acknowledged grant when available. Linux may back fewer pages.

Turn the switch off to restore the saved amount. Setting a number or choosing a performance
profile replaces it and turns off automatic sizing. Standalone QEMU commands require a fixed size.

### Windows live memory preview

The optional `guesthouse-app-core/live-ram-preview` Cargo feature is for disposable Windows
disk images on Linux. Build the app and task together. Leave it off for normal use. It only
applies to a direct start with automatic RAM enabled. A Windows restart shuts down the VM.
Start it again to recheck memory. Avoid Windows updates that require automatic reboots.
Extra address space disables hibernation for that run.

On a 16 GiB PC with enough free RAM, Windows starts at 8 GiB. A busy application can
take it above 8 GiB. If Linux needs memory or the desktop stays idle, Windows can give
back enough to fall below 8 GiB. The same policy scales with the PC. The task checks
Linux about once a second between requests. A rapid drop near the reserve or a shortfall
brings the next Windows check forward. This cannot guarantee a deadline for freeing RAM.

The Windows Dynamic Memory driver and OS must agree. Page output or high commit use
blocks cuts. Idle returns slow down below the initial grant and keep at least 4 GiB.
A device without an extension can only return a quarter of its initial amount. Each
increase needs fresh Linux headroom after the reserve, other VMs and unbacked grants.
A missing counter or an unconfirmed change stops adjustments. To leave the preview,
shut down fully and turn the switch off.

## A snapshot before every start

`set NAME start-snapshots N` takes a snapshot before every start and keeps the last N, from 1 to 30. It works for Windows and plain machines and for Ubuntu installed on the native backend. Use `off` to stop it. The app has it as Snapshot Before Every Start in the machine's Snapshots settings. Each is named `Automatic: before a start`, or for the change it is before where the setting above has one due, and the oldest is deleted as a new one comes. Snapshots you took are never touched, and turning it off leaves the ones it took.

The rest is as above. If a start fails, the newest one is offered and `go-back NAME` goes back to it. The next start takes none over it, as the disk may hold part of what the failed start did. A start right after going back takes none. One that can't be taken is said as a note and the start goes on. A snapshot holds what the guest has changed since it was taken, so the disk file is larger for each one kept. On a raw disk each one is a copy of the disk in a file of its own, which takes as much room again on a drive that can't share the blocks. Only the main disk, the firmware settings and the TPM go back: Android's data, a Mac's OpenCore disk and extra disks stay as they are, which `go-back` says. A throwaway, a machine that starts from a drive, and Ubuntu on QEMU take none before starting. A plain machine's start counts as done once its VM runs, as nothing in its guest says more.

`snapshots NAME` gives each snapshot's tag in brackets. `take-snapshot NAME SNAPSHOT` takes one by that name, as Take Snapshot does in the app. `go-back NAME SNAPSHOT` goes back to the snapshot of that name, or of that tag when two share a name, and `delete-snapshot NAME SNAPSHOT` deletes it. Both say what is lost and do it only with `--yes`. All three refuse where the app's Snapshots page does: while the machine is running, a throwaway's run included, or busy with a task, and before its install has finished. On a throwaway, which is off, they change its clean state, as [Copies](copies.md) says. For Ubuntu on the native backend, the snapshot includes the raw disk and its UEFI settings.

A change made to a running Windows with no start after it, such as installing the display driver from the settings, takes no snapshot, as there is no moment to take one. Starting a machine with your own QEMU command from `command` takes none either.

## Setup

`setup` does what the first-run wizard does for GPU machines. It looks at the PC and prints each check as the wizard shows it, and stops if one failed. It then copies NVIDIA's driver files from the installer you give with `--driver`, which is the `.exe` for the version it names, and writes down the card. With more than one NVIDIA card it takes the best supported one, as the wizard does, unless you name one with `--card`. That is the card a machine runs on when it wasn't given one of its own. New Machine, a machine's settings and `new --amd-card` can give a machine any of the NVIDIA cards. An AMD or Intel card's driver isn't part of `setup`. `new` unpacks it, with `--amd-driver` or `--intel-driver`.

I couldn't run `setup` on a real card, because the PC I tried this on has none. Its checks, the copy of the driver and the choice of the card are tested with pretend cards.

## What it doesn't do yet

Headless tests covered a plain machine from `new` to `remove` and a guided Ubuntu Server install on the native backend without a GPU. GPU operation without a window and headless Windows installation remain unverified here.

A plain VM that you install by hand has no screen here either, and a disc that waits for a key, as Windows' does, gets no key. QEMU's own monitor socket in the machine's run folder can send one, but Guesthouse doesn't wrap that yet.

## Getting in

There's no screen. QEMU runs with no viewer, and the machine runs the same. To use Windows you go in over the network, with Remote Desktop or SSH. A new Windows machine has Remote Desktop on from its install, and SSH if you made it with `--ssh on`.

1. With the machine off, forward a port on this PC to the guest's: `guesthouse-vm forward NAME add tcp 3389 3389` for Remote Desktop, and `guesthouse-vm forward NAME add tcp 2222 22` for SSH. It takes effect at the next start. It's `hostfwd` on QEMU's own network, so it only listens on the PC the machine runs on: `127.0.0.1:3389` there goes to port 3389 in Windows.
2. Start the machine, and connect Remote Desktop to `127.0.0.1:3389` on that PC, or run `ssh -p 2222 USER@127.0.0.1` there. From another PC, tunnel it first, with `ssh -L 3389:127.0.0.1:3389 -L 2222:127.0.0.1:2222 you@host`, and connect to the same ports on your own PC.
3. Sign in as the machine's account. Its name is `gpupv` unless you chose one with `--user`, and its password is in the `windows-password` file in the machine's folder, which `show` names. Windows asks for it before the session starts. SSH also takes any key in `~/.ssh/id_*.pub` on the PC the machine runs on: the install puts those in `C:\ProgramData\ssh\administrators_authorized_keys`, and each start adds one that's new. A key you use from another PC has to go in that file too. SSH starts you in Windows' command prompt.

Windows lets Remote Desktop and SSH in from one address only: this PC's end of QEMU's private network, which is where every forward comes from. So a forward is the way in, whatever the machine's network. With `set NAME network bridged` the guest has an address on your network too, and neither answers there. If you want that, open the port in Windows' own firewall yourself. Guesthouse doesn't touch Windows' own rules.

A machine made before this version keeps what its Windows has until you choose. `set NAME remote-desktop on` turns it on, at once if the machine is running, and `show` says `not set` until then. A guest without OpenSSH gets it from this PC when you turn SSH on, so it needs no internet. Turning SSH off stops it and closes its port, and leaves the program in Windows.

Remote Desktop signs into the same session the machine's screen shows, so in the app the window shows Windows' lock screen while you're connected, and after you leave, until you sign in there again.

## Running commands and copying files

`exec` runs one command directly inside a running guest without a shell, streaming raw stdout and stderr (or emitting a single JSON object with `--json`) and passing the guest's exit status back to the caller, as [Exit codes](#exit-codes) says. `cp` copies one regular file to or from a running guest (`NAME:PATH` on one side and a local path on the other). Pass `-r`, `-R` or `--recursive` to copy a directory tree in either direction over `agent.sock` v2 as an uncompressed PAX `tar` stream once the guest advertises the `cp_dir` feature; only regular files and directories are copied (source files with multiple hard links are serialized as independent regular files), while symbolic links, archive link records, special files, absolute or escaping paths, Windows-unsafe names and overwrites of existing targets are refused, entry counts and total bytes are bounded while streaming, and unfinished staging folders are removed on abort. Older guests or non-`agent.sock` transports fail cleanly before anything is transferred.

`--env K=V` sets an environment variable for the guest command, which places `V` in `guesthouse-vm`'s command line where other local users can read it from the process list. For secrets, set the variable in your own environment and pass `--env K` instead: `guesthouse-vm` reads `K` from its own environment and fails with an error if it is not set there.

Without `--stdin`, the guest command gets immediate EOF on standard input and `guesthouse-vm` does not read its own standard input. With `--stdin`, `guesthouse-vm` streams raw binary standard input to the command over `agent.sock` v2 alongside `stdout` and `stderr`, using bounded buffers and backpressure, and marks end-of-file with an empty `DATA` frame. It works in both live and `--json` modes, finishes cleanly when a guest command exits early without reading all input, and requires a listening `agent.sock` with up-to-date Guesthouse Tools (older guests, older brokers, a dead `agent.sock`, and non-`agent.sock` v1 transports fail with `start_failed` before reading standard input or starting the command).

When the machine is running and its run folder contains a listening `<run_dir>/agent.sock` — verified not to be a symbolic link, confirmed to be a Unix socket, and owned by the current user — both `exec` and `cp` connect over `agent.sock` using the v2 broker protocol for any machine kind (Windows, Linux, or plain). Otherwise — including when a dead `agent.sock` is left behind after the broker was killed, with no live broker waiting on it — they fall back to the verified loopback TCP agent forward on port 8765 (`frames1` upgrade) for Windows guests, or hardened SSH stdio (`guesthouse-exec-agent`) for Linux guests, without deleting the socket file.

When the guest's agent ends, what ran through `agent.sock`, or may have been started, ends with `connection_lost`. Until the next agent is there, as after an update of Guesthouse Tools or a restart of the guest, `exec` and `cp` wait for it for up to 40 seconds, and a command no longer than its `--timeout`. They end with `agent_unreachable` if it doesn't come, which says that nothing was started, so asking again is safe. A command's time counts from when you ask, with the way to the guest and that wait in it, and the guest has what is left of it. If it is up before the command was sent, `exec` ends with `timeout` and the message says that nothing was started. Ctrl+C ends the wait at once. A machine whose agent hasn't been there since its start isn't waited for, unless you say so. The wait is for the machine as it runs when you ask: if it is turned off meanwhile, `exec` and `cp` end with `vm_not_running`, also if it has been started again or another machine has its name by then.

### Waiting for a machine that starts

With `--wait`, `exec` and `cp` wait until the machine's agent answers, for 2 minutes at most, or for as long as the duration after it says (`--wait 5m`). It is for a machine that is starting, or on its way back:

```sh
guesthouse-vm start NAME --no-wait
guesthouse-vm exec NAME --wait --desktop -- konsole
```

- The wait doesn't count as the command's time: `--timeout` begins once the command is on its way. A try that is under way when the wait is over still goes on for a moment, as it may be the one that comes through.
- With `--desktop` it goes on until the desktop session is there too. On Windows it always does, as each command runs in that session.
- `--wait` starts no machine. One that is off, or is turned off once it ran, ends with `vm_not_running` at once, and a plain machine without the Linux GPU, which has no agent, with `agent_unreachable`.
- Only what is sure not to have started is asked again: no agent, no session, or no VM yet, or an agent that is `busy` with as many commands and copies as it takes at once, as when many waited for it. When the time is over, you get the last of these.
- A restart of the guest is waited out, also while it signs its user out and shuts down. What had already got to the guest's agent by then and was at work, or about to start, ends with `connection_lost` and isn't asked again. That is also what you may get for a command that was only on its way there, if the agent can't say any more that it didn't start it: when the guest crashes or is reset, when many commands were cancelled right before, or in a guest with older Guesthouse Tools.
- Ctrl+C ends the wait.

A word right after `--wait` that reads as a duration is one, so for a machine or a file with such a name put `--wait` last.

### Programs of the desktop

A command in a Linux guest has the user's rights, but none of what a program of the desktop finds in its environment, so it can't open a window. With `--desktop` it has that: `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`, `WAYLAND_DISPLAY`, `DISPLAY`, `XAUTHORITY`, `XDG_CURRENT_DESKTOP`, `XDG_SESSION_TYPE`, the language, and what else the session's own systemd has about the look, the toolkits and the graphics driver. Other variables of the session, which may hold tokens, stay out. What you set with `--env` counts before all of it.

- The session is the one that logind calls active, on Wayland or X11, of the user that commands run as. Another user's is never taken. A login screen is no session, and a locked session is one. Without a session nothing is started, and the error is `no_desktop_session`.
- Someone who is signed in to two desktops at once, as on the screen and over the network, has one systemd for both, and it has the display of the one that started last. If that isn't the session the command would run in, and that session's display can't be told otherwise, nothing is started either, and the message says so.
- The command isn't a part of the session's own scope. It ends with its `--timeout` or your Ctrl+C, and all it started with it, windows too. What another program starts for it, as when it asks the desktop to open something, isn't its own and goes on.
- `--desktop` and `--admin` don't go together.
- On Windows every command runs in the desktop session, so there it changes nothing.
- The guest needs up-to-date Guesthouse Tools. An older one is never asked to run the command without the desktop: the error is `start_failed`, and the message says what to update.

### Why a program crashed, hung or drew slowly

With `--lens`, a Windows guest watches the command while it runs: a crash, a hang before its `--timeout`, slow frames, and the video memory it takes. When it ends, `exec` prints one line about it on stderr, after the command's own output:

```sh
guesthouse-vm exec NAME --timeout 60s --lens --lens-pdb-path 'C:\game\pdb' -- 'C:\game\game.exe'
```

```text
guesthouse-vm: Lens: frame_stall in game.exe!Tick, 3480 frames, p50 16.6 ms, p95 16.9 ms, slowest 48.5 ms, 3 slow, GPU 14.2 ms of 16.6 ms a frame, GPU-bound
```

- `--lens` alone is `--lens auto`: a guest that can't do it, as a Linux one, runs the command without it. With `--lens on` nothing is started there, and the error is `start_failed`. Without the option, or with `--lens off`, nothing is watched.
- The first word is what stood out most, in priority order: `crash`, `gpu_stall`, `vram_cap`, `hang`, `render_fault`, `frame_stall`, `program_failed`, or `quiet` for none of them. It is `unknown` if nothing was seen but not everything could be watched. A timeout counts as a hang unless the process that presented the most frames presented one within the last 500 ms. A game can keep drawing while its logic hangs, so in an otherwise quiet run Lens still suggests `inspect hang.stacks` when stacks are available.
- On stderr, the GPU clause pairs GPU time and frame time from the same frames of the same process (never mixing one process's GPU median with a pooled multi-process `frames.p50_ms`), and appends `, in the last N s` when judged on a clean trailing stretch after ring wrap-around.
- `--lens-depth light|deep` chooses how closely Lens looks, and turns `--lens` on by itself (like `--lens-pdb-path`, and rejected together with `--lens off`):
  - `light` (the default with `--lens`) takes one `COMMIT` row per completed Kosmodrom commit plus any applicable `PART`, `WAIT`, `SHOW`, `SHOWN`, `SKIP`, and `PIPE` rows without adding GPU timestamp heaps inside Metal command buffers. It turns the Mac helper's telemetry on for the duration of the command through an expiring lease in `<run_dir>/lens-ask` with no VM restart needed; when the command exits (or if the CLI is killed) the lease clears or expires and the helper returns to quiet, and two concurrent commands do not turn each other off. Because the lease is shared across concurrent commands, a simultaneous `deep` capture can affect a concurrent `light` command's timings.
  - `deep` adds GPU timestamp heaps inside Metal command buffers, samples a subset of frames for per-frame station tracking (`frame.way`), and records grouped pass timings (`gpu.passes`). It can add noticeable overhead and should only be used when diagnosing where time inside a frame or pass went.
- `--lens-pdb-path` names a folder in the guest with the program's `.pdb` files, or one such file, so that functions have their names. It can be given up to 8 times, and turns `--lens` on by itself. It has to be a path on a drive of the guest, such as `C:\game\pdb`. Nothing is looked up over the network.
- For a crash, Windows has to write a dump, which it doesn't by itself. While the command runs, the guest has Windows write a small one for programs with the names of the command's own, in `%LOCALAPPDATA%\CrashDumps` of the user. Windows keeps the last 10 of a program. If the command itself ends with the crash, `dump_path` in `--json` says which file it is. If `LocalDumps` is set up in the guest's registry already, that setting counts and stays as it is. Don't set it up with a command that runs with `--lens`, as it wouldn't outlast a restart of Windows.
- A program that draws no frames on the screen, as one that only computes, has a `frame.profile` in `--json` too, if it ran long enough for one. Its `frames` is `null`, and its `hotspots` are what took the most time in the whole run.
- `frame.profile` also says if its data has gaps: `events_lost` and `dropped_buffers` are what Windows lost as it was too busy, and `cap_drops` is what the guest had to leave out, as it came far too late or there was too much of it. Times and hotspots are then of a part of the run. `lens_events_dropped` counts all three too.
- In a hotspot, `on_ms` is how long threads ran in slow frames, and `off_ms` how long they stood still. `ready_ms` is the part of `off_ms` in which a thread could have run on, but other threads had all the processors. A guest whose processor can't sample, as on a Mac, measures this from the switches of threads, and says so in `lens.status`. A time then counts to the place where the thread stopped: for one that Windows took the processor from, that is a sample of what it ran, and for one that waits, the wait its work led to.
- With `--json` there is no such line, and the object has all of it: `lens_digest`, the events behind it in `lens_events`, how many of them were left out in `lens_events_dropped`, and the guest's clock in `clock_sync`. They hold names of programs and functions of the guest. All of it is the guest's word, apart from what a Mac adds: each event of the guest's has `source` as `guest`, and an `id` that no event of the host's own log has.

On macOS, `guesthouse-pvg-host` pre-opens `lens-ask`, `lens-gpu.bin`, and `lens-events.jsonl` before entering Seatbelt and stays idle at near-zero CPU until `exec --lens` asks through `lens-ask`. When Kosmodrom is running, the CLI waits for the helper's start acknowledgment (up to 200 ms) and for an end-of-command flush acknowledged only after draining the dylib queue empty (up to 300 ms), carrying both handshake outcomes into `gpu.frames` and `lens.status` (skipping the wait when the helper is older or Kosmodrom is inactive). If the start handshake is not acknowledged, pre-command machine-log baselines (`gpu.pipelines`, `gpu.present`, `gpu.fault`, `gpu.queue_stall`) are not known and are omitted rather than attributed to the command; if the end drain was capped, failed, or timed out, `bound` and `lens_digest.gpu` are withheld. `guesthouse-vm set NAME lens-events on` stays available to keep the machine text log always on from VM start, while the GPU row drainer follows the depth requested in `lens-ask`. With a current guest and helper within the same helper epoch, `clock_sync.counter_*` (`CNTVCT_EL0`) joins against the helper's `counter_offset` to align guest and Mac timestamps without depending on wall clocks; frames that cross a VM pause or an uncertain `counter_offset` transition are excluded from every number. Without counters (older guests or a restarted helper epoch lacking `counter_offset`), the command window falls back to the CLI's monotonic bracket trimmed to the guest's QPC duration, and per-frame mapping falls back to host/guest wall-clock bracketing. A guest frame counts only when it overlaps the command and both endpoints fall within the command's start and end with a tolerance of at most one frame (capped at half the command span).

Host events (`source: "host"`) and new digest fields:

- `lens_digest.gpu` (`{frame_ms, busy_pct, bound}`) and `gpu.frames`: GPU time is the union of Metal submission (`COMMIT` and `PART`) intervals for this process across queues between two Present starts (never the sum, as queues overlap; when an older host library reports GPU start `0` with a valid end, such as ray-tracing build commits, the start is estimated only when a valid submit timestamp is present, using the later of submit and the previous completed submission's end on that queue in commit order, and counted in `starts_estimated`; commits missing GPU timestamps or lacking a submit time leave their stretch uncovered in `unstamped_commits` instead of counting as idle). Work during that interval can belong to a different picture. Busy measures elapsed overlap over the process's measured frame windows and can include synchronization and gaps within a submission. A GPU running at a lower clock can occupy most of the interval with little work, making `busy_pct` look higher than the actual load.
  - `bound` is a single run-level heuristic over the same measured frames: `gpu` if the median of per-frame `(GPU time / frame time)` is at least `0.85`, else `cpu` if `busiest_thread_ms / median(frame time)` is at least `0.85` (only when `busiest_thread_ms` belongs to that process, or when only one process presented), else `wait`. When median `(GPU time / frame time) < 0.85` and `busiest_thread_ms` is absent or cannot be attributed to that process (for example, an unscoped CPU profile when multiple processes presented frames), CPU load is not known and `bound` is omitted. Note that a ratio of two independently rounded medians (`frame_ms` and `frames.p50_ms`) need not equal the median of per-frame ratios. Vsync/display pacing, a frame cap, sleeps, locks, and CPU work spread across threads can all look like `wait`. Because the guest supplies one median for its busiest thread across the run and cannot say which individual frames were CPU-limited, per-frame counts report only `gpu_bound_frames` (and per-frame `gpu_bound` on up to 8 `slowest` frames).
  - `covered_pct` reports the share of measured frame time covered strictly between the first live clock line and the last live clock line (never before the first clock line, never extended past the last one, and never inferred from header metadata alone), discounted for sequence-local lost rows and lost parts (with a torn slot holding a known missing `PART` counted once). Below `95%`, `bound` and `lens_digest.gpu` are omitted and `incomplete_reason` explains why — with one exception: if the start of the run was overwritten by ring wrap-around and the surviving tail up to the command's end is one continuous lossless stretch of at least 5 seconds and 300 frames (with zero lost rows, lost parts, unstamped commits, or coverage gaps inside it), Lens judges `bound`, `busy_pct`, `gpu_ms`, `frame_p50_ms`, `gpu.passes`, and `lens_digest.gpu` from that stretch alone, reports `"stretch": {"from_ms", "to_ms", "frames"}` in `gpu.frames` while keeping `covered_pct` for the whole run, and appends `, in the last N s` on stderr. Any loss inside the stretch withholds the verdict as usual.
  - `others_busy_pct` measures other processes' GPU union over the same measured frame windows; because processes can overlap, `busy_pct` and `others_busy_pct` can add up to over 100 %. When multiple processes present frames, `lens_digest.gpu` selects the process with the most GPU time (then most frames). When a known guest PID has no valid GPU intervals, whole-machine GPU activity is never substituted for it; when no guest PID is known at all (e.g. an older guest or zero-frame compute run without a PID), `gpu.frames` is marked `scope: "machine"` and kept out of `lens_digest.gpu`.
  - Shader pipeline waits (`pipe_waits`) on slow frames are clipped to each frame's interval and ranked by overlap (`wait_ms`, plus `total_wait_ms` when a wait spanned multiple frames).
- `lens_digest.faults` and `render.fault`: host-side `SKIP` rows, refused pipelines (`PIPE`, deduplicated so a failed build and its waiters count as one refusal), and Metal command-buffer errors (`COMMIT`/`PART` with a non-zero error) belonging to any command PID (including non-presenting child processes) become one `render.fault` event per kind (`source: "host"`, `"effect": "missing"`), counted only if completed before the command's end (`PIPE` build or wait end, `COMMIT`/`PART` GPU end, `SKIP` time: zero tolerance after command end under exact clock alignment; excluding the final 250 ms under estimated alignment so teardown errors from `--timeout` or process exit are not blamed on the program). Their count is added to the guest's `lens_digest.faults` (the host does not recount guest fault events; guest errors with `"effect": "unclear"` are logged without counting toward `faults` or raising the signal) and raises the signal to `render_fault` where its precedence is higher. When a failed `PIPE` row uniquely matches a same-PID (or unambiguous unscoped) `kosm_pipeline_refused` log row, the matched machine log row is removed from `lens_events` to avoid duplication; unmatched refusals remain as `gpu.fault`.
- `frame.way` (`--lens-depth deep` only): ranks all measured frames from `frame.times` (up to 5 slowest across all frames, plus `"median"` choosing the traced frame nearest to the median duration and preferring one outside any overwritten ring prefix; without `frame.times` intervals, sparse `frame.way` rows are listed without `"median"` or `"slowest"` picks). Each selected frame that has a guest `frame.way` row is traced across eight stations with `start_ms` and `dur_ms` under one frame number: `game` (present to present start), `present` call, `handed_to_kosm` (commits handed over just before `Present_Start` keep a small negative `from_present_ms` and omit `dur_ms` if encoding start is absent), `encoding`, `gpu_wait`, `gpu` (starting at the earliest `PART`, with both the present commit's GPU time and the frame-wide `frame_gpu_ms` union), `composition` (linked via guest `frame.read` or a unique cross-process `WAIT` row whose consumer `COMMIT` exists), and `shown` (`SHOW` to `SHOWN`). Any selected slow frame that the guest did not sample in `frame.way` is kept with `not_traced: true`, its frame number, duration, and (unless overwritten) frame-level `gpu_ms` rather than being dropped or replaced; a slow frame from the overwritten prefix of a wrapped ring reports `reason: "rows_overwritten"` and omits GPU time. Every commit, `PART`, `SHOW`, `SHOWN`, and cross-process `WAIT` link requires a unique 6-tuple `(epoch, pid, ctx, open_serial, queue, commit_no)` match (and an existing reader/waiter `COMMIT`); ambiguous or missing links are marked `missing: true` with `status: "not_shown"` (only when a later frame was read, including frames sharing one reader commit) or `"not_known"`, never guessed by timestamp. Direct-flip `SHOW` is checked before cross-process `WAIT`. Note that `frame.read` identifies the latest picture written at the moment of DWM's commit, not a proof of what the GPU sampled. Raw guest `frame.way` rows are removed only for PIDs whose host `frame.way` summary survived the host byte budget (and `frame.read` only when every produced `frame.way` summary survived); if a host `frame.way` event is trimmed to fit 4 KiB, `traced` matches the surviving frame count.
- `gpu.passes` (`--lens-depth deep` only): groups render passes and compute dispatch groups by shader library hash (for a compute group, the dispatch with the most threadgroups), kind (`render`/`compute`), and size, clipping every `PASS` row (including zero-duration passes) and `unmeasured` count strictly to the exact measured frame windows (or command window for zero-frame runs) so numerator, denominator (`gpu_union_ms`), and `frames` cover the same time and process. Reports `count` / `groups` and `dispatches` (or `draws`) separately, `total_ms`, `per_frame_ms`, `share_pct`, `mixed` (`op` bit `2`, groups that ran several shaders), `helper` (`op` bit `4`, groups whose time includes helper-added dispatches), up to the top 16 groups, and `unmeasured` passes/dispatches missing from `PASS` rows (heap exhaustion, the 256-row per-commit cap, or other unmeasured samples). Copies, fills, and builds between barrier points are in a compute group's time, not its count. Unknown `op` bits from a newer host library are noted as `unknown_detail` rather than treated as an error. Passes may overlap across queues, so shares can add up to over 100 %. Times are per render pass and per group of compute dispatches between guest barriers: there is no time per draw inside a render pass and none for a single dispatch among parallel ones.
- Whole-machine host events remain as before: `gpu.vram` (which also fills `lens_digest.vram` with `source: "host_metal"` when Metal measures more than Windows sees), `gpu.pipelines`, `gpu.present`, `gpu.fault`, and `gpu.queue_stall`. On-demand activation records pre-existing lost contexts, lifetime pipeline counts, VRAM, and present state as baselines before recording begins and flushes updates before the CLI reads, so pre-command state is not reported as new activity.

#### What faults Lens can and cannot tell

| Fault | Seen by | How |
|---|---|---|
| Metal refused a pipeline or library | host | `gpu.fault` (`kosm_pipeline_refused`) when unmatched, or `render.fault` (`render_fault` signal, removing the matched `gpu.fault` log row) when tied to a command PID |
| A draw or dispatch left out for a failed pipeline or library | host | `SKIP` rows with PID -> `render.fault` |
| Metal error in a command buffer, lost context | host | `COMMIT`/`PART` error -> `render.fault`, and passive context-loss monitoring -> `gpu.fault` / `gpu.queue_stall` (distinct routes that need not coincide) |
| Driver left a call out (too many groups, unsupported) | driver | ETW -> guest `render.fault` |
| Stand-in kernels used instead of real ones | driver | ETW -> guest `render.fault` |
| D3D call that returned an error, or Present error | driver / DXGI | ETW -> guest `render.fault` |
| Wrong visual or compute result without any error (for example `mip_array_uav` with driver 0.4.9.0) | nobody inside | Only the program's exit code (`program_failed`) or an image comparison against a reference |

#### Limits

- Budgets and ownership: the guest enforces its own capture caps, and the Mac CLI enforces all final limits on every path (even when the host adds zero events): `lens_digest` is capped at 600 UTF-8 bytes, guest events at 48 KiB total (4 KiB per event), and host events at 24 KiB total (4 KiB per event). Guest-supplied `lens_digest.gpu` is always cleared, and any guest event ID using a host prefix (`h-...` or `h<digits>-...`) is prefixed with `g-`.
- `lens-gpu.bin` is a bounded sparse ring (`0600`) in `<run_dir>` with 64 MiB of 128-byte slots (`524,288` slots; reader cap `1,048,576` slots / 128 MiB) plus a 128-byte header. It allocates disk blocks only as slots are written and is removed on the next fresh VM start to reclaim disk space. `rows_lost` sums sequence-local host library overwrites, writer overflow or I/O losses, and in-ring missing slots (torn or truncated slots counted once) whose sequence range can overlap the frames' window; if the ring wraps completely past command start so no pre-command clock survives, `rows_lost` is an upper bound including the earlier wrapped prefix (and a clean lossless trailing stretch of at least 5 seconds and 300 frames can still be judged as described above). `parts_lost` counts declared `COMMIT` parts missing from the ring.
- Native Vulkan running over the Split-ICD submits through a separate ICD whose timeline signals carry no Metal feedback, so it produces no Kosmodrom `COMMIT` or `PASS` rows. When decoded frame windows and a usable helper clock exist, Lens reports no GPU busy % or bound for such a process and puts a `lens.status` (`reason: "no_kosm_commits"`, or `"no_gpu_timestamps"` if commits carried zero GPU stamps) event in `lens_events`; an older or missing helper may supply no status at all.
- On Apple Silicon, timestamps after draws in a render pass collapse to the pass end, and timestamping every compute dispatch would serialize parallel ones: `gpu.passes` therefore measures time per render pass and per group of compute dispatches between two barriers — never per draw and never for a single dispatch among parallel ones — and overlapping passes across queues can sum past 100 %.

On macOS, `exec` and `cp` use only the owner-only (`0600`) `<run_dir>/agent-v2.sock` served by `guesthouse-bus-helper agent-broker` from `guesthouse-vmm`'s `--virtio-serial-session-port com.ruxn.guesthouse.agent.v2=<run_dir>/agent-v2g.sock`, with no TCP or SSH fallback (exiting `125` when unavailable). Because it travels over virtio-serial rather than guest networking, it keeps working when the machine runs with `network none` / `off`.

### Comparing Lens runs and pictures

`guesthouse-vm lens` compares saved `exec --lens --json` runs statistically and checks rendered PNGs against a reference:

```sh
guesthouse-vm lens compare BEFORE.json... --with AFTER.json... [--min-change PCT] [--json]
guesthouse-vm lens image-diff REFERENCE.png ACTUAL.png [--tolerance N] [--ignore X,Y,W,H]... [--out DIFF.png] [--force] [--json]
guesthouse-vm lens picture MACHINE OUT.png [--force] [--json]
```

#### Comparing runs (`lens compare`)

**How to take valid runs (read first):** discard 1–2 warm-up runs before measuring (cold shader caches, JIT, and disk caches skew the first run), and run BEFORE and AFTER **in interleaved order (`A B B A A B B A ...`)** rather than all of one side before all of the other. If all BEFORE runs ran before all AFTER runs, machine drift (heat, caches, background load) looks identical to a real change and causes 50–100 % false alarms even at 1 % drift per run. `lens compare` checks `clock_sync.guest_start_ns` and warns in the first lines whenever run order is blocked (omitting the warning when timestamps are mixed). Passing the same file twice (including symlinks/hardlinks) or two copies sharing `run_id` and `guest_start_ns` is rejected as an error (`125`).

```sh
guesthouse-vm lens compare before-1.json before-2.json before-3.json before-4.json before-5.json before-6.json \
  --with after-1.json after-2.json after-3.json after-4.json after-5.json after-6.json
```

It extracts each metric present in a run: frame p50, frame p95, slowest frame, frames a second, slow frames a minute, GPU ms per frame (`lens_digest.gpu.frame_ms` or process-scoped `gpu.frames.gpu_ms.p50`), busiest thread ms per frame (`frame.profile.busiest_thread_ms`), pipeline wait ms, pipeline build ms, peak video memory, and `duration_ms`. `frame.times` and `frame.way` follow the same rules as the Mac join (`guesthouse-lens-capture::frame_times`): 1-based frames (`first >= 1`), present counts (`deltas = count - 1`), canonical base64/LEB128, within `clock_sync` when present, and both lower (`>= 95 %`) and upper (`<= 105 %`) bounds against `frames.count`. FPS uses active-frame spans only when every rendering run on both sides passes those checks; slow frames a minute counts slow intervals directly from contiguous `frame.times` (using `frame.profile.slow_frame_ms`) over those exact intervals when every rendering run has both, and otherwise uses whole-run `spikes` over whole-run duration on both sides — never mixing whole-run spikes with a `frame.times` or `frame.way` span. For host `gpu.frames`, runs with `covered_pct < 95` exclude all GPU values (`gpu_frame_ms`, `bound`, `gpu_bound_frames`) from comparison with a warning, and `starts_estimated > 0` warns that GPU times include reconstructed starts. Non-numeric facts tracked alongside numbers: `signal`, exit code and exec error, hard faults (`render.fault` excluding `effect: "unclear"`, hard `gpu.fault`, hard `gpu.queue_stall` excluding benign `kosm_close_timeout`/`reader_fence_timeout`), informational unclear render faults (`render.fault` with `effect: "unclear"`, shown as a fact without causing exit `1`), refused pipelines, frame presence, `bound`, `gpu_bound_frames` share, and hotspots (compared only within the same per-slow-frame or whole-run scope).

The statistics assume no noise distribution:

- **Frames inside one run are not independent runs.** A run with 3,000 frames still counts as `n = 1`.
- Each side reports median and IQR (plus MAD, min, max in `--json`). Each metric uses an exact two-sided midrank Mann-Whitney U test (exact DP up to `m + n <= 60`; normal approximation above 60, marked `approximate` / `[approx]`) and an exact bootstrap-free Hodges-Lehmann interval inverted from the same midrank test when ties exist so p-value and interval never contradict each other. Text output shows closed/open interval endpoints explicitly (`[lo..hi]` vs `(lo..hi]` / `[lo..hi)` / `(lo..hi)`), and `--json` exposes `hl_diff_ci_open` and `pct_ci_open`.
- **Family rule (decided beforehand by the smaller side's run count):**
  - **Fewer than 4 runs a side:** every numeric metric stays `unclear` (never `slower`, `faster`, or `same`).
  - **4 or 5 runs a side:** only the primary metric (`frame p50` for rendering runs, or `duration_ms` for a program without frames) is judged alone at `alpha = 0.05`. Other metrics are shown with their change and interval as `not judged` (`needs 6 runs a side`). Rendering runs missing `frame p50` on either side stay `unclear` (never `same` from `duration_ms`).
  - **6 or more runs a side:** Holm step-down at `alpha = 0.05` across all eligible metrics (excluding pooled constants and metrics that cannot reject individually for their own run count).
- **Verdicts:**
  - `slower` / `faster` on a judged metric: adjusted `p <= 0.05`, the interval excludes 0, and the shift reaches `--min-change` (default `3` %). Lower is better except frames a second.
  - `same` on a judged metric: `--min-change > 0`, at least 4 runs on both sides, CI coverage `>= 90 %`, and the interval lies strictly inside `(-min-change, +min-change)`. Overall `same` (exit `0`) requires every judged metric to be `same`, no metric missing on one side, and no rendering side missing `frame p50`; otherwise `unclear` (exit `2`) names what is still open (with a runs-needed estimate strictly above the current run count).
  - **Hard failure facts (`worse_by: "facts"`):** facts alone give exit `1` only for hard failures a good run never has: `crash`, `hang`, `gpu_stall`, `render_fault` (excluding `effect: "unclear"`), `refused_pipeline`, `program_failed` or a non-zero/different exit code or exec error, and `frames_lost` (frames gone). Both the summary sentence and JSON (`worse_by`: `"metrics"` | `"facts"`) state which caused exit `1`, with `in N of M runs`, and note that chance can do that too when fewer than half of AFTER runs were affected.

`lens compare` warns without dropping runs for blocked run order, different programs, different Lens depths, one-sided host Lens, mixed or partial `frame.times`, `gpu.frames` below 95 % coverage or with `starts_estimated > 0`, lost events, any `lens.status` reporting an incomplete capture (joining notes across multiple `lens.status` events), cold starts (naming the file), monotonic time drift, and one-sided or partial metrics.

In a 2,000-pair Monte Carlo simulation with 9 correlated metrics (`0.8` shared + `0.6` independent log-normal factor per run, real-run CVs: `p50` 1.0 %, `p95` 2.5 %, `slowest` 25 %, `fps` 2.0 % inverted, `VRAM` 2.0 %, `duration` 1.3 %, `GPU` 1.5 %, `busiest thread` 2.0 %, `pipeline build` 15 %, frame summaries rounded to 0.1 ms):

| Runs/side | Policy | Correlated null (0 %) | 1 % drift/run, blocked (warned 100 %) | 1 % drift/run, `A B B A` | +5 % `p50` (all / solo) | +5 % `p95` (all / solo) | +10 % `p50` / `p95` (solo) | +20 % `p50` / `p95` (solo) |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 4 | Primary only | 0.00 % | 49.85 % | 0.00 % | 98.3 / 98.2 % | not judged | 100.0 % / not judged | 100.0 % / not judged |
| 5 | Primary only | 0.00 % | 97.85 % | 0.00 % | 100.0 / 100.0 % | not judged | 100.0 % / not judged | 100.0 % / not judged |
| 6 | Holm (all) | 0.90 % | 93.40 % | 0.45 % | 99.3 / 99.2 % | 54.0 / 30.2 % | 100.0 / 99.5 % (95.7 %) | 100.0 / 100.0 % (100.0 %) |
| 8 | Holm (all) | 1.10 % | 100.00 % | 0.70 % | 100.0 / 100.0 % | 80.3 / 66.0 % | 100.0 / 100.0 % (100.0 %) | 100.0 / 100.0 % (100.0 %) |

With `--json`, `lens compare` prints one line (`schema_version: 1`):
`{schema_version, verdict, worse_by, exit_code, summary, family_policy, min_change_pct, alpha, before_runs, after_runs, before_files, after_files, active_metrics_tested, metrics: [{metric, label, unit, lower_is_better, before, after, hl_diff, hl_diff_ci, hl_diff_ci_open, pct_change, pct_ci, pct_ci_open, ci_level, p_value, p_adjusted, verdict, not_judged_reason, runs_needed_per_side, approximate}], missing_metrics: [{metric, label, present_on, present_runs, total_runs}], facts: {before, after, signal_changed, signal_worse, exit_changed, exit_worse, faults_changed, faults_worse, unclear_faults_changed, refused_pipelines_changed, refused_pipelines_worse, frames_lost, bound_changed, regressions: [{kind, before_affected, before_runs, after_affected, after_runs, less_than_half_after, summary}], new_hotspots, notes}, warnings: [{kind, side, files, message}]}`.

#### Comparing rendered pictures (`lens image-diff` and `lens picture`)

A shader or driver bug can draw the wrong picture while exiting 0 and raising no Lens fault. `lens image-diff` compares an actual 8-bit or 16-bit PNG against a same-size reference PNG:

- RGB differences are measured in `oklab_100` (`0` identical, `100` black to white; default `--tolerance` `3.0`).
- When `--tolerance > 0`, a coherent 1-pixel edge shift (one uniform 1-pixel displacement across the unmasked 3×3 block, only where both images have an edge) and low-amplitude zero-mean dithering (unmasked 3×3 local mean within half the tolerance, amplitude-capped) are forgiven. Masked `--ignore` pixels never act as neighbors.
- Small-object limit at default tolerance (`> 0`): on images with at least 1,600 compared pixels, isolated differing clusters smaller than 16 pixels (4×4) whose total differing share stays at or below 0.1 % are ignored — so a missing 3×3 object at 1080p is not flagged at default tolerance. Pass `--tolerance 0` to catch single pixels or 3×3 objects.
- **Strict mode (`--tolerance 0`):** compares exact canonical 16-bit integer samples (8-bit widened by `v * 257`) across all four channels including fully transparent pixels, with no edge-shift, dithering, or cluster-size slack.
- Alpha is reported separately on a `0..100` % scale (`alpha` in `--json`) and has **no** 1-pixel edge-shift tolerance (shifting a sharp opacity edge by 1 px returns `different` with `alpha_differs`).
- **Colour metadata and stream validation:** PNGs with incompatible `gAMA`, `sRGB`, `iCCP`, `cHRM`, or `cICP` metadata fail cleanly (`colour_mismatch`, exit `125`) because they are marked differently and cannot be compared as-is. Truncated `IEND` chunks or `IDAT` streams with fewer or extra scanline rows beyond `IHDR` fail with exit `125`. Inputs are bounded (64 MiB compressed, 16 MP, 160 MiB decoded).
- When `different`, `reason` names `black_image`, `single_colour`, `upside_down`, `swapped_channels`, `garbled_blocks`, `wrong_colours`, `missing_object`, `old_frame`, or `alpha_differs`, with differing share, mean/max diff, and up to 5 largest bounding boxes.
- **Output file safety (`--out` and `lens picture`):** never follows a symlink, never overwrites an existing file unless `--force` is passed for a regular file, and never overwrites either input (even via another path or hardlink); writes via a sibling temporary file and atomic link/rename.

To capture a running guest's screen on macOS, `guesthouse-vm lens picture MACHINE OUT.png [--force] [--json]` grabs the full display via `guesthouse-frame-snap` over `rmframes` (without needing `allow-mcp on`). Through `ruxn-mcp` (or on Linux), `guesthouse-vm mcp-screen MACHINE` handles `{"id":1,"op":"screenshot","format":"png","out_path":"OUT.png"}`. Both use the screenshot encoder, which converts frames (including HDR half-float) to 8-bit sRGB RGB PNG — it does not preserve HDR precision or source alpha. Both capture the whole guest screen; mask taskbars or HUDs with `--ignore X,Y,W,H`, or save a PNG inside the guest and fetch it with `guesthouse-vm cp`:

```sh
guesthouse-vm lens picture win11 actual.png
guesthouse-vm lens image-diff ref.png actual.png --ignore 0,1040,1920,40 --out diff.png
```

With `--json`, `lens image-diff` prints (`schema_version: 1`):
`{schema_version, verdict, exit_code, reason, reason_text, color_space, tolerance, width, height, reference_bit_depth, actual_bit_depth, compared_pixels, ignored_pixels, differing_pixels, differing_share, mean_diff, max_diff, alpha: {present_in_reference, present_in_actual, differing_pixels, differing_share, mean_diff_pct, max_diff_pct}, regions: [{x, y, width, height, differing_pixels, share, max_diff}], diff_out}`.

#### Exit codes for `lens compare` and `lens image-diff`

| Code | Meaning |
|---|---|
| `0` | Nothing got worse (`same` or `faster` for `compare`; `same` for `image-diff`) |
| `1` | Something got worse (`slower` or a hard regressed fact for `compare`; `different` for `image-diff`) |
| `2` | Cannot be told (`unclear`), or CLI usage error (usage errors print to stderr with empty stdout) |
| `125` | Operational error (unreadable/duplicate file, invalid JSON or PNG, mismatched size or colour metadata, output-file refusal, closed stdout pipe) |

`lens picture` uses regular machine exit codes (`0` saved, `1` failure, `2` usage error).

## Commands and files for ruxn-mcp

`ruxn-mcp` can run commands in a guest, and copy files or directory trees between the guest and folders of this PC that you name. Both are off for every machine until you turn them on, and both need `allow-mcp`:

```
guesthouse-vm set NAME allow-mcp on
guesthouse-vm set NAME allow-mcp-exec on
guesthouse-vm mcp-folder NAME add project ~/project read
```

`mcp-folder` keeps the folders. Each has a name of up to 64 letters, digits, `_` and `-`, which is all that `ruxn-mcp` is told: `list --json` gives names, modes and whether hidden names are allowed, and only `mcp-folder` and `show` give paths. `read` lets files in the folder be copied into the guest, `write` lets files of the guest be copied into the folder, and `read-write` is both. The folder has to be there, and can't be a symbolic link, your home folder, a hidden folder in it, or one that holds a machine's files or is inside of Guesthouse's own. Copying needs no `allow-mcp-exec`, and a folder is of no use to a command.

Any part of `host_path` that starts with `.` (such as `.env` or `.git/config`) is refused with `permission_denied` unless `--hidden` was given when the folder was added. Hidden files often hold secrets or tool configuration, and writing into `.git/` can make your next `git` command run a program on this PC. Even without `--hidden`, giving `write` or `read-write` access on a git checkout is a risk because tracked files, build scripts or tool configuration in the checkout can affect commands you run on this PC; prefer `read` on a checkout or a separate output folder for `write`. `mcp-folder list`, `list --json` and `show` report when `--hidden` is set.

`mcp-agent NAME` is what `ruxn-mcp` starts. It reads one line of JSON of at most 256 KiB, does the one thing it asks for, and answers with one line:

```
{"op": "exec", "command": "ls", "args": ["-l"], "cwd": "/tmp", "env": {"A": "1"}, "admin": false, "desktop": false, "stdin_base64": "aGkK", "timeout_ms": 600000, "wait_ms": 60000}
{"op": "cp_in", "folder": "project", "host_path": "src/main.c", "guest_path": "/tmp/main.c", "timeout_ms": 120000}
{"op": "cp_in", "folder": "project", "host_path": ".", "guest_path": "/tmp/project", "recursive": true}
{"op": "cp_out", "folder": "project", "host_path": "out.log", "guest_path": "/tmp/out.log"}
{"op": "cp_out", "folder": "project", "host_path": "artifacts", "guest_path": "/tmp/artifacts", "recursive": true}
```

- `cp_in` copies from this PC into the guest and `cp_out` the other way. `host_path` starts at the folder. A folder that isn't there isn't made, and for single-file copies (`recursive` omitted or `false`) a file that is there is replaced once the new one is whole.
- Pass `"recursive": true` on `cp_in` or `cp_out` to copy a directory tree over `agent.sock` v2 once the guest advertises `cp_dir`. Only regular files and directories are transferred; symlinks, special files, absolute or escaping paths, and hidden entries (unless `--hidden` was set on the folder) are refused across the entire tree (`permission_denied`). Total payload bytes are bounded by `mcp-cp-max-mib` and total entries are capped at 10,000 (`size_limit_exceeded`). On recursive `cp_in`, `host_path: "."` copies the allowlisted folder root itself (requiring a concrete `guest_path` not ending with `/` or `\`). Recursive `cp_out` refuses `"."` and refuses to overwrite or merge into any existing `host_path` (`invalid_argument`), staging into a temporary sibling folder until verified EOF and cleaning up on abort. Older guests or non-`agent.sock` transports return `{"ok": true, "result": {"bytes": 0, "error": "start_failed", "files": 0, "message": "..."}}` before transferring anything.
- `stdin_base64`, for `exec`, is optional standard RFC 4648 base64 (padded, no whitespace) holding at most 128 KiB (`131072` decoded bytes) to stream to the command's standard input (`""` sends explicit empty stdin and EOF; omitted or `null` keeps the default immediate EOF without requiring guest stdin support). Invalid base64 is refused with `invalid_argument` and decoded input above 128 KiB with `size_limit_exceeded`, without echoing input contents. An older guest, older broker, or non-`agent.sock` transport without `exec_stdin` answers with `{"ok": true, "result": {"error": "start_failed", ...}}` before starting the command (while missing `unprivileged` support still fails first with `permission_denied`).
- A command without `admin` never has administrator rights. If the guest's user has nothing less, as in a Windows with UAC off or signed in as the built-in Administrator, it is refused with `permission_denied` before it starts. The guest has to promise that, which needs `agent.sock` or a Linux guest over SSH and up-to-date Guesthouse Tools. If the guest or the broker beside its VM is from an older Guesthouse, nothing is sent to it, and the message says what to update or restart. Your own `guesthouse-vm exec` without `--admin` runs with the rights that the guest's user has.
- What the machine allows counts when the request comes and again each time that it is sent to the guest, as it may wait for the guest's agent in between. A permission or a folder that you take back meanwhile ends it with `permission_denied`, and nothing is sent.
- `timeout_ms` is at most 600000. Without it a command has 600 seconds and a copy 120. It counts from when the request comes, and the answer is there at most 8 seconds after it is up. With `wait_ms` it counts from when the agent is there.
- `lens`, for `exec`, is `--lens` with `auto`, `on` or `off`, `lens_depth` is `--lens-depth` with `light` or `deep` (turning `lens` on as `auto` by itself, and rejected together with `"lens": "off"`), and `lens_pdb_paths` a list of what `--lens-pdb-path` takes. The result then has what [`--json` has for them](#why-a-program-crashed-hung-or-drew-slowly).
- `desktop` is `--desktop`, and not to be had together with `admin`. `wait_ms`, for commands and copies, is `--wait`, at most 600000, and without it there is no such wait. An `mcp-agent` from before them refuses a request that has one, as any field that it doesn't know, with `invalid_argument` and before it does anything.
- `{"ok": true, "result": {...}}` says it was allowed and tried. The result is what `--json` prints for `exec` and `cp`, without a `message` when there is none, and with at most 32 KiB each of `stdout` and `stderr`. Its `error` is `null` if it went well, and with an error there is no `exit_code`.
- `{"ok": false, "code": "...", "message": "..."}` says it was not. The code is `permission_denied`, `invalid_argument`, `not_found`, `size_limit_exceeded`, `cancelled` or `error`.
- It ends with 0 in both cases, and with 2 only when the words it was started with are wrong.
- Keep its input open until the answer comes. Once the input ends, or it gets SIGTERM or SIGINT, it cancels what still runs.

A machine's copy made with `duplicate` keeps `allow-mcp`, so that a throwaway made through `ruxn-mcp` can be used by it, and has none of the rest. An export carries none of these settings, and an import takes none.

## Starting it by hand

`guesthouse-vm command NAME` prints what would start a machine: the daemon with its environment, then QEMU's words, as a script. It starts nothing. It is for running the machine from your own script or from libvirt, and [standalone](standalone.md) says how.

## Logging in over ssh

A VM's sockets are in `$XDG_RUNTIME_DIR/guesthouse`. If that variable isn't set, Guesthouse uses `/run/user/<your user id>` when the system has made that folder for you, and only then your state folder. So a login over ssh finds the same machines as the desktop does, as long as the folder is there. With `sudo loginctl enable-linger $USER` systemd keeps your user's folder when nobody is logged in.

## JSON output and exit codes

Most `guesthouse-vm` commands accept `--json` for scripts and automation.

### Output rules

- **Stdout is JSON only:** When `--json` is passed, `stdout` receives a single line of compact UTF-8 JSON with deterministically sorted object keys (except `windows --json`, which passes through the guest helper's raw JSON line and preserves the helper's original key order, and `exec` and `cp`, whose keys come in the order of the table below), bypassing terminal control-character escaping so string values round-trip verbatim.
- **Progress and diagnostics go to stderr:** Task steps, reading notices, driver extraction progress, recipe previews, cost estimates, and warnings are routed to `stderr` (sanitized for terminals) and never mixed into `stdout`.
- **Confirmation refusals:** Destructive or review-gated commands invoked without `--yes` (or without `--yes --sha256 HASH` for `plugins enable`) exit with code `1` and print a structured JSON object on `stdout` with `"error": "confirmation_required"`, `"message"`, and command-specific review fields (such as `"sha256"` and `"permissions"` for `plugins enable`, or `"snapshot"` / `"files"` / `"recipe"`).
- **Runtime failures:** Except for `exec`, `cp` and `mcp-folder` below, runtime errors (unknown machine, machine not in the required state, invalid setting value, task failure, etc.) exit with code `1` and print `{"error":"failed","message":"..."}` on `stdout` (with `"checks"` additionally included when `setup --json` stops because host checks failed or because no `--driver` was passed while NVIDIA's driver is still missing; later `setup` failures such as a bad `--driver` installer or an unknown `--card` emit the standard `{"error":"failed","message":"..."}` without `"checks"`). The human error message is also written to `stderr`.
- **Leases:** `set`, `off` and `remove` with `--lease` exit with code `3` when the machine doesn't have that lease or is gone, and print `{"error":"lease_ended","machines":"...","message":"..."}`. `machines` is the folder they looked in. If its drive isn't there, the copy isn't either: only a folder that is the one from before says that the copy is gone. Nothing was deleted then, or the copy is gone already. `message` says which files are the reason if the copy stays because of them, and is worth showing to a person. See [Copies a program makes for itself](#copies-a-program-makes-for-itself).
- **`exec` and `cp`:** They always answer with their own result object, whose `error` says why there is no result (such as `vm_not_running` or `timeout`), and exit with the codes below. An unknown machine is `start_failed`.
- **`mcp-folder`:** A runtime failure exits with code `1`, writes the reason to `stderr` only and leaves `stdout` empty. Control characters in a folder's path are shown as codes, as in its text output.
- **Startup environment limitation:** `GUESTHOUSE_SLOT` is validated during process startup before CLI argument parsing and dispatch. If `GUESTHOUSE_SLOT` is invalid, `exec` and `cp` answer with `start_failed` and code `125`, `mcp-agent` answers with code `error`, and every other command exits with code `1`, writes the error to `stderr` only, and leaves `stdout` empty even when `--json` is passed.
- **Usage errors:** Unknown commands, unknown options (including passing `--json` to an exception command), or missing positional arguments fail during argument parsing with exit code `2`, usage text on `stderr`, and empty `stdout`.
- **`list --json` housekeeping:** Like plain `list`, `list --json` still performs its existing abandoned-duplicate sweep, finished-throwaway cleanup, and pause reconciliation before printing the machine array; no new side effects are added. A machine whose settings can't be read is not in the array: the reason is on `stderr`, as is what the cleanup deleted, and the exit code is still `0`.

### Exit codes

| Code | Meaning |
|---|---|
| `0` | Command succeeded. For `exec`, `0` to `122` are the guest command's own |
| `1` | Runtime failure or confirmation required (`--yes` / `--yes --sha256` needed) |
| `2` | Usage error (bad command, unknown option, or wrong argument count) |
| `3` | `set`, `off`, `remove` with `--lease`: the machine doesn't have that lease, or is gone |
| `123` | `exec`: the guest command ended with a code that isn't passed on |
| `124` | `exec`, `cp`: the time was up |
| `125` | `exec`, `cp`: this PC or the guest's agent couldn't do it |
| `130` | `exec`, `cp`: cancelled |

### Exceptions (commands without `--json`)

These commands intentionally do not accept `--json` (passing `--json` returns exit code `2`):

- `help` / `-h` / `--help`: human usage text
- `command`: runnable standalone shell script
- `pci setup`: shell commands for host VFIO/udev setup
- `log` and `plugins logs`: raw log tails
- `mcp-agent`, `mcp-screen` and `mcp-pair`: already structured internal stdio JSON protocols. The last two stay for many requests, and are for the machine as it runs when they start. Once it is turned off, `mcp-screen` answers each request with the code `vm_not_running` and `mcp-pair` ends, also if the machine has been started again or another one has its slot or its name by then. A restart of the guest from inside is no such end. Turning `allow-mcp` off counts from the next request, and from the next step of an input under way.

### JSON payloads by command

| Command | Top-level shape / fields |
|---|---|
| `list --json` | Array of `{id, name, os, running, paused, allow_mcp, allow_mcp_exec, allow_mcp_admin, mcp_cp_max_mib, mcp_folders, remote_view}` (`remote_view` is `null` or `{port, address, fingerprint}`, and `mcp_folders` is `[{name, mode, hidden}]`, with no paths) |
| `status NAME --json` | `{id, name, kind, state, step, busy, action, slot, error, display_problem, identity_note, jail_note, card_note, guest_gpu, network_cut, restore_point}` |
| `show NAME --json` | `{id, name, kind, folder, cores, entire_cpu, ram_gib, automatic_ram, ram_label, backend, made_for_native, old_disk, profile, start_unjailed, allow_mcp, allow_mcp_exec, allow_mcp_admin, mcp_cp_max_mib, mcp_cp_max_mib_is_default, mcp_folders: [{name, mode, path, hidden}], on_close, pause_on_sleep, idle_action, idle_minutes, throwaway, lease, system_drive, iso, extra_disks, pci, backing_files, recipe, installing, token_refused_note, ...}` plus kind-specific fields (`vram_gib`, `screen`, `refresh_hz`, `sound`, `microphone`, `window_speed`, `auto_snapshot`, `virtio_disk`, `virtio_disk_leaving`, `dlss`, `stream_clocks`, `display_driver`, `vendor_id`, `remote_desktop`, `ssh`, `app_windows`, `remote_view`, `lean`, `lean_detail`, `defender`, `start_snapshots`, `virtio_net`, `network`, `passt`, `only_through`, `dns`, `bridge`, `share`, `share_read_only`, `share_address`, `forwards`, `ram_*`) |
| `start NAME [--no-wait] --json` | `{id, name, state, slot, already_running, waited, warning, note}` |
| `stop NAME --json` / `off NAME --json` | `{id, name, state, forced, already_off, note}` |
| `pause NAME --json` | `{id, name, state, already_paused, note}` |
| `continue NAME --json` | `{id, name, state, already_running, note}` |
| `snapshots NAME --json` | `{id, name, snapshots: [{tag, name, taken, automatic}], unsupported_reason}` |
| `take-snapshot NAME SNAPSHOT --json` | `{id, name, snapshot, tag}` |
| `go-back NAME [SNAPSHOT] [--yes] --json` | `{id, name, snapshot}` (without `--yes`: `confirmation_required` with `id`, `name`, `snapshot`) |
| `delete-snapshot NAME SNAPSHOT [--yes] --json` | `{id, name, deleted, snapshot}` (without `--yes`: `confirmation_required` with `id`, `name`, `snapshot`) |
| `refresh-clean NAME --json` | `{id, name, refreshed}` |
| `idle NAME [--minutes N] --json` | `{id, name, verdict, busy, cannot_tell, signals: {input, remote_sessions, power_requests, network, vcpu}, limits: {input_quiet_seconds, vcpu_cores, network_bytes_per_second}}` |
| `windows NAME --json` | Guest helper layout JSON (`{t, seq, screen, cells}`; preserves the helper's original key order rather than sorting keys) |
| `app NAME PROGRAM [--start-menu] --json` | `{id, name, program, start_menu, started}` |
| `apps NAME --json` | `{id, name, apps: [{id, name, target, minor}]}` |
| `launcher NAME list --json` | `{id, name, entries: [{app_id, name, program, target, start_menu, file}]}` |
| `launcher NAME add PROGRAM --json` | `{id, name, entry_name, program, start_menu, has_icon, file, note}` |
| `launcher NAME remove PROGRAM --json` | `{id, name, removed, app_id, removed_name, program, file}` |
| `share --json` | `{cards: [{name, maker, pci, per_process, note, whole: {load_percent, video_percent, memory_used_bytes, memory_total_bytes}, machines: [{name, gpu_time, video, card_bytes}]}]}` |
| `host-ram [desktop\|server] --json` | `{mode, total_bytes, total_gib, keeps_bytes, keeps_gib, limit_gib}` |
| `exec NAME ... --json -- CMD` | `{exit_code, error, message, duration_ms, stdout, stderr, truncated, killed_children}` (`exit_code` is `null` with an `error`), and [with `--lens`](#why-a-program-crashed-hung-or-drew-slowly) `lens_digest`, `lens_events`, `lens_events_dropped` and `clock_sync`, each if there is any |
| `cp [-r] SRC DST --json` | `{error, message, files, bytes, skipped}` |
| `mcp-folder NAME list --json` | Array of `{name, mode, path, hidden}` |
| `mcp-folder NAME add\|remove ... --json` | `{name, mode, path, hidden}` |
| `new NAME ... --json` | `{id, name, kind, macos, android, folder, disk, disk_folder, cores, ram_gib, backend, made_for_native, installing, remote_desktop, ssh, lean, scan_exclusions, recipe, notes}` (custom recipe without `--yes`: `confirmation_required` with `recipe`) |
| `install NAME [--no-wait] --json` | `{id, name, installed, manual_completion_required, waited, macos, warning, note, ...}` (`state` with `--no-wait`; `backend`, `old_disk` when waited; macOS emits `installed: false` and `manual_completion_required: true` because Apple's installer must be finished in its window) |
| `remove NAME [--yes] --json` | `{id, name, removed, deleted_files, left_behind}` (without `--yes`: `confirmation_required` with `id`, `name`, `deletes_files`, `disk`) |
| `recipes --json` | `{recipes: [{key, name, description, guest, source, file, lean, scan_exclusions}], problems}` |
| `recipe NAME [--no-wait] --json` | `{id, name, recipe, waited, ran}` |
| `lean NAME [--no-wait] --json` | `{id, name, waited, ran}` |
| `scan-all NAME [--no-wait] --json` | `{id, name, waited, ran}` |
| `duplicate NAME ... --json` | `{source_id, source_name, copy_id, copy_name, throwaway, delete_when_stopped, lease, waited}` (`lease` is `null` without one, `copy_id` is resolved from the created copy when waiting; `--no-wait` emits `provisional_copy_id` instead of `copy_id` because the background task replans when it runs) |
| `export NAME FILE [--no-wait] --json` | `{id, name, file, waited}` |
| `import FILE [--name NAME] --json` | `{id, name, backend, file, notes}` |
| `set NAME SETTING VALUE --json` | `{id, name, setting, value, note, ...}` (extra fields where relevant: `cores`/`ram_gib`/`detail` for `profile`, `port` for `remote-view`, `already_maker` for `vendor-id`, `drive`/`token`/`token_file` for `system-drive`, `old_disks` for `backend`) |
| `old-disk NAME --json` | `{id, name, backend, disks}` |
| `old-disk NAME go-back [--yes] --json` | `{id, name, backend, kept_disks, note}` (without `--yes`: `confirmation_required` with `id`, `name`, `backend`, `disks`, `current_disk`, `left_behind`) |
| `old-disk NAME forget [--yes] --json` | `{id, name, forgotten, files: [{path, gib}], note}` (without `--yes`: `confirmation_required` with `id`, `name`, `files`) |
| `forward NAME add\|remove PROTO HOST GUEST --json` | `{id, name, action, protocol, host, guest}` |
| `disk NAME list --json` | `{id, name, disks: [{path, size_gib, missing}]}` |
| `disk NAME add\|attach\|grow\|remove ... --json` | `{id, name, action, path, ...}` (`size_gib` for `add`/`grow`, `deleted` for `remove`) |
| `pci list [NAME] --json` | `{devices: [{bdf, vendor, device, class, class_label, name, driver, iommu_group, vfio_cdev, peers, blocks, ready, status, missing, usb_devices}]}` (plus `id`, `name` when scoped to a machine; a configured device not found on the host uses the reduced shape `{bdf, missing: true, status: "missing"}`) |
| `pci add NAME BDF --json` | `{id, name, action, bdf, device_name, ready, setup_commands}` |
| `pci remove NAME BDF --json` | `{id, name, action, bdf}` |
| `plugins list [MACHINE] --json` | `{plugins: [...], problems: [...]}` (same shape as before, with optional `machine` block) |
| `plugins install ZIP_OR_FOLDER --json` | `{id, name, version, folder, replaced, capabilities}` |
| `plugins enable MACHINE ID [--yes --sha256 HASH] --json` | `{machine_id, machine_name, plugin, enabled}` (when review is needed: `confirmation_required` with `machine_id`, `machine_name`, `plugin`, `plugin_name`, `reason`, `permissions`, `sha256`, `changed_since_sha256`) |
| `plugins disable MACHINE ID --json` | `{machine_id, machine_name, plugin, enabled}` |
| `plugins set MACHINE ID KEY VALUE --json` | `{machine_id, machine_name, plugin, key, value, scope}` |
| `plugins remove ID [--yes] --json` | `{plugin, plugin_name, removed}` (without `--yes`: `confirmation_required` with `plugin`, `plugin_name`) |
| `setup [--driver PATH] [--card PCI] --json` | `{ready, checks: [{title, state, text, fix, part}], driver, card, note}` (includes `"checks"` on host-check failure or when NVIDIA's driver is missing and `--driver` was omitted; later failures such as a bad `--driver` installer or unknown `--card` emit only `{"error":"failed","message":"..."}`) |
