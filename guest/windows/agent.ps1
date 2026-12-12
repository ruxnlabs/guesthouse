# Runs PowerShell sent by the host, on the agent's own serial port, and through QEMU's user network,
# where the gateway of that network is the only address it talks to. Each request has to carry this
# machine's token. A guest runs it with what is set here. A test runs it on its own loopback, with a
# token file, a display key and a port of its own, and with -AnyMachine. The guest's service runs it
# with -RestartOnChange: it then ends, between requests, once this file or Guesthouse's own program
# beside it has changed, and the service starts the new one.
param(
    [string]$TokenFile = 'C:\ProgramData\Guesthouse\token.txt',
    [string]$HostAddress = '10.0.2.2',
    [string]$ListenAddress = '0.0.0.0',
    [int]$Port = 8765,
    [string]$VideoKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Video',
    [string]$PortPath = '\\.\Global\com.ruxn.guesthouse.agent',
    [switch]$RestartOnChange,
    [switch]$AnyMachine
)
# Every VM of Guesthouse's has the virtio serial controller the agent's port is on, and a PC that also
# starts this Windows has none, so the agent listens only once Windows' list of devices has shown it
# the controller, however it was started. The list is read a few times, as one read can fail. The
# service starts an agent that ended again, and the tasks start one at the next boot.
if (-not $AnyMachine) {
    $controller = $null
    for ($try = 0; $try -lt 5 -and -not $controller; $try++) {
        if ($try) { Start-Sleep -Seconds 2 }
        $controller = Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue |
            Where-Object { $_.InstanceId -match '^PCI\\VEN_1AF4&DEV_10[04]3&' }
    }
    if (-not $controller) { exit 3 }
}
# How long a connection has to send its whole first line. Connections wait for theirs side by side, so
# one that is slow to send, or sends nothing, holds up no other.
$lineMilliseconds = 10000
# How many connections wait for their line at once. One more takes the place of the one that has
# waited longest.
$mostWaiting = 16

# Vulkan won't use a display unless it looks like a remote session's, and it goes by the name. The
# key can show up after setup or on a later boot, so this looks every time. Windows reads it at boot.
function Name-Display {
    param([string]$Key)
    Get-ChildItem $Key -ea 0 | ForEach-Object { Join-Path $_.PSPath '0000' } |
        Where-Object { (Get-ItemProperty $_ -ea 0).DriverDesc -eq 'Microsoft Basic Display Adapter' } |
        ForEach-Object { Set-ItemProperty $_ DriverDesc 'Microsoft Basic Display Adapter (RDPUDD Chained DD)' }
}
Name-Display $VideoKey
$token = "$(Get-Content -LiteralPath $TokenFile -Raw -ErrorAction SilentlyContinue)".Trim()
# Without its token it could only refuse every request, yet would look up to a hand-over.
if (-not $token) { exit 2 }
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Parse($ListenAddress), $Port)
$listener.Start()

# Runs the request on a connection whose line has come, and answers it.
function Serve-Line($Item) {
    try {
        $line = $Item.Line.Result
        if ($null -eq $line) { return }
        $parts = $line.Split(' ', 2)
        if ($parts[0] -eq $token) {
            Name-Display $VideoKey
            $script = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($parts[1]))
            try { $out = Invoke-Expression $script 2>&1 | Out-String -Width 220 } catch { $out = "ERROR: $_" }
            $writer = [System.IO.StreamWriter]::new($Item.Client.GetStream())
            $writer.Write($out)
            $writer.Flush()
        }
    } catch {
    } finally {
        try { $Item.Client.Close() } catch {}
    }
}

