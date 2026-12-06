# Runs in the user's session, as only a program there sees that session's windows. The helper itself is
# the C# in app-windows.cs, which the start script put next to this file; it listens for the host on
# port 8769 and answers only a caller that shows it has the key its start wrote it, which is new at
# each start (helper-link.ps1), with the C# both ends of that share, helper-proof.cs. It ends, with the
# port unheard, if it cannot listen, so the next start can try again.
$key = "$([Console]::In.ReadLine())".Trim()
if ($key.Length -lt 32) { exit 1 }
$source = [IO.File]::ReadAllText('C:\Program Files\Guesthouse\app-windows.cs', [Text.Encoding]::UTF8) + "`n" +
    [IO.File]::ReadAllText('C:\Program Files\Guesthouse\helper-proof.cs', [Text.Encoding]::UTF8)
$references = 'System.Windows.Forms', 'System.Drawing', 'System.Web.Extensions.dll', 'System.Xml'
Add-Type -ReferencedAssemblies $references -TypeDefinition $source
[Guesthouse.AppWindows]::Run($key)
