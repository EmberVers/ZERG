using System;
using System.IO;
using System.Linq;
using System.Text;
using System.Threading;

internal static class TrayTest
{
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
    private static void Run(string[] args)
    {
        var dir = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "tray test " + Guid.NewGuid().ToString("N"));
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
        Require(Installer.Apply(dir, home, null, true) == installed && config == File.ReadAllText(file));
        string oldPath = Path.Combine(dir, "0.0.1-old", "zerg.exe").Replace('\\','/');
        File.WriteAllText(file, config.Replace(exe.Replace('\\','/'), oldPath));
        Installer.Apply(dir, home, null, true);
        Require(File.ReadAllText(file) == config);
        var other = Path.Combine(home, "other.toml");
        File.WriteAllText(other, "[mcp_servers.zerg]\ncommand='existing'\n");
        Reject(() => Installer.Register(other, exe, false));
        Require(File.ReadAllText(other).Contains("existing"));
        string release = "{\"tag_name\":\"v2.1.3\",\"prerelease\":false,\"draft\":false}";
        Require(Releases.Parse(release,"2.1.2").tag_name == "v2.1.3");
        Require(Releases.Parse(release,"2.1.3") == null);
        Reject(() => Releases.Parse(release, "2.1.4"));
        Reject(() => Releases.Parse(release.Replace("false","true"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace("v2.1.3","v2.1.3 extra"),"2.1.2"));
        var asset = new Releases.Asset { size = 3, digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" };
        Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("abc")),asset);
        Reject(() => Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("abd")),asset));
        Reject(() => Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("ab")),asset));
        Console.WriteLine("PASS fresh install, upgrade, config preservation, release versions and digest");
        Console.WriteLine(file);
        if (args.Length == 1 && args[0] == "--online")
        {
            var result = Releases.Update(false);
            Console.WriteLine(result);
            Require(result.Contains("已是最新版"));
            using (Tray tray = new Tray(true))
            {
                tray.Check();
                var until = DateTime.UtcNow.AddSeconds(45);
                while(tray.Busy && DateTime.UtcNow<until) Thread.Sleep(50);
                Require(!tray.Busy && !Releases.Upgraded);
            }
            Console.WriteLine("PASS private release and menu action");
        }
    }
}