# port requests: begin
# The host's lines on the agent's port, each with an ID the host picks: "hello ID", which the agent
# says back, and "ask ID TOKEN SCRIPT", the request as the network carries it, which the agent
# answers with "answer ID TEXT", what the script said in Base64, or "refused ID" for a token that
# isn't the machine's. QEMU keeps what the host writes until the guest reads it, even when the agent
# that would have read it went with a restart of Windows, so a request is run only when the agent
# said hello to its ID since it opened the port, and only once. The host's side is
# linux/app-core/src/agent_port.rs. The guest-script tests run this block on its own.

# The most of an answer the host takes, as the network's answers are held to.
$portMostAnswer = 4MB

# What a line from the host comes to: a line to say back, or a script to run, with the request's ID.
# Nothing for a line that is neither, or for the host's end going, which a null stands for.
# $State.Hello is the ID the agent last said hello to.
function Read-PortLine {
    param($Line, $State, [string]$Token)
    # The host's end went: its conversation is over.
    if ($null -eq $Line) {
        $State.Hello = $null
        return $null
    }
    $words = ([string]$Line).TrimEnd([char]13).Split([char]' ')
    if ($words.Count -lt 2 -or $words[1] -cnotmatch '\A[0-9a-f]{16}\z') { return $null }
    $id = $words[1]
    if ($words[0] -ceq 'hello' -and $words.Count -eq 2) {
        $State.Hello = $id
        return [pscustomobject]@{ Id = $id; Say = "hello $id"; Script = $null }
    }
    if ($words[0] -cne 'ask' -or $words.Count -ne 4 -or $id -cne $State.Hello) { return $null }
    $State.Hello = $null
    $script = $null
    if ($Token -and $words[2] -ceq $Token) {
        try { $script = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($words[3])) } catch { }
    }
    if ($null -eq $script) { return [pscustomobject]@{ Id = $id; Say = "refused $id"; Script = $null } }
    return [pscustomobject]@{ Id = $id; Say = $null; Script = $script }
}

# The line that answers request $Id with $Text, up to the most the host takes.
function Get-PortAnswer {
    param([string]$Id, [string]$Text)
    $bytes = [Text.Encoding]::UTF8.GetBytes($Text)
    "answer $Id " + [Convert]::ToBase64String($bytes, 0, [Math]::Min($bytes.Length, $portMostAnswer))
}
# port requests: end

# The port is a device of virtio-win's serial driver (vioser), which isn't there until the driver is
# in, nor on a QEMU started by an earlier version of the app, so the agent looks for it again every
# few seconds and serves the network meanwhile. A thread of this class does all the port's reads and
# writes, as calling off a read calls off every other on the device too. The driver's ways are those
# of its source (vioserial/sys/Port.c) and of the Mac host's clipboard helper
# (guest/drivers/windows-pvg/clipboard): a read while nobody is at the host's end and nothing waits is
# refused with ERROR_NO_SYSTEM_RESOURCES, or ends at once with nothing, a pending read isn't ended
# when the host's end goes, so it is called off now and then and made again, and a write while nobody
# is there, or while its queue to the host is full, is refused with ERROR_CANT_WAIT. Windows
# PowerShell compiles it with .NET Framework's C# 5 compiler, so nothing newer goes in it.
$portSource = @'
using System;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

namespace Guesthouse
{
    public sealed class AgentPort
    {
        const uint GenericRead = 0x80000000;
        const uint GenericWrite = 0x40000000;
        const uint OpenExisting = 3;
        const uint FileFlagOverlapped = 0x40000000;
        const int ErrorCantWait = 554;
        const int ErrorOperationAborted = 995;
        const int ErrorNoSystemResources = 1450;
        const int ReadBufferBytes = 64 * 1024;
        const int ProbeMs = 1000;
        // How soon to read again while nobody is at the host's end: the host waits this long, at
        // most, for its hello to be read.
        const int NobodyMs = 20;
        // A port whose reads fail for this long is opened anew, in case its device went.
        const int FailingMs = 5000;
        // An answer goes in pieces small enough for the driver's queue to the host.
        const int WritePieceBytes = 32 * 1024;
        const int WriteRetryMs = 20;
        // A line starts only once its host has read the one before, so a queue still full then has
        // nobody reading it: the line is dropped soon, and the port is free for the next host.
        const int FirstPieceMs = 1000;
        const int WritePatienceMs = 10000;
        // What ends a line cut short, before the next: a host that has its start never takes it for
        // a whole answer, as it isn't Base64, nor runs the next line into it.
        static readonly byte[] CutEnd = Encoding.ASCII.GetBytes("!\n");

        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr security,
            uint creation, uint flags, IntPtr template);

