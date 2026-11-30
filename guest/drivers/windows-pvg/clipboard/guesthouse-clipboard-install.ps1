# SPDX-License-Identifier: GPL-2.0-or-later
# Installs the clipboard's helper for everyone who signs in to this machine. It compiles
# guesthouse-clipboard.cs, from the folder this script is in, with the C# compiler that comes with
# Windows into Program Files, where only an administrator can change it, and names it in the
# machine's Run key, which starts it in each person's own session at sign-in, with their ordinary
# rights. Run as an administrator: by the Mac app's first logon from the install stick, or by a
# driver update with the new source beside it. Exits 1 if the helper could not be installed; the
# machine works as before without it.
$ErrorActionPreference = 'Stop'
$folder = Join-Path $env:ProgramFiles 'Guesthouse'
$program = Join-Path $folder 'guesthouse-clipboard.exe'
$runKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
try {
    $source = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'guesthouse-clipboard.cs'), [Text.Encoding]::UTF8)
    New-Item -ItemType Directory -Force -Path $folder | Out-Null
    # A helper that runs holds its file. An update stops it; the next sign-in starts the new one.
    Get-Process -Name guesthouse-clipboard -ErrorAction SilentlyContinue | Stop-Process -Force
    Remove-Item -LiteralPath $program -Force -ErrorAction SilentlyContinue
    $references = 'System.Windows.Forms', 'System.Drawing', 'System.Web.Extensions.dll'
    Add-Type -TypeDefinition $source -ReferencedAssemblies $references -OutputAssembly $program `
        -OutputType WindowsApplication -IgnoreWarnings
    Set-ItemProperty -Path $runKey -Name GuesthouseClipboard -Value ('"{0}"' -f $program)
} catch {
    exit 1
}
exit 0
