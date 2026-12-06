# Sent by the host through the agent once the desktop is up. Makes the folder NVIDIA's settings store
# lives in, with a copy of the driver's own profile database in it. The driver's installer would do
# this, and a guest never runs it. A program that reads its profile through NVAPI stops at start
# without the folder, as NVAPI can't open the store. The files stay once they exist, as NVAPI writes
# them. The driver's database is read-only where it's copied from and a copy keeps that, so it's
# cleared here at every start: with it, nothing can save a profile.
#
# With $on set above it (the machine's "Faster programs in a window"), it also has the driver present
# Vulkan and OpenGL through a DXGI swap chain, by the global profile. Under the default the driver
# presents those through a copy of every frame into guest memory when vsync is off; through DXGI the
# frame stays on the card. Only a value written here is ever changed or taken back, and a value the
# user set stays.
$store = Join-Path $env:ProgramData 'NVIDIA Corporation\Drs'
$usersSid = 'S-1-5-32-545'
$names = 'nvdrsdb0.bin', 'nvdrsdb1.bin'
$driverFolders = Join-Path $env:windir 'System32\HostDriverStore\FileRepository\nv_dispi.inf_amd64_*'

function Clear-ReadOnly {
    foreach ($name in $names) {
        $file = Get-Item -LiteralPath (Join-Path $store $name) -Force -ErrorAction Stop
        if ($file.IsReadOnly) { $file.IsReadOnly = $false }
    }
}

function Place-Store {
$missing = $names | Where-Object { -not (Test-Path -LiteralPath (Join-Path $store $_)) }
if (-not $missing) {
    try { Clear-ReadOnly; "kept $store" } catch { "FAILED $store`: $($_.Exception.Message)" }
    return
}
$database = Get-ChildItem -Path (Join-Path $driverFolders 'nvdrsdb.bin') -ea 0 |
    Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
if (-not $database) { "no nvdrsdb.bin under $driverFolders"; return }
try {
    New-Item -ItemType Directory -Path $store -Force -ErrorAction Stop | Out-Null
    foreach ($name in $missing) {
        Copy-Item -LiteralPath $database.FullName -Destination (Join-Path $store $name) -Force -ErrorAction Stop
    }
    $users = (New-Object System.Security.Principal.SecurityIdentifier $usersSid).Translate([System.Security.Principal.NTAccount]).Value
    $said = & icacls $store /grant "${users}:(OI)(CI)M" /T 2>&1
    if ($LASTEXITCODE -ne 0) { throw "icacls: $said" }
    Clear-ReadOnly
    "made $store from $($database.FullName)"
} catch {
    "FAILED $store`: $($_.Exception.Message)"
}
}

# What the global profile gets, as id and value. 0x20D690F8, NVIDIA's "Vulkan/OpenGL present method", at
# 1 prefers the layered DXGI swap chain. 0x2065EF11 bit 1 lets OpenGL make that chain when the
# display it draws on isn't one the driver keeps, which is how it is once display-name.ps1 has
# renamed ours. 0x20324987 bit 8 has the chain take OpenGL's own surface instead of going through
# the driver's interop copies, and bit 1 has the driver present OpenGL from the program's own thread
# instead of a thread of its own. With that thread, a program that draws while its window is still
# being made, as GravityMark does, could wait for its first frame forever. Without that thread,
# OpenGL's top frame rate is lower. The driver's own default for each is 0 or automatic.
$settings = @(@(0x20D690F8, 1), @(0x2065EF11, 2), @(0x20324987, 0x102))
# Where it's noted that a value in the global profile is ours: for each id, the value written, as
# text such as 0x102. A value is ours while the profile still has it.
$markKey = 'HKLM:\SOFTWARE\Guesthouse\NvidiaProfile'
# Earlier versions marked a value with the number 1, which doesn't say which. Each wrote only these,
# so a 1 means the value here. Never change them: a new value goes in $settings, and the mark says it.
# A mark is text, starting 0x, so it can't be read as one of these, nor by those versions as their 1.
$markedWithOne = @{ '0x20D690F8' = 1; '0x2065EF11' = 2; '0x20324987' = 0x100 }

