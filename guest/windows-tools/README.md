# Guesthouse Tools

One setup program, `guesthouse-tools-setup-VERSION.exe`, for an x64 Windows machine on a Linux or Windows PC. It installs what Guesthouse runs in such a machine that is a program and can carry a signature, into `C:\Program Files\Guesthouse Tools`, with an entry in Settings > Apps:

- the display driver, `GuesthouseDisplay.dll` and its INF, with a catalog made when the driver is built and signed once for the release. Windows is told to trust the catalog's publisher; no root certificate is added and no key is made in the machine. A build without a signed catalog is signed in the machine as the hosts do it now (`../drivers/windows-display/BUILDING.md`).
- `guesthouse-screen-helper.exe` and `nvapi64.dll`, as signed copies. The setup doesn't start or place them: the Windows host starts the screen helper with a task of its own, and the NVAPI wrapper goes in System32 only on an NVIDIA card, while the machine's switch for it is on. Both stay the host's to decide.

The agent and the scripts the host sends at each start ("Guesthouse guest tools" in Settings > Apps) are not part of it, and neither setup removes the other's files.

## Building it

1. Build the display driver in Windows (`../drivers/windows-display/BUILDING.md`), and make its catalog there, unsigned, over a folder holding the DLL and the INF and nothing else: `powershell -ExecutionPolicy Bypass -File ..\drivers\windows-display\setup\make-catalog.ps1 FOLDER`.
2. Build `guesthouse-screen-helper.exe` for Windows (`cargo build --release -p guesthouse-screen-helper`), and `nvapi64.dll` (`../nvapi-shim/nvapi-shim.sh`). Put them beside the driver's three files.
3. Build `windows/setup` for Windows with `--features tools` (the program), and for the machine you pack on (the packer). Optionally make the uninstaller ahead, so it is signed with the rest: `guesthouse-setup --pack --uninstaller --exe TOOLS_EXE --version VERSION --out BUILD/uninstall.exe`.
4. `payload.sh BUILD PAYLOAD` lays out what the program installs.
5. Pack: `guesthouse-setup --pack --exe TOOLS_EXE --payload PAYLOAD --version VERSION --out guesthouse-tools-setup-VERSION.exe`.

To sign with your own certificate, sign every exe and DLL in `PAYLOAD` and the catalog before step 5, and the packed exe after it. `payload.sh`'s top says why the catalog may be signed before or after the DLL it covers. `guesthouse-setup --check FILE` reads a packed setup back on any system, signed or not.

Try it in a machine with `guesthouse-tools-setup-VERSION.exe --dry-run`, which changes nothing.
