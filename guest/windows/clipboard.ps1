# Runs in the user's session, which the agent cannot reach as SYSTEM, while a viewer that shares the
# clipboard is open. It only answers: on loopback, and only a caller that shows it has the key its
# start wrote it first, which is new at each start (helper-link.ps1).
Add-Type -AssemblyName System.Windows.Forms
. (Join-Path $PSScriptRoot 'helper-link.ps1')
$key = "$([Console]::In.ReadLine())".Trim()
if ($key.Length -lt 32) { exit 1 }
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 8766)
# With the port taken or the listener gone there is nothing to wait for, and a loop that went on
# would only keep a core busy.
try { $listener.Start() } catch { exit 1 }
while ($true) {
    try { $client = $listener.AcceptTcpClient() } catch { exit 1 }
    try {
        $link = New-HelperLink $client 5000
        if (Confirm-HelperCaller $link $key) {
            $request = Read-HelperLine $link 4MB
            if ($request -eq 'get') {
                [void](Send-HelperText $link ([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([Windows.Forms.Clipboard]::GetText()))))
            } elseif ($request) {
                [Windows.Forms.Clipboard]::SetText([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($request)))
                [void](Send-HelperText $link 'set')
            }
        }
    } catch {
        # Another program has the clipboard open. The next request tries again.
    } finally {
        $client.Close()
    }
}