$drs = @'
using System;
using System.Runtime.InteropServices;
public static class GuesthouseDrs {
    [DllImport("nvapi64.dll", EntryPoint = "nvapi_QueryInterface")] static extern IntPtr Query(uint id);
    delegate int NoArgs();
    delegate int Session(IntPtr session);
    delegate int NewSession(out IntPtr session);
    delegate int BaseProfile(IntPtr session, out IntPtr profile);
    delegate int GetSetting(IntPtr session, IntPtr profile, uint id, [In, Out] byte[] setting);
    delegate int SetSetting(IntPtr session, IntPtr profile, [In, Out] byte[] setting);
    delegate int DeleteSetting(IntPtr session, IntPtr profile, uint id);
    // NVDRS_SETTING_V1: version, name (2048 UTF-16), id, type, location, two flags, two 4100-byte values.
    const int SettingSize = 12320, IdAt = 4100, TypeAt = 4104, ValueAt = 8220;
    const int NotFound = -160;
    static T Call<T>(uint id) where T : class {
        IntPtr at = Query(id);
        if (at == IntPtr.Zero) throw new Exception("NVAPI has no function 0x" + id.ToString("x8"));
        return Marshal.GetDelegateForFunctionPointer(at, typeof(T)) as T;
    }
    static void Check(int status, string what) {
        if (status != 0) throw new Exception(what + " said " + status);
    }
    static byte[] Setting() {
        byte[] setting = new byte[SettingSize];
        BitConverter.GetBytes(SettingSize | (1 << 16)).CopyTo(setting, 0);
        return setting;
    }
    // The global profile's value, or -1 when it has none.
    public static long Read(uint id) {
        return Run(s => {
            byte[] setting = Setting();
            int status = Call<GetSetting>(0x73BF8338)(s.Item1, s.Item2, id, setting);
            if (status == NotFound) return -1;
            Check(status, "reading the setting");
            return BitConverter.ToUInt32(setting, ValueAt);
        });
    }
    public static void Write(uint id, uint value) {
        Run(s => {
            byte[] setting = Setting();
            BitConverter.GetBytes(id).CopyTo(setting, IdAt);
            BitConverter.GetBytes(0).CopyTo(setting, TypeAt);
            BitConverter.GetBytes(value).CopyTo(setting, ValueAt);
            Check(Call<SetSetting>(0x577DD202)(s.Item1, s.Item2, setting), "writing the setting");
            Check(Call<Session>(0xFCBC7E14)(s.Item1), "saving");
            return 0;
        });
    }
    public static void Remove(uint id) {
        Run(s => {
            Check(Call<DeleteSetting>(0xE4A26362)(s.Item1, s.Item2, id), "removing the setting");
            Check(Call<Session>(0xFCBC7E14)(s.Item1), "saving");
            return 0;
        });
    }
    static long Run(Func<Tuple<IntPtr, IntPtr>, long> work) {
        Check(Call<NoArgs>(0x0150E828)(), "starting NVAPI");
        IntPtr session, profile;
        Check(Call<NewSession>(0x0694D52E)(out session), "opening the settings");
        try {
            Check(Call<Session>(0x375DBD6B)(session), "loading the settings");
            Check(Call<BaseProfile>(0xDA8466A0)(session, out profile), "finding the global profile");
            return work(Tuple.Create(session, profile));
        } finally {
            Call<Session>(0xDAD9CFF8)(session);
        }
    }
}
'@

# The value a mark says was written, or -1 for no mark, or one this can't read.
function Read-Written([string]$Name, $Mark) {
    if ($Mark -is [string] -and $Mark.StartsWith('0x')) {
        $value = $Mark -as [uint32]
        if ($null -ne $value) { return [long]$value }
    } elseif ($Mark -is [int] -and $Mark -eq 1 -and $markedWithOne.ContainsKey($Name)) {
        return [long]$markedWithOne[$Name]
    }
    -1
}

