# Guesthouse Tools

One setup program, `guesthouse-tools-setup-VERSION.exe`, for an x64 Windows machine on a Linux or Windows PC. It installs everything Guesthouse runs in such a machine into `C:\Program Files\Guesthouse`, the folder the PC's Guesthouse has always put its guest tools in, under the same entry in Settings > Apps ("Guesthouse Tools", once this setup has run), so a machine the PC set up is upgraded in place:

- Guesthouse's own program, `guesthouse-guest.exe`: the agent the PC reaches the machine through, its service, and the helper in each session, set up by `guest/windows/guest-tools.ps1` as a start does it, with the scripts it runs.
- The window app, `guesthouse-guest-app.exe`, which starts at sign-in beside the clock, with a shortcut in Start.
- The display driver, `GuesthouseDisplay.dll` and its INF in `idd\`, with a catalog made when the driver is built and signed once for the release. Windows is told to trust the catalog's publisher; no root certificate is added and no key is made in the machine. A build without a signed catalog is signed in the machine as the hosts do it now (`../drivers/windows-display/BUILDING.md`). A build already installed and working is left as it is.
- `guesthouse-screen-helper.exe` and `nvapi64.dll`, as signed copies. The setup doesn't start or place them: the Windows host starts the screen helper with a task of its own, and the NVAPI wrapper goes in System32 only on an NVIDIA card, while the machine's switch for it is on. Both stay the host's to decide, and both hosts take these copies when they are the ones they would have sent.

Windows setup runs it when the PC installs Windows (`guest/windows/setup.ps1`), from the install disc, signed or not; its signature is only logged. Nothing else installs the tools then: a setup that fails is said in `setup.log`, and the PC's check after the install says it too. A build without the display driver, as a Linux PC's own build is, installs the rest, and Windows stays on its basic display. The PC goes on sending its updates at each start, into the same folder; `guest-tools.ps1` then keeps the entry pointing at this setup's uninstaller.

Removing it runs `guest/windows/uninstall.ps1`, as Settings > Apps did before this setup: it takes out the service, the helpers at sign-in, Guesthouse's tasks, firewall rules and folders, its token among them, and the display driver with the publisher it trusted. Windows may need a restart to go back to the basic display. The serial port's driver and NVIDIA's stay. The PC's Guesthouse can't reach the machine after that.

## Building it

1. Build the display driver in Windows (`../drivers/windows-display/BUILDING.md`), and make its catalog there, unsigned, over a folder holding the DLL and the INF and nothing else: `powershell -ExecutionPolicy Bypass -File ..\drivers\windows-display\setup\make-catalog.ps1 FOLDER`.
2. Build `guesthouse-guest.exe` (`cargo build --release -p guesthouse-guest`), the window app (`-p guesthouse-guest-app`), `guesthouse-screen-helper.exe` (`-p guesthouse-screen-helper`) for Windows, and `nvapi64.dll` (`../nvapi-shim/nvapi-shim.sh`). Put them beside the driver's three files.
3. Build `windows/setup` for Windows with `--features tools` (the program), and for the machine you pack on (the packer). Optionally make the uninstaller ahead, so it is signed with the rest: `guesthouse-setup --pack --uninstaller --exe TOOLS_EXE --version VERSION --out BUILD/uninstall.exe`.
4. `payload.sh BUILD PAYLOAD` lays out what the program installs.
5. Pack: `guesthouse-setup --pack --exe TOOLS_EXE --payload PAYLOAD --version VERSION --out guesthouse-tools-setup-VERSION.exe`.

To sign with your own certificate, sign every exe and DLL in `PAYLOAD` and the catalog before step 5, and the packed exe after it. `payload.sh`'s top says why the catalog may be signed before or after the DLL it covers. `guesthouse-setup --check FILE` reads a packed setup back on any system, signed or not.

For a Linux host's release, give `packaging/build-release.sh` a folder holding the signed `PAYLOAD` as `payload` and the signed setup as `guesthouse-tools-setup.exe` (`GUESTHOUSE_TOOLS=FOLDER`): the release then sends those same signed files at each start and puts the setup on each install disc. Without it the build packs the setup itself, unsigned, from what it built, with `unsigned.sh`. A build of the repo run from the tree needs one too, beside the guest's files: `guest/windows-tools/unsigned.sh guest/windows [DRIVER_DIR]` builds what is missing there and packs it.

Try it in a machine with `guesthouse-tools-setup-VERSION.exe --dry-run`, which changes nothing.
