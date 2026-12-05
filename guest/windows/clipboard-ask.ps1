# Sent by the host through the agent, with $key, the key of the helper's start, and $request first:
# get, or the text to set in Base64. In a scope of its own, as the agent runs this among its own
# $client and $writer.
& {
    $helper = [System.Net.Sockets.TcpClient]::new('127.0.0.1', 8766)
    $stream = $helper.GetStream()
    $writer = [System.IO.StreamWriter]::new($stream)
    $writer.WriteLine("$key $request")
    $writer.Flush()
    'answer ' + [System.IO.StreamReader]::new($stream).ReadToEnd()
    $helper.Close()
}