# What to do with one setting: its value now (-1 when the global profile has none), the value wanted,
# the value the mark says was written (-1 when there's no mark), and whether the setting is on. Write
# sets the value and marks it as ours, Remove takes it out of the profile, and Forget drops the mark.
function Plan-Setting([long]$Value, [long]$Want, [long]$Written, [bool]$On, [string]$Name) {
    $plan = [ordered]@{ Write = $false; Remove = $false; Forget = $false; Said = "kept $Name" }
    $ours = $Written -ge 0
    if ($ours -and $Value -ne $Written) {
        # The user changed it since, or took it out: it's theirs now.
        $plan.Forget = $true
        $ours = $false
        if ($Value -ge 0) { $plan.Said = "kept $Name = $Value, the user's"; return [pscustomobject]$plan }
    }
    if ($On) {
        # The user's own value stays theirs and unmarked, even where it's the one wanted.
        if ($Value -eq $Want) { return [pscustomobject]$plan }
        if ($Value -ge 0 -and -not $ours) { $plan.Said = "kept $Name = $Value, the user's"; return [pscustomobject]$plan }
        # Not there, or ours from an earlier version.
        $plan.Write = $true
        $plan.Forget = $false
        $plan.Said = "set $Name = $Want"
        return [pscustomobject]$plan
    }
    if (-not $ours) { return [pscustomobject]$plan }
    $plan.Remove = $true
    $plan.Forget = $true
    $plan.Said = "took back $Name"
    [pscustomobject]$plan
}

function Read-Setting([uint32]$Id) {
    if (-not ('GuesthouseDrs' -as [type])) { Add-Type -TypeDefinition $drs -ErrorAction Stop }
    [GuesthouseDrs]::Read($Id)
}
function Write-Setting([uint32]$Id, [uint32]$Value) { [GuesthouseDrs]::Write($Id, $Value) }
function Remove-Setting([uint32]$Id) { [GuesthouseDrs]::Remove($Id) }
function Read-Mark([string]$Name) { (Get-ItemProperty -LiteralPath $markKey -ea 0).$Name }
function Set-Mark([string]$Name, [uint32]$Value) {
    if (-not (Test-Path -LiteralPath $markKey)) { New-Item -Path $markKey -Force -ErrorAction Stop | Out-Null }
    # Over an earlier version's number, as -Force makes it anew.
    New-ItemProperty -LiteralPath $markKey -Name $Name -PropertyType String -Value ('0x{0:X}' -f $Value) -Force -ErrorAction Stop | Out-Null
}
function Clear-Mark([string]$Name) { Remove-ItemProperty -LiteralPath $markKey -Name $Name -ErrorAction Stop }

function Set-Profile {
    try {
        $said = foreach ($setting in $settings) {
            $id, $want = [uint32]$setting[0], [uint32]$setting[1]
            $markName = '0x{0:X8}' -f $id
            $written = Read-Written $markName (Read-Mark $markName)
            $plan = Plan-Setting (Read-Setting $id) $want $written ([bool]$on) $markName
            if ($plan.Write) { Write-Setting $id $want; Set-Mark $markName $want }
            if ($plan.Remove) { Remove-Setting $id }
            if ($plan.Forget) { Clear-Mark $markName }
            $plan.Said
        }
        if (@($said | Where-Object { -not $_.StartsWith('kept') }).Count -eq 0) { 'kept the profile' }
        else { 'profile: ' + ($said -join ', ') }
    } catch {
        "FAILED profile: $($_.Exception.Message)"
    }
}

$said = @(Place-Store)
if (-not ($said -match '^(FAILED|no nvdrsdb)')) { $said += Set-Profile }
$said -join "`n"
