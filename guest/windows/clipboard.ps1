# Runs in the user's session, which the agent cannot reach as SYSTEM, while a viewer that shares the
# clipboard is open. It only answers: on loopback, and only requests that start with the key its
# start wrote it first, which is new at each start.
Add-Type -AssemblyName System.Windows.Forms
$key = "$([Console]::In.ReadLine())".Trim()
if ($key.Length -lt 32) { exit 1 }
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 8766)
# With the port taken or the listener gone there is nothing to wait for, and a loop that went on
# would only keep a core busy.
try { $listener.Start() } catch { exit 1 }
while ($true) {
    try { $client = $listener.AcceptTcpClient() } catch { exit 1 }
    try {
        $stream = $client.GetStream()
        $parts = [System.IO.StreamReader]::new($stream).ReadLine().Split(' ')
        if ($parts[0] -eq $key) {
            $writer = [System.IO.StreamWriter]::new($stream)
            if ($parts[1] -eq 'get') {
                $writer.Write([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([Windows.Forms.Clipboard]::GetText())))
            } else {
                [Windows.Forms.Clipboard]::SetText([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($parts[1])))
                $writer.Write('set')
            }
            $writer.Flush()
        }
    } catch {
        # Another program has the clipboard open. The next request tries again.
    } finally {
        $client.Close()
    }
}
