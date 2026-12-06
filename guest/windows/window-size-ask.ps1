# Sent by the host through the agent, with $request first: a width, a height, a rate and the driver's
# modes. The agent has the key of the helper's start, which shows the helper who asks. When the helper
# answers with the modes the driver has to be given for the size, this gives them, as only an
# administrator may, and asks again. What reaches the driver is only ever modes: the host's, the size
# asked for, and the one the helper keeps listed while it is the screen's. In a scope of its own, as
# the agent runs this among its own $client and $writer.
& {
    . 'C:\Program Files\Guesthouse\session.ps1'
    . 'C:\Program Files\Guesthouse\helper-link.ps1'
    $key = Get-ViewerHelperKey window-size
    # Each ask within 5 seconds, so both and the driver's fit in the host's wait; the helper itself gives
    # up on Windows after four.
    function Ask([string]$line) {
        $helper = Connect-ViewerHelper 8768 $key 5000
        if (-not $helper) { return '' }
        try {
            if (-not (Send-HelperText $helper "$line`n")) { return '' }
            "$(Read-HelperRest $helper 4KB)"
        } finally {
            $helper.Client.Dispose()
        }
    }
    # The modes the helper asked the driver to have, if they are such: the host's own, the size
    # asked for, and at most one more, each a width, a height and a rate, with nothing else in the
    # list, as it goes to the driver as it is.
    function Test-Modes([string]$Asked, [string]$Modes) {
        $words = $Asked.Split(' ')
        $own = @($words[3].Split(',') | Where-Object { $_ })
        $wanted = '{0}x{1}x{2}' -f $words[0], $words[1], $words[2]
        $listed = @($Modes.Split(','))
        $more = @($listed | Where-Object { $_ -notin $own -and $_ -ne $wanted })
        $wanted -in $listed -and $more.Count -le 1 -and $listed.Count -le $own.Count + 2 -and
            -not @($listed | Where-Object { $_ -notmatch '^\d{2,5}x\d{2,5}x\d{1,3}$' }).Count
    }
    if (-not $key) { return }
    $said = Ask $request
    if ($said.StartsWith('modes ') -and -not (Test-Modes $request $said.Substring(6))) {
        $said = 'modes not given: the helper asked for others'
    } elseif ($said.StartsWith('modes ')) {
        if (-not ('Guesthouse.WindowSizeDriver' -as [type])) {
            Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices; using System.Text;
using Microsoft.Win32.SafeHandles;
namespace Guesthouse {
public static class WindowSizeDriver {
  // CTL_CODE(FILE_DEVICE_UNKNOWN, 0x800, METHOD_BUFFERED, FILE_WRITE_DATA), IOCTL_VDD_COMMAND in the
  // driver's vdd_control_ioctl.h, which also has the interface's GUID.
  const uint Command = 0x22A000;
  const uint ListPresent = 0, GenericReadWrite = 0xC0000000, ShareReadWrite = 3, OpenExisting = 3;
  static Guid Interface = new Guid("DA9F8C2B-7E4F-49A1-9D4E-6F2B0E1A0C4D");
  [DllImport("cfgmgr32.dll", CharSet=CharSet.Unicode)] static extern int CM_Get_Device_Interface_List_SizeW(out uint size, ref Guid g, string id, uint flags);
  [DllImport("cfgmgr32.dll", CharSet=CharSet.Unicode)] static extern int CM_Get_Device_Interface_ListW(ref Guid g, string id, [Out] char[] list, uint size, uint flags);
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);
  [DllImport("kernel32.dll", SetLastError=true)] static extern bool DeviceIoControl(SafeFileHandle device, uint code, byte[] input, int inputSize, IntPtr output, int outputSize, out int returned, IntPtr overlapped);
  public static string Send(string command) {
    uint size;
    if (CM_Get_Device_Interface_List_SizeW(out size, ref Interface, null, ListPresent) != 0 || size <= 1) return "no control device";
    char[] list = new char[size];
    if (CM_Get_Device_Interface_ListW(ref Interface, null, list, size, ListPresent) != 0) return "no control device";
    string path = new string(list).Split('\0')[0];
    using (SafeFileHandle device = CreateFileW(path, GenericReadWrite, ShareReadWrite, IntPtr.Zero, OpenExisting, 0, IntPtr.Zero)) {
      if (device.IsInvalid) return "not opened, error " + Marshal.GetLastWin32Error();
      byte[] words = Encoding.Unicode.GetBytes(command + "\0");
      int returned;
      if (!DeviceIoControl(device, Command, words, words.Length, IntPtr.Zero, 0, out returned, IntPtr.Zero)) {
        return "refused, error " + Marshal.GetLastWin32Error();
      }
      return "sent";
    }
  }
}
}
'@
        }
        $sent = [Guesthouse.WindowSizeDriver]::Send('SETMODES ' + $said.Substring(6))
        $said = if ($sent -eq 'sent') { Ask "$request listed" } else { "modes $sent" }
    }
    'answer ' + $said
}
