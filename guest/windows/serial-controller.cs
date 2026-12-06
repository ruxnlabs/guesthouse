// The VM's virtio-serial controller, which the app gives every Windows machine and which the agent's
// own port is on. Whether it is there tells the VM from a PC, as when the same Windows starts from its
// drive without the VM: there's no such device then. The agent's service (agent-service.cs) runs the
// agent and keeps the users' sessions' pipes only while it is there, and the helper in each session
// (session-helper.cs) ends at once without it. guest-tools.ps1 compiles this into both programs.
//
// It goes by the controller and not by the port, as a controller whose driver isn't in yet has no
// port. A controller someone disabled counts as gone. A look is one call into cfgmgr32, which any
// account may make.
using System;
using System.Runtime.InteropServices;

namespace Guesthouse
{
    public static class SerialController
    {
        // The controller in its transitional and its modern PCI form.
        static readonly string[] Ids = { @"PCI\VEN_1AF4&DEV_1003&", @"PCI\VEN_1AF4&DEV_1043&" };
        const int CrSuccess = 0;
        const int CrBufferSmall = 0x1A;
        const int FilterEnumerator = 0x1;
        const int FilterPresent = 0x100;
        const int HasProblem = 0x400;
        const int ProblemDisabled = 22;

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Get_Device_ID_List_SizeW(out int size, string filter, int flags);

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Get_Device_ID_ListW(string filter, char[] buffer, int size, int flags);

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Locate_DevNodeW(out int node, string id, int flags);

        [DllImport("cfgmgr32.dll")]
        static extern int CM_Get_DevNode_Status(out int status, out int problem, int node, int flags);

        // 1 when the controller is there and not disabled, 0 when it isn't, -1 when Windows didn't say.
        public static int Here()
        {
            for (int attempt = 0; attempt < 2; attempt++)
            {
                int size;
                if (CM_Get_Device_ID_List_SizeW(out size, "PCI", FilterEnumerator | FilterPresent) != CrSuccess) return -1;
                var buffer = new char[size + 1];
                int listed = CM_Get_Device_ID_ListW("PCI", buffer, buffer.Length, FilterEnumerator | FilterPresent);
                if (listed == CrBufferSmall) continue;
                if (listed != CrSuccess) return -1;
                foreach (string id in new string(buffer).Split('\0'))
                {
                    if (IsController(id) && Enabled(id)) return 1;
                }
                return 0;
            }
            return -1;
        }

        static bool IsController(string id)
        {
            foreach (string start in Ids)
            {
                if (id.StartsWith(start, StringComparison.OrdinalIgnoreCase)) return true;
            }
            return false;
        }

        static bool Enabled(string id)
        {
            int node, status, problem;
            if (CM_Locate_DevNodeW(out node, id, 0) != CrSuccess) return false;
            if (CM_Get_DevNode_Status(out status, out problem, node, 0) != CrSuccess) return true;
            return (status & HasProblem) == 0 || problem != ProblemDisabled;
        }
    }
}
