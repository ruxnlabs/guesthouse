# Sent by the host through the agent, with $request first: get, or the text to set in Base64. The agent
# has the key of the helper's start, which shows the helper who asks; a stopped helper has none. The
# whole ask ends well within the host's wait, and takes no more than the host would. In a scope of its
# own, as the agent runs this among its own $client and $writer.
& {
    . 'C:\Program Files\Guesthouse\session.ps1'
    . 'C:\Program Files\Guesthouse\helper-link.ps1'
    $key = Get-ViewerHelperKey clipboard
    if (-not $key) { return }
    $helper = Connect-ViewerHelper 8766 $key 8000
    if (-not $helper) { return }
    try {
        if (-not (Send-HelperText $helper "$request`n")) { return }
        $said = Read-HelperRest $helper 4MB
        if ($null -ne $said) { 'answer ' + $said }
    } finally {
        $helper.Client.Dispose()
    }
}
