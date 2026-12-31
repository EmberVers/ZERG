using System;
using System.Drawing;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text;

internal static class TrayTest
{
    private const string Setup = "ZERG-Setup.exe";

    private static void Require(bool valid)
    {
        if (!valid) throw new Exception("Tray test assertion failed.");
    }

    private static void Reject(Action action)
    {
        try { action(); }
        catch (Exception) { return; }
        throw new Exception("Unexpected success.");
    }

    private sealed class InterruptedStream : MemoryStream
    {
        internal readonly IOException Failure = new IOException("Interrupted copy");

        internal InterruptedStream(byte[] data) : base(data) { }

        public override int Read(byte[] buffer, int offset, int count)
        {
            if (Position != 0) throw Failure;
            return base.Read(buffer, offset, Math.Min(1, count));
        }
    }

    private static void StageRecovery(string dir)
    {
        var path = Path.Combine(dir, "stage.bin");
        var data = new byte[] { 1, 2 };
        var source = new InterruptedStream(data);
        try { Installer.Stage(source, path); throw new Exception("Expected interrupted copy."); }
        catch (IOException e) { Require(e == source.Failure); }
        Require(!Directory.EnumerateFileSystemEntries(dir).Any());
        Installer.Stage(new MemoryStream(data), path);
        Require(File.ReadAllBytes(path).SequenceEqual(data));
        Reject(() => Installer.Stage(new MemoryStream(new byte[] { 1, 3 }), path));
        Require(File.ReadAllBytes(path).SequenceEqual(data));
    }

    [STAThread]
    private static int Main(string[] args)
    {
        try { Run(args); return 0; }
        catch (Exception e) {
            Console.Error.WriteLine(e.GetType().Name + " " + e.Message);
            Console.Error.WriteLine(e.StackTrace);
            return 1;
        }
    }
    private static void CheckMenu()
    {
        using (var resource = typeof(TrayTest).Assembly.GetManifestResourceStream("ZERG.ico"))
        using (var brand = new Icon(resource, 32, 32))
        {
            foreach (int size in new[] { 16, 20, 24, 32, 48 })
                using (var icon = new Icon(brand, size, size))
                    Require(icon.Width == size && icon.Height == size);

            using (var menu = new TrayMenu(brand, Program.Version, true))
            {
                menu.CreateControl();
                menu.PerformLayout();
                Require(menu.LoginItem.Checked && !menu.Items[0].Enabled);
                var bounds = menu.ExitItem.Bounds;
                menu.LoginItem.Checked = false;
                menu.CheckItem.Enabled = false;
                menu.CheckItem.Text = "正在检查更新…";
                menu.PerformLayout();
                Require(!menu.LoginItem.Checked && menu.ExitItem.Bounds == bounds);
                Require(menu.ClientRectangle.Contains(bounds) && bounds.Height > 0);
                menu.LoginItem.Select();
                using (var frame = new Bitmap(menu.Width, menu.Height))
                {
                    menu.DrawToBitmap(frame, menu.ClientRectangle);
                    int y = menu.LoginItem.Bounds.Top + 2;
                    Require(frame.GetPixel(0, y).R > menu.BackColor.R);
                    Require(frame.GetPixel(0, y) == frame.GetPixel(frame.Width - 1, y));
                    Require(frame.GetPixel(0, menu.CheckItem.Bounds.Top + 2).R == menu.BackColor.R);
                }
                Point offset;
                using (var shadow = TrayMenu.MenuShadow.Render(menu, out offset))
                {
                    int x = shadow.Width / 2;
                    int below = menu.Height - offset.Y + 1;
                    Require(shadow.GetPixel(x, below).A > 0);
                    Require(shadow.GetPixel(x, below).A > shadow.GetPixel(x, shadow.Height - 1).A);
                }
            }
        }
    }

