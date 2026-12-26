# Test a Hyper-V socket without a network card

Use a disposable Windows guest on the Linux x86_64 VMM. Start it with
`--hvsock 1 --no-net 1` and a private `--run-dir`. See the
[service list](../../../../docs/headless.md#trying-hyper-v-sockets-on-linux).
Use a guest without another program listening on the chosen service.

Copy [Echo.cs](Echo.cs) to Windows. In PowerShell, compile it and start the
listener for one connection.

```powershell
& "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /o+ /platform:x64 Echo.cs
.\Echo.exe listen 8765 1
```

When it prints `listening`, run this in the test folder on Linux. Set
`RUN_DIR` to the machine's run folder.

```sh
python3 probe.py "$RUN_DIR/hv-agent.sock"
```

The host sends a four-byte little-endian length and 100 MiB of random bytes.
Windows echoes the bytes as they arrive and sends its SHA-256 digest. The
host checks both the echo and the digest before closing its write side. An
early EOF fails the test, even if the socket reported no error. The host reports
the rate in each direction. The timer starts after the Unix connect, so it
includes any wait for the guest.

For a guest-initiated connection, run the Linux command first.

```sh
python3 probe.py "$RUN_DIR/hv-share.sock"
```

Once it prints `Connected`, run `.\Echo.exe connect 50001 1` in Windows. A
second attempt without a waiting server and `.\Echo.exe connect 50123 1`
should both return Winsock error 10061.

To exercise channel reuse, run `.\Echo.exe listen 8765 128` in Windows and
then this on Linux.

```sh
python3 probe.py "$RUN_DIR/hv-agent.sock" --bytes 79 --count 128
```