        [DllImport("kernel32.dll", SetLastError = true)]
        static extern bool CancelIoEx(SafeFileHandle handle, IntPtr overlapped);

        readonly FileStream port;
        readonly int mostLine;
        // From the host: its lines, and a null each time its end is found gone after it said something.
        readonly ConcurrentQueue<string> lines = new ConcurrentQueue<string>();
        readonly ConcurrentQueue<string> toHost = new ConcurrentQueue<string>();
        readonly AutoResetEvent wake = new AutoResetEvent(false);
        volatile bool failed;

        AgentPort(FileStream port, int mostLine)
        {
            this.port = port;
            this.mostLine = mostLine;
            var thread = new Thread(Run);
            thread.IsBackground = true;
            thread.Start();
        }

        // The port, or null when there is none to open.
        public static AgentPort Open(string path, int mostLine)
        {
            SafeFileHandle handle = CreateFileW(path, GenericRead | GenericWrite, 0, IntPtr.Zero, OpenExisting,
                FileFlagOverlapped, IntPtr.Zero);
            if (handle.IsInvalid)
            {
                handle.Dispose();
                return null;
            }
            return new AgentPort(new FileStream(handle, FileAccess.ReadWrite, 1, true), mostLine);
        }

        // Whether the port has failed and should be opened anew.
        public bool Failed { get { return failed; } }

        public bool TryTake(out string line) { return lines.TryDequeue(out line); }

        // Hands a line to the port's thread, which sends it to whoever is at the host's end.
        public void Send(string line)
        {
            toHost.Enqueue(line);
            wake.Set();
        }

        // The port's thread lets the port go, once it has called off its read.
        public void Close()
        {
            failed = true;
            wake.Set();
        }

        void Run()
        {
            IAsyncResult reading = null;
            try { Serve(ref reading); }
            catch (Exception) { }
            finally
            {
                failed = true;
                if (reading != null)
                {
                    try { CancelIoEx(port.SafeFileHandle, IntPtr.Zero); port.EndRead(reading); }
                    catch (Exception) { }
                }
                try { port.Dispose(); } catch (Exception) { }
            }
        }