    private static void Run(string[] args)
    {
        string output = AppDomain.CurrentDomain.BaseDirectory;
        CheckBuild(output);
        CheckMenu();
        var dir = Path.Combine(output, "tray test " + Guid.NewGuid().ToString("N"));
        StageRecovery(Directory.CreateDirectory(dir).FullName);
        var home = Path.Combine(dir, "Codex 中文");
        var file = Path.Combine(home, "config.toml");
        Directory.CreateDirectory(home);
        string original = "# unchanged\r\n[other]\r\nkeep = true\r\n";
        File.WriteAllText(file, original, new UTF8Encoding(false));
        string installed = Installer.Apply(dir, home, null, false);
        Require(File.Exists(installed));
        string config = File.ReadAllText(file);
        Require(config.StartsWith(original) && config.Contains("[mcp_servers.zerg]"));
        var exe = Path.Combine(Path.GetDirectoryName(installed), "zerg.exe");
        Require(File.Exists(exe) && config.Contains(exe.Replace('\\','/')));
        CheckReferences(installed);
        using (File.OpenRead(Path.Combine(Path.GetDirectoryName(installed), "sidebar-repeat.md")))
        using (File.OpenRead(Path.Combine(Path.GetDirectoryName(installed), "sidebar-ack.js")))
            Require(Installer.Apply(dir, home, null, true) == installed && config == File.ReadAllText(file));
        CheckReferences(installed);
        string oldPath = Path.Combine(dir, "0.0.1-old", "zerg.exe").Replace('\\','/');
        File.WriteAllText(file, config.Replace(exe.Replace('\\','/'), oldPath));
        Installer.Apply(dir, home, null, true);
        Require(File.ReadAllText(file) == config);
        var devRoot = Path.Combine(dir, "dev");
        var attach = Path.Combine(dir, "release.py");
        File.WriteAllText(attach, "# offline fixture");
        var devTray = Installer.Apply(devRoot, home, attach, false);
        CheckReferences(devTray);
        const string reference = "sidebar-repeat.md";
        var path = Path.Combine(Path.GetDirectoryName(installed), reference);
        var expected = File.ReadAllBytes(path);
        var devPath = Path.Combine(Path.GetDirectoryName(devTray), reference);
        Require(File.ReadAllBytes(devPath).SequenceEqual(expected));
        var conflict = (byte[])expected.Clone();
        conflict[0] ^= 1;
        File.WriteAllBytes(devPath, conflict);
        try { Installer.Apply(devRoot, home, attach, false); throw new Exception("Expected reference conflict."); }
        catch (IOException) { Require(File.ReadAllBytes(devPath).SequenceEqual(conflict)); }
        Require(File.ReadAllBytes(path).SequenceEqual(expected));
        var other = Path.Combine(home, "other.toml");
        string existing = "[mcp_servers.zerg]\ncommand='existing'\n";
        File.WriteAllText(other, existing);
        Reject(() => Installer.Register(other, exe, false));
        Require(File.ReadAllText(other) == existing);
        var download = Directory.CreateDirectory(Path.Combine(dir, "download")).FullName;
        CheckReleases(download);
        Console.WriteLine("PASS fresh install, upgrade, config preservation, release versions, assets and digest");
        Console.WriteLine(file);
        if (args.Length == 1 && args[0] == "--online") Online(download);
    }

    private static void CheckReferences(string tray)
    {
        foreach (string name in new[] { "sidebar-repeat.md", "sidebar-ack.js" })
            using (var resource = typeof(TrayTest).Assembly.GetManifestResourceStream(name))
            using (var staged = File.OpenRead(Path.Combine(Path.GetDirectoryName(tray), name)))
                Require(staged.Length > 0 && Installer.Hash(resource) == Installer.Hash(staged));
    }

    private static void CheckBuild(string output)
    {
        byte[] bytes = File.ReadAllBytes(Path.Combine(output, "ZERG-Update.json"));
        var release = Releases.Parse(Releases.DecodeManifest(bytes), "0.0.0");
        Require(release != null && release.tag_name == "v" + Program.Version);
        using (var file = File.OpenRead(Path.Combine(output, Setup)))
            Releases.Verify(file, release.assets.Single());
        Console.WriteLine("PASS local manifest " + release.tag_name + ", setup size and SHA-256");
    }

