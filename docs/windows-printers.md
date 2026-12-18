# Add an existing CUPS printer to Windows

Start a Windows machine on Linux and open **Hardware → Printers → Add printer**. The list stays closed until requested. Pick a queue by name and address, then choose **Add to Windows**. Only this last action contacts the guest. Review its result in **Settings → Bluetooth & devices → Printers & scanners**. Remove the Windows queue there if you no longer need it.

The list includes a printer when the local CUPS server reports the queue and this host advertises it over secure IPP. The first version accepts simple queue names and DNS addresses on the standard IPPS port. It needs the CUPS client tools, local DNS-SD and a running Windows guest agent. Windows must be able to resolve the host, reach the queue and trust its certificate. Access is controlled by the existing print server. Adding a printer does not grant access to other functions of a multifunction device.

## If the list is empty

1. Check local destinations with `lpstat -r -v` and local advertisements with `ippfind -T 2 _ipps._tcp --local --print`. Close and reopen the list after a change.
2. Keep private queues private. Ask the print administrator for an authorized path if a share is missing. This feature does not publish queues, open the firewall, change TLS trust, forward the CUPS service or require SSH.
3. If only a Windows driver is available, use **Hardware → USB Devices → Attach** for the physical device. Linux loses access until the VM releases it. Do not take a printer away from active CUPS jobs.
4. For a timeout, check Windows before retrying. An existing queue can remain installed after the UI closes. Server-side permissions govern access independently of the UI.

## Test plan

Use a disposable Windows guest and an authorized test server. Check that discovery cannot add a queue and that a stale selection fails if the queue disappears or the VM restarts. Test a certificate error and a private queue. Confirm the existing Windows default and print preferences. Print only with the printer owner's approval.

See [CUPS sharing](https://openprinting.github.io/cups/doc/sharing.html), [local discovery with ippfind](https://openprinting.github.io/cups/doc/man-ippfind.html) and [Windows Add-Printer](https://learn.microsoft.com/en-us/powershell/module/printmanagement/add-printer?view=windowsserver2025-ps#-ippurl).
