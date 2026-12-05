// The Start menu's programs, which program a window is of, and a program's icon.
// One part of app-windows: the parts are joined in the order the host names, into the one file the
// guest compiles. See app-windows-native.cs for what the helper is.
namespace Guesthouse {

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Imaging;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Text;
using System.Threading;
using System.Windows.Forms;

public partial class AppWindows
{
    // ================================================================ The Start menu's programs
    const int IconSide = 48;
    const int AppsDepth = 6;
    // Shortcuts of this kind are in the list, marked minor, as nobody starts one to work.
    static readonly string[] MinorWords = new string[] { "uninstall", "help", "readme", "read me", "manual", "license", "release notes", "documentation" };

    static string[] StartMenuFolders()
    {
        return new string[] {
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.CommonStartMenu), "Programs"),
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.StartMenu), "Programs") };
    }

    // The id of a program is its shortcut's place in the Start menu, with forward slashes and no ".lnk"; the user's own copy wins over the shared one.
    static string ShortcutOf(string id)
    {
        if (id.IndexOf("..", StringComparison.Ordinal) >= 0 || Path.IsPathRooted(id)) return null;
        string[] folders = StartMenuFolders();
        for (int i = folders.Length - 1; i >= 0; i--)
        {
            string path = Path.Combine(folders[i], id.Replace('/', '\\') + ".lnk");
            if (File.Exists(path)) return path;
        }
        return null;
    }

    static string TargetOf(string shortcut)
    {
        try
        {
            Type shell = Type.GetTypeFromProgID("WScript.Shell");
            object sh = Activator.CreateInstance(shell);
            object link = shell.InvokeMember("CreateShortcut", BindingFlags.InvokeMethod, null, sh, new object[] { shortcut });
            return Convert.ToString(link.GetType().InvokeMember("TargetPath", BindingFlags.GetProperty, null, link, null), CultureInfo.InvariantCulture);
        }
        catch { return ""; }
    }

    static string IconOf(string shortcut)
    {
        try
        {
            using (Icon icon = Icon.ExtractAssociatedIcon(shortcut))
            using (Bitmap small = new Bitmap(IconSide, IconSide))
            using (Graphics g = Graphics.FromImage(small))
            using (MemoryStream png = new MemoryStream())
            {
                g.InterpolationMode = System.Drawing.Drawing2D.InterpolationMode.HighQualityBicubic;
                using (Bitmap whole = icon.ToBitmap()) g.DrawImage(whole, 0, 0, IconSide, IconSide);
                small.Save(png, ImageFormat.Png);
                return Convert.ToBase64String(png.ToArray());
            }
        }
        catch { return ""; }
    }

    void Apps(Link link, long n, bool icons)
    {
        ThreadPool.QueueUserWorkItem(delegate
        {
            try
            {
                SortedDictionary<string, string> found = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                foreach (string folder in StartMenuFolders())
                {
                    if (!Directory.Exists(folder)) continue;
                    foreach (string file in Directory.GetFiles(folder, "*.lnk", SearchOption.AllDirectories))
                    {
                        string id = file.Substring(folder.Length + 1);
                        id = id.Substring(0, id.Length - 4).Replace('\\', '/');
                        if (id.Split('/').Length > AppsDepth) continue;
                        found[id] = file;
                    }
                }
                StringBuilder sb = new StringBuilder("{\"t\":\"answer\",\"re\":" + L(n) + ",\"ok\":true,\"apps\":[");
                bool first = true;
                foreach (KeyValuePair<string, string> app in found)
                {
                    string name = Path.GetFileNameWithoutExtension(app.Value);
                    bool minor = false;
                    foreach (string word in MinorWords) if (name.IndexOf(word, StringComparison.OrdinalIgnoreCase) >= 0) minor = true;
                    if (!first) sb.Append(',');
                    first = false;
                    // The shortcut's own icon carries the arrow Windows puts on shortcuts, so the program's is taken where there is one.
                    string target = TargetOf(app.Value);
                    sb.Append("{\"id\":"); Js(sb, app.Key);
                    sb.Append(",\"name\":"); Js(sb, name);
                    sb.Append(",\"target\":"); Js(sb, target);
                    sb.Append(",\"icon\":"); Js(sb, icons ? IconOf(File.Exists(target) ? target : app.Value) : "");
                    sb.Append(",\"minor\":").Append(B(minor)).Append('}');
                }
                link.Send(sb.Append("]}").ToString());
            }
            catch (Exception ex) { Answer(link, n, false, ex.Message); }
        });
    }


    // ================================================================ Which program a window is of
    // `app` is the same for every window of a program and for every run of it: the program's full path, or
    // "aumid:" and the Application User Model ID of a packaged (Store) app. A Store app's window belongs to
    // ApplicationFrameHost.exe, the same process for all of them, so the program is the process of the
    // CoreWindow inside the frame. `name` is what the program calls itself, not the window's title.
    const uint PROCESS_QUERY_LIMITED_INFORMATION_ID = 0x1000;
    const int IdTriesMost = 3;                 // scans a frame host's window waits for its CoreWindow before it counts as the host's own
    Dictionary<string, string> programNames = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);

    static string FullPathOf(uint pid)
    {
        IntPtr process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION_ID, false, pid);
        if (process == IntPtr.Zero) return "";
        try
        {
            StringBuilder path = new StringBuilder(1024);
            int size = path.Capacity;
            return QueryFullProcessImageNameW(process, 0, path, ref size) ? path.ToString() : "";
        }
        finally { CloseHandle(process); }
    }

    // The ID of the package app the process belongs to, "" for an ordinary program.
    static string AumidOf(uint pid)
    {
        IntPtr process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION_ID, false, pid);
        if (process == IntPtr.Zero) return "";
        try
        {
            uint length = 512;
            StringBuilder id = new StringBuilder((int)length);
            return GetApplicationUserModelId(process, ref length, id) == 0 ? id.ToString() : "";
        }
        catch { return ""; }
        finally { CloseHandle(process); }
    }

    static string PackageFullNameOf(uint pid)
    {
        IntPtr process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION_ID, false, pid);
        if (process == IntPtr.Zero) return "";
        try
        {
            uint length = 256;
            StringBuilder name = new StringBuilder((int)length);
            return GetPackageFullName(process, ref length, name) == 0 ? name.ToString() : "";
        }
        catch { return ""; }
        finally { CloseHandle(process); }
    }

    static string PackageFolder(string fullName)
    {
        if (fullName.Length == 0) return "";
        try
        {
            uint length = 520;
            StringBuilder path = new StringBuilder((int)length);
            return GetPackagePathByFullName(fullName, ref length, path) == 0 ? path.ToString() : "";
        }
        catch { return ""; }
    }

    // The process of the CoreWindow inside a frame host's window, 0 while there is none.
    uint CoreWindowPid(IntPtr frame)
    {
        uint found = 0;
        EnumChildWindows(frame, delegate(IntPtr child, IntPtr l)
        {
            if (ClassOf(child) != "Windows.UI.Core.CoreWindow") return true;
            uint pid;
            GetWindowThreadProcessId(child, out pid);
            if (pid != 0) { found = pid; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    void Identify(Cell c)
    {
        c.IdTries++;
        uint pid = c.Pid;
        bool host = string.Equals(c.Exe, "ApplicationFrameHost.exe", StringComparison.OrdinalIgnoreCase);
        if (host)
        {
            uint real = CoreWindowPid(c.Src);
            if (real != 0 && real != pid) pid = real;
            else if (c.IdTries <= IdTriesMost) return;      // the CoreWindow comes a moment after its frame: ask again at the next scan
        }
        string path = FullPathOf(pid);
        string aumid = AumidOf(pid);
        c.AppPid = pid; c.ExePath = path;
        c.App = aumid.Length > 0 ? "aumid:" + aumid : path;
        c.Name = NameOfProgram(c.App, path, pid);
        c.IdSettled = true;
    }

    string NameOfProgram(string app, string path, uint pid)
    {
        if (app.Length == 0) return "";
        string name;
        if (programNames.TryGetValue(app, out name)) return name;
        name = "";
        try
        {
            if (app.StartsWith("aumid:", StringComparison.OrdinalIgnoreCase)) name = PackageDisplayName(app.Substring(6), pid);
            if (name.Length == 0 && path.Length > 0)
            {
                FileVersionInfo info = FileVersionInfo.GetVersionInfo(path);
                name = (info.FileDescription ?? "").Trim();
                if (name.Length == 0) name = (info.ProductName ?? "").Trim();
                if (name.Length == 0) name = Path.GetFileNameWithoutExtension(path);
            }
        }
        catch { }
        if (name.Length > 100) name = name.Substring(0, 100);
        programNames[app] = name;
        return name;
    }

    // A package's own name for the app: its manifest's DisplayName, which is often "ms-resource:Name", read through the resource loader.
    string PackageDisplayName(string aumid, uint pid)
    {
        string fullName = PackageFullNameOf(pid);
        string folder = PackageFolder(fullName);
        if (folder.Length == 0) return "";
        string manifest = Path.Combine(folder, "AppxManifest.xml");
        if (!File.Exists(manifest)) return "";
        System.Xml.XmlDocument xml = new System.Xml.XmlDocument();
        xml.XmlResolver = null;
        xml.Load(manifest);
        string appId = aumid.IndexOf('!') >= 0 ? aumid.Substring(aumid.IndexOf('!') + 1) : "";
        string display = "", packageName = fullName.Split('_')[0];
        foreach (System.Xml.XmlNode node in xml.GetElementsByTagName("Application"))
        {
            System.Xml.XmlAttribute id = node.Attributes["Id"];
            if (appId.Length > 0 && (id == null || id.Value != appId)) continue;
            foreach (System.Xml.XmlNode child in node.ChildNodes)
                if (child.LocalName == "VisualElements" && child.Attributes["DisplayName"] != null) display = child.Attributes["DisplayName"].Value;
            break;
        }
        if (display.Length == 0)
            foreach (System.Xml.XmlNode node in xml.GetElementsByTagName("DisplayName"))
                if (node.ParentNode != null && node.ParentNode.LocalName == "Properties") display = node.InnerText;
        return ResolveResource(fullName, packageName, display);
    }

    static string ResolveResource(string fullName, string packageName, string text)
    {
        if (!text.StartsWith("ms-resource:", StringComparison.OrdinalIgnoreCase)) return text.Trim();
        string key = text.Substring(12);
        string[] tries = key.StartsWith("//") ? new string[] { "ms-resource:" + key }
            : new string[] { "ms-resource:" + key, "ms-resource://" + packageName + "/resources/" + key.TrimStart('/'), "ms-resource://" + packageName + "/" + key.TrimStart('/') };
        foreach (string candidate in tries)
        {
            StringBuilder output = new StringBuilder(256);
            try { if (SHLoadIndirectString("@{" + fullName + "? " + candidate + "}", output, 256, IntPtr.Zero) == 0 && output.Length > 0 && !output.ToString().StartsWith("ms-resource:")) return output.ToString().Trim(); }
            catch { }
        }
        return "";
    }

    // ================================================================ The icon of a window's program
    // Packaged app: the package's own logo. Else the program file's icon resource at the size wanted. Else
    // the window's own icon (the class icon or what it answers WM_GETICON with).
    void IconOf(Link link, long n, Dictionary<string, object> r)
    {
        Cell c = CellOf(Str(r, "id"));
        if (c == null) { Answer(link, n, false, "no window has that id"); return; }
        int side = (int)Math.Max(16, Math.Min(256, Num(r, "size", 64)));
        IntPtr window = c.Src; string path = c.ExePath; uint pid = c.AppPid != 0 ? c.AppPid : c.Pid;
        ThreadPool.QueueUserWorkItem(delegate
        {
            try
            {
                string b64 = null;
                string folder = PackageFolder(PackageFullNameOf(pid));
                using (Bitmap logo = folder.Length > 0 ? PackageLogo(folder, side) : null) { if (logo != null) b64 = PngBase64(logo, side); }
                if (b64 == null && path.Length > 0) b64 = IconFromFile(path, side);
                if (b64 == null) b64 = IconFromWindow(window, side);
                if (b64 == null) { Answer(link, n, false, "the program has no icon"); return; }
                StringBuilder sb = new StringBuilder("{\"t\":\"answer\",\"re\":" + L(n) + ",\"ok\":true,\"icon\":");
                Js(sb, b64);
                link.Send(sb.Append('}').ToString());
            }
            catch (Exception ex) { Answer(link, n, false, ex.Message); }
        });
    }

    // The logo files of the package's app in the manifest, the one nearest the size wanted at or above it.
    static Bitmap PackageLogo(string folder, int side)
    {
        string manifest = Path.Combine(folder, "AppxManifest.xml");
        if (!File.Exists(manifest)) return null;
        System.Xml.XmlDocument xml = new System.Xml.XmlDocument();
        xml.XmlResolver = null;
        xml.Load(manifest);
        List<string> logos = new List<string>();
        foreach (System.Xml.XmlNode node in xml.GetElementsByTagName("*"))
        {
            if (node.LocalName != "VisualElements" || node.Attributes == null) continue;
            foreach (string key in new string[] { "Square44x44Logo", "Square150x150Logo", "Logo" })
                if (node.Attributes[key] != null) logos.Add(node.Attributes[key].Value);
            break;
        }
        if (logos.Count == 0)
            foreach (System.Xml.XmlNode node in xml.GetElementsByTagName("Logo"))
                if (node.ParentNode != null && node.ParentNode.LocalName == "Properties") logos.Add(node.InnerText);
        foreach (string logo in logos)
        {
            string relative = logo.Replace('/', '\\');
            if (relative.Contains("..") || Path.IsPathRooted(relative)) continue;
            string full = Path.Combine(folder, relative);
            string dir = Path.GetDirectoryName(full), stem = Path.GetFileNameWithoutExtension(full);
            if (!Directory.Exists(dir)) continue;
            Bitmap best = null; int bestScore = int.MaxValue;
            foreach (string file in Directory.GetFiles(dir, stem + "*.png"))
            {
                string name = Path.GetFileName(file);
                string rest = name.Substring(stem.Length);
                if (rest.Length > 0 && rest[0] != '.' && rest[0] != '_') continue;
                try
                {
                    Bitmap candidate;
                    using (Bitmap raw = new Bitmap(file)) candidate = new Bitmap(raw);
                    int w = candidate.Width;
                    // nearest at or above the wanted size; unplated (no coloured square behind it) wins a tie
                    int score = (w >= side ? w - side : (side - w) * 4 + 1000) * 2 + (name.IndexOf("unplated", StringComparison.OrdinalIgnoreCase) >= 0 ? 0 : 1);
                    if (score < bestScore) { if (best != null) best.Dispose(); best = candidate; bestScore = score; }
                    else candidate.Dispose();
                }
                catch { }
            }
            if (best != null) return best;
        }
        return null;
    }

    static string IconFromFile(string path, int side)
    {
        IntPtr[] icons = new IntPtr[1]; int[] ids = new int[1];
        uint got;
        try { got = PrivateExtractIcons(path, 0, side, side, icons, ids, 1, 0); } catch { return null; }
        if (got == 0 || got == 0xFFFFFFFF || icons[0] == IntPtr.Zero) return null;
        try { return PngOfIcon(icons[0], side); }
        finally { DestroyIcon(icons[0]); }
    }

    static string IconFromWindow(IntPtr window, int side)
    {
        IntPtr icon;
        // ICON_BIG, then the class's, then ICON_SMALL2
        if (SendMessageTimeout(window, 0x7F, new IntPtr(1), IntPtr.Zero, 2, 150, out icon) == IntPtr.Zero) icon = IntPtr.Zero;
        if (icon == IntPtr.Zero) icon = GetClassLongPtr(window, -14);
        if (icon == IntPtr.Zero && SendMessageTimeout(window, 0x7F, new IntPtr(2), IntPtr.Zero, 2, 150, out icon) == IntPtr.Zero) icon = IntPtr.Zero;
        return icon == IntPtr.Zero ? null : PngOfIcon(icon, side);
    }

    // The icon is copied, so the handle stays whoever's it was.
    static string PngOfIcon(IntPtr handle, int side)
    {
        using (Icon icon = Icon.FromHandle(handle))
        using (Bitmap bitmap = icon.ToBitmap())
            return PngBase64(bitmap, side);
    }

    // The picture on a transparent square of the wanted side, kept in proportion.
    static string PngBase64(Bitmap source, int side)
    {
        using (Bitmap square = new Bitmap(side, side, PixelFormat.Format32bppArgb))
        using (Graphics g = Graphics.FromImage(square))
        using (MemoryStream png = new MemoryStream())
        {
            g.Clear(Color.Transparent);
            g.InterpolationMode = System.Drawing.Drawing2D.InterpolationMode.HighQualityBicubic;
            g.PixelOffsetMode = System.Drawing.Drawing2D.PixelOffsetMode.HighQuality;
            double k = Math.Min((double)side / source.Width, (double)side / source.Height);
            int w = Math.Max(1, (int)Math.Round(source.Width * k)), h = Math.Max(1, (int)Math.Round(source.Height * k));
            g.DrawImage(source, (side - w) / 2, (side - h) / 2, w, h);
            square.Save(png, ImageFormat.Png);
            return Convert.ToBase64String(png.ToArray());
        }
    }
}

}