    private static void CheckReleases(string download)
    {
        Require(Releases.Latest == "https://github.com/EmberVers/ZERG/releases/latest/download/ZERG-Update.json");
        Require(Releases.Trusted(new Uri(Releases.Latest)));
        Require(Releases.Trusted(new Uri("https://release-assets.githubusercontent.com/example?x=1")));
        Require(!Releases.Trusted(new Uri("http://github.com/")));
        Require(!Releases.Trusted(new Uri("https://github.com:8443/")));
        Require(!Releases.Trusted(new Uri("https://user@github.com/")));
        Require(!Releases.Trusted(new Uri("https://github.com.example.org/")));
        Reject(() => Releases.DecodeManifest(new byte[0]));
        Reject(() => Releases.DecodeManifest(new byte[65537]));
        Reject(() => Releases.DecodeManifest(new byte[] { 0xff }));

        const string digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        const string entry = "{\"name\":\"ZERG-Setup.exe\",\"size\":3,\"digest\":\"" + digest + "\"}";
        const string header = "{\"tag_name\":\"v2.1.3\",\"prerelease\":false,\"draft\":false";
        string release = header + ",\"assets\":[" + entry + "]}";
        var newer = Releases.Parse(release.Replace("\"name\":", "\"url\":\"https://example.org/other.exe\",\"name\":"), "2.1.2");
        Require(newer.tag_name == "v2.1.3");
        Require(Releases.SetupUrl(newer) == "https://github.com/EmberVers/ZERG/releases/download/v2.1.3/ZERG-Setup.exe");
        Require(Releases.Parse(release,"2.1.3") == null);
        Reject(() => Releases.Parse(release, "2.1.4"));
        Reject(() => Releases.Parse(release.Replace("prerelease\":false","prerelease\":true"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace("draft\":false","draft\":true"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(",\"draft\":false", ""), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(",\"prerelease\":false", ""), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace("v2.1.3","v2.1.3 extra"),"2.1.2"));
        Reject(() => Releases.Parse("<html>Not found</html>", "2.1.2"));
        Reject(() => Releases.Parse(header + "}", "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(entry, "null"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(entry, entry + "," + entry), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(entry, entry + ",{}"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(Setup, "other.exe"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(":3,", ":0,"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(":3,", ":268435457,"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace(digest, "sha256:bad"), "2.1.3"));
        Reject(() => Releases.Parse(release.Replace("ba78", "BA78"), "2.1.2"));
        var asset = newer.assets.Single();
        Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("abc")),asset);
        Reject(() => Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("abd")),asset));
        Reject(() => Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("ab")),asset));
        newer.assets = null;
        Reject(() => Releases.Download(newer, download).Dispose());
        newer.assets = new[] { asset, asset };
        Reject(() => Releases.Download(newer, download).Dispose());
        newer.assets = new[] { asset };
        asset.size = 0;
        Reject(() => Releases.Download(newer, download).Dispose());
        asset.size = 3;
        asset.digest = "sha256:bad";
        Reject(() => Releases.Download(newer, download).Dispose());
        Require(!Directory.EnumerateFileSystemEntries(download).Any());
    }

    private static void Online(string directory)
    {
        var release = Releases.Parse(Releases.FetchLatest(), "0.0.0");
        var asset = release.assets.Single(a => a != null && a.name == Setup);
        string path = Installer.TrayPath(directory, release.tag_name.Substring(1), asset.digest.Substring(7));
        using (var file = Releases.Download(release, directory))
        {
            Require(file.Name == path && file.CanRead && !file.CanWrite);
            Require(asset.size > 0 && file.Length == asset.size);
            file.Position = 0;
            using (var sha = SHA256.Create())
                Require("sha256:" + BitConverter.ToString(sha.ComputeHash(file)).Replace("-", "").ToLowerInvariant() == asset.digest);
            try
            {
                File.Open(path, FileMode.Open, FileAccess.Write, FileShare.ReadWrite).Dispose();
                throw new Exception("Downloaded setup is not locked.");
            }
            catch (IOException e) { if (e.HResult != unchecked((int)0x80070020)) throw; }
        }
        using (var again = Releases.Download(release, directory)) Require(again.Name == path);
        string occupied = Path.Combine(directory, "occupied");
        string target = Installer.TrayPath(occupied, release.tag_name.Substring(1), asset.digest.Substring(7));
        Directory.CreateDirectory(Path.GetDirectoryName(target));
        File.WriteAllText(target, "keep");
        Reject(() => Releases.Download(release, occupied).Dispose());
        Require(File.ReadAllText(target) == "keep" && !Releases.Upgraded);
        Console.WriteLine("PASS public release " + release.tag_name + ", size, SHA-256, read lock and file preservation");
    }
}