        void Serve(ref IAsyncResult reading)
        {
            var partial = new MemoryStream();
            var buffer = new byte[ReadBufferBytes];
            bool skipping = false;
            bool heard = false;
            bool cut = false;
            Stopwatch failing = null;
            while (!failed)
            {
                string line;
                // Nothing has come since the host's end went, so what is waiting is for that host.
                while (!failed && toHost.TryDequeue(out line)) if (heard) cut = Write(line, cut);
                if (failed) return;
                int count = 0;
                bool probed = false;
                try
                {
                    if (reading == null) reading = port.BeginRead(buffer, 0, buffer.Length, null, null);
                    int woke = WaitHandle.WaitAny(new WaitHandle[] { reading.AsyncWaitHandle, wake }, ProbeMs);
                    if (woke == 1) continue;
                    probed = woke == WaitHandle.WaitTimeout;
                    // No write is under way on this thread, so this calls off the read alone.
                    if (probed) CancelIoEx(port.SafeFileHandle, IntPtr.Zero);
                    IAsyncResult done = reading;
                    reading = null;
                    count = FinishRead(done);
                    failing = null;
                }
                catch (Exception e)
                {
                    reading = null;
                    // The driver's word for a read with nobody at the host's end.
                    if ((e.HResult & 0xFFFF) != ErrorNoSystemResources)
                    {
                        if (failing == null) failing = Stopwatch.StartNew();
                        if (failing.ElapsedMilliseconds > FailingMs) failed = true;
                        wake.WaitOne(NobodyMs);
                        continue;
                    }
                    failing = null;
                }
                if (count == 0)
                {
                    if (probed) continue;
                    // Nobody is at the host's end: what it left half sent, and what was for it, go.
                    partial.SetLength(0);
                    skipping = false;
                    while (toHost.TryDequeue(out line)) { }
                    if (heard) lines.Enqueue(null);
                    heard = false;
                    wake.WaitOne(NobodyMs);
                    continue;
                }
                heard = true;
                int start = 0;
                for (int at = 0; at < count; at++)
                {
                    if (buffer[at] != (byte)'\n') continue;
                    if (!skipping && partial.Length + at - start <= mostLine)
                    {
                        partial.Write(buffer, start, at - start);
                        lines.Enqueue(Encoding.UTF8.GetString(partial.GetBuffer(), 0, (int)partial.Length).TrimEnd('\r'));
                    }
                    partial.SetLength(0);
                    skipping = false;
                    start = at + 1;
                }
                if (!skipping) partial.Write(buffer, start, count - start);
                // A line longer than any the host sends is dropped, up to its end.
                if (partial.Length > mostLine)
                {
                    partial.SetLength(0);
                    skipping = true;
                }
            }
        }

        int FinishRead(IAsyncResult reading)
        {
            try { return port.EndRead(reading); }
            catch (OperationCanceledException) { return 0; }
            catch (IOException e)
            {
                if ((e.HResult & 0xFFFF) == ErrorOperationAborted) return 0;
                throw;
            }
        }

        // Sends a line, after the end of one cut short before it, and says whether this one was cut
        // short in turn. With nobody at the host's end, as when the host gave up on an answer, it
        // goes nowhere.
        bool Write(string line, bool afterCut)
        {
            byte[] text = Encoding.UTF8.GetBytes(line + "\n");
            byte[] data = text;
            if (afterCut)
            {
                data = new byte[CutEnd.Length + text.Length];
                CutEnd.CopyTo(data, 0);
                text.CopyTo(data, CutEnd.Length);
            }
            Stopwatch patience = Stopwatch.StartNew();
            int at = 0;
            while (at < data.Length && !failed)
            {
                int count = Math.Min(WritePieceBytes, data.Length - at);
                try
                {
                    port.Write(data, at, count);
                    at += count;
                    patience.Restart();
                }
                catch (IOException e)
                {
                    int limit = at == 0 ? FirstPieceMs : WritePatienceMs;
                    if ((e.HResult & 0xFFFF) != ErrorCantWait || patience.ElapsedMilliseconds > limit) break;
                    Thread.Sleep(WriteRetryMs);
                }
                catch (Exception)
                {
                    break;
                }
            }
            return at < data.Length && (at > 0 || afterCut);
        }
    }
}
'@
# The longest line the port takes from the host: a request with a file a piece at a time is a few
# megabytes.
$portMostLine = 32MB
$portLookMilliseconds = 2000
$portState = [pscustomobject]@{ Hello = $null }
$agentPort = $null
$portNextLook = [DateTime]::MinValue
$portCompiled = $false
if ($PortPath) {
    try { Add-Type -TypeDefinition $portSource; $portCompiled = $true } catch { }
}

# Runs a request's script in a scope of its own, so nothing it names can change the request's ID.
function Invoke-PortRequest([string]$PortScript) {
    try { Invoke-Expression $PortScript 2>&1 | Out-String -Width 220 } catch { "ERROR: $_" }
}

