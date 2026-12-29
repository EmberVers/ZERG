using System;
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
    private static void Run(string[] args)
    {
        var dir = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "tray test " + Guid.NewGuid().ToString("N"));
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
        Require(Installer.Apply(dir, home, null, true) == installed && config == File.ReadAllText(file));
        string oldPath = Path.Combine(dir, "0.0.1-old", "zerg.exe").Replace('\\','/');
        File.WriteAllText(file, config.Replace(exe.Replace('\\','/'), oldPath));
        Installer.Apply(dir, home, null, true);
        Require(File.ReadAllText(file) == config);
        var other = Path.Combine(home, "other.toml");
        string existing = "[mcp_servers.zerg]\ncommand='existing'\n";
        File.WriteAllText(other, existing);
        Reject(() => Installer.Register(other, exe, false));
        Require(File.ReadAllText(other) == existing);
        string release = "{\"tag_name\":\"v2.1.3\",\"prerelease\":false,\"draft\":false}";
        var newer = Releases.Parse(release,"2.1.2");
        Require(newer.tag_name == "v2.1.3");
        Require(Releases.Parse(release,"2.1.3") == null);
        Reject(() => Releases.Parse(release, "2.1.4"));
        Reject(() => Releases.Parse(release.Replace("prerelease\":false","prerelease\":true"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace("draft\":false","draft\":true"), "2.1.2"));
        Reject(() => Releases.Parse(release.Replace("v2.1.3","v2.1.3 extra"),"2.1.2"));
        var asset = new Releases.Asset { name = Setup, size = 3, digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" };
        Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("abc")),asset);
        Reject(() => Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("abd")),asset));
        Reject(() => Releases.Verify(new MemoryStream(Encoding.ASCII.GetBytes("ab")),asset));
        var download = Directory.CreateDirectory(Path.Combine(dir, "download")).FullName;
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
        Console.WriteLine("PASS fresh install, upgrade, config preservation, release versions, assets and digest");
        Console.WriteLine(file);
        if (args.Length == 1 && args[0] == "--online") Online(download);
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