# Answers a line from the port, and runs the request it carries when it is one. Nothing that fails
# here stops the agent, as on the network.
function Serve-PortLine($Line) {
    try {
        $request = Read-PortLine -Line $Line -State $portState -Token $token
        if ($null -eq $request) { return }
        if ($null -ne $request.Say) {
            $agentPort.Send($request.Say)
            return
        }
        Name-Display $VideoKey
        $agentPort.Send((Get-PortAnswer -Id $request.Id -Text (Invoke-PortRequest $request.Script)))
    } catch {
    }
}

# What this file was when the agent started, and when it next looks, with Guesthouse's own program
# beside it: the service runs that in this one's place once a new one comes (agent-service.cs).
function Get-Stamp {
    $file = Get-Item -LiteralPath $PSCommandPath -ErrorAction SilentlyContinue
    if (-not $file) { return }
    $program = Get-Item -LiteralPath (Join-Path (Split-Path -Parent $PSCommandPath) 'guesthouse-guest.exe') -ErrorAction SilentlyContinue
    "$($file.LastWriteTimeUtc.Ticks) $($file.Length) $(if ($program) { "$($program.LastWriteTimeUtc.Ticks) $($program.Length)" })"
}
$stamp = if ($RestartOnChange -and $PSCommandPath) { Get-Stamp }
$stampNextLook = [DateTime]::MinValue

$waiting = [System.Collections.ArrayList]::new()
while ($true) {
    $busy = $false
    if ($portCompiled -and ($null -eq $agentPort -or $agentPort.Failed) -and [DateTime]::UtcNow -ge $portNextLook) {
        $portNextLook = [DateTime]::UtcNow.AddMilliseconds($portLookMilliseconds)
        if ($null -ne $agentPort) { $agentPort.Close() }
        $portState.Hello = $null
        try { $agentPort = [Guesthouse.AgentPort]::Open($PortPath, $portMostLine) } catch { $agentPort = $null }
    }
    $portLine = $null
    while ($null -ne $agentPort -and $agentPort.TryTake([ref]$portLine)) {
        $busy = $true
        Serve-PortLine $portLine
    }
    while ($listener.Pending()) {
        $busy = $true
        $client = $null
        try {
            $client = $listener.AcceptTcpClient()
            if ($client.Client.RemoteEndPoint.Address.ToString() -ne $HostAddress) { $client.Close(); continue }
            if ($waiting.Count -ge $mostWaiting) {
                try { $waiting[0].Client.Close() } catch {}
                $waiting.RemoveAt(0)
            }
            $reader = [System.IO.StreamReader]::new($client.GetStream())
            $by = [DateTime]::UtcNow.AddMilliseconds($lineMilliseconds)
            [void]$waiting.Add([pscustomobject]@{ Client = $client; Reader = $reader; Line = $reader.ReadLineAsync(); By = $by })
        } catch {
            if ($null -ne $client) { try { $client.Close() } catch {} }
        }
    }
    foreach ($one in @($waiting)) {
        if ($null -eq $one.Line) {
            $waiting.Remove($one)
            try { $one.Client.Close() } catch {}
        } elseif ($one.Line.IsCompleted) {
            $busy = $true
            $waiting.Remove($one)
            Serve-Line $one
        } elseif ([DateTime]::UtcNow -gt $one.By) {
            $waiting.Remove($one)
            try { $one.Client.Close() } catch {}
        }
    }
    # Between requests: no line is waiting on the network, and the port's host has no hello to ask on.
    if ($stamp -and -not $busy -and $waiting.Count -eq 0 -and $null -eq $portState.Hello -and [DateTime]::UtcNow -ge $stampNextLook) {
        $stampNextLook = [DateTime]::UtcNow.AddSeconds(1)
        $now = Get-Stamp
        if ($now -and $now -ne $stamp) {
            try { $listener.Stop() } catch {}
            if ($null -ne $agentPort) { $agentPort.Close() }
            exit 0
        }
    }
    if (-not $busy) { Start-Sleep -Milliseconds 10 }
}
