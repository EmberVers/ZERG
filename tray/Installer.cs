using System;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using System.Windows.Forms;

internal static class Installer
{
    private const string Begin = "# BEGIN ZERG (tray)";
    private const string End = "# END ZERG (tray)";
    private static readonly Encoding Utf8 = new UTF8Encoding(false, true);

    internal static string TrayPath(string root, string version, string digest)
    {
        return Path.Combine(root, "versions", version + "-" + digest.Substring(0, 16), "ZERG-Tray.exe");
    }

    internal static string Hash(Stream s)
    {
        s.Position = 0;
        using (var sha = SHA256.Create())
            return BitConverter.ToString(sha.ComputeHash(s)).Replace("-", "").ToLowerInvariant();
    }

    internal static void WriteNew(string path, Action<Stream> writeAndVerify)
    {
        string temp = path + "." + Guid.NewGuid().ToString("N") + ".part";
        var stream = File.Open(temp, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None);
        try
        {
            using (stream)
                writeAndVerify(stream);
            File.Move(temp, path);
        }
        catch
        {
            if (File.Exists(temp))
                Microsoft.VisualBasic.FileIO.FileSystem.DeleteFile(temp,
                    Microsoft.VisualBasic.FileIO.UIOption.OnlyErrorDialogs,
                    Microsoft.VisualBasic.FileIO.RecycleOption.SendToRecycleBin);
            throw;
        }
    }

    private static void VerifyStage(Stream source, Stream target)
    {
        if (source.Length != target.Length || Hash(source) != Hash(target))
            throw new IOException("本机安装文件校验失败。");
    }

    internal static void Stage(Stream source, string path)
    {
        if (!File.Exists(path))
            WriteNew(path, target =>
            {
                source.CopyTo(target);
                VerifyStage(source, target);
            });
        using (var check = File.OpenRead(path))
            VerifyStage(source, check);
    }

    internal static string Apply(string root, string home, string attach, bool upgrade)
    {
        if (!Path.IsPathRooted(home) || !Path.IsPathRooted(root)) throw new IOException("请指定有效的 Codex 目录。");
        string marker = Path.Combine(root, "development.txt");
        string config = Path.Combine(home, "config.toml");
        string self = Assembly.GetExecutingAssembly().Location;
        if (attach != null && !File.Exists(attach)) throw new IOException("未找到开发版发布程序。");
        if (upgrade && !File.Exists(config)) throw new InvalidDataException("原有 Codex 配置已移动。");
        string tray;
        using (var app = File.OpenRead(self))
        {
            tray = TrayPath(root, Program.Version, Hash(app));
            Directory.CreateDirectory(Path.GetDirectoryName(tray));
            app.Position = 0;
            Stage(app, tray);
        }
        string binary = Path.Combine(Path.GetDirectoryName(tray), "zerg.exe");
        using (var input = Assembly.GetExecutingAssembly().GetManifestResourceStream("zerg.exe"))
            Stage(input, binary);
        foreach (string reference in new[] { "sidebar-repeat.md", "sidebar-ack.js" })
            using (var input = Assembly.GetExecutingAssembly().GetManifestResourceStream(reference))
                Stage(input, Path.Combine(Path.GetDirectoryName(tray), reference));
        string dev = attach ?? (File.Exists(marker) ? File.ReadAllText(marker, Utf8) : null);
        if (dev == null)
            Register(config, binary, upgrade);
        else
        {
            // A developer checkout owns both the hook binary and its rollback history.
            if (Path.GetFileName(dev) != "release.py" || dev.Contains("\"") || !File.Exists(dev))
                throw new IOException("开发版发布路径无效。");
            if (attach == null)
            {
                var info = new ProcessStartInfo("python.exe", "-B \"" + dev + "\" install \"" + binary + "\"") {
                    WorkingDirectory = Path.GetDirectoryName(dev), UseShellExecute = false, CreateNoWindow = true };
                using (var p = Process.Start(info))
                    if (!p.WaitForExit(120000) || p.ExitCode != 0) throw new IOException("开发版更新失败。");
            }
            else File.WriteAllText(marker, Path.GetFullPath(attach), Utf8);
        }
        return tray;
    }

    // Edit our own block only. Refuse unrelated ZERG registrations.
    internal static void Register(string config, string binary, bool upgrade)
    {
        string home = Path.GetDirectoryName(config);
        Directory.CreateDirectory(home);
        bool exists = File.Exists(config);
        if (exists && (File.GetAttributes(config) & FileAttributes.ReparsePoint) != 0)
            throw new InvalidDataException("配置文件为链接，请在实际的 Codex 目录安装。");
        string before = exists ? Utf8.GetString(File.ReadAllBytes(config)) : "";
        string nl = before.Contains("\r\n") ? "\r\n" : "\n";
        string block = string.Join(nl, new[] { Begin, "[mcp_servers.zerg]",
            "command = \"" + binary.Replace('\\','/') + "\"", "args = [\"mcp\"]",
            "omit_tools_from = [\"deferred\"]", "env.ZERG_JOIN_MS = \"35000\"",
            "env.SWARM_ALLOW_EXEC = \"1\"", "env.SWARM_ALLOW_RUN = \"1\"",
            "env.SWARM_ALLOW_WRITE = \"1\"", "env.SWARM_WRITE_ROOT = \"@project\"", End });
        string after;
        int pos = before.IndexOf(Begin, StringComparison.Ordinal);
        int end = before.IndexOf(End, StringComparison.Ordinal);
        if (pos == -1 && end == -1)
        {
            if (upgrade || Regex.IsMatch(before, @"(?im)^\s*\[?\s*[""']?mcp_servers[""']?\s*\.\s*[""']?zerg\b"))
                throw new InvalidDataException("发现已有的 ZERG 配置或安装标记缺失，已保留原设置。");
            after = before + (before.Length > 0 && !before.EndsWith("\n") ? nl : "") + block + nl;
        }
        else
        {
            if (pos < 0 || end <= pos || pos != before.LastIndexOf(Begin, StringComparison.Ordinal)
                || end != before.LastIndexOf(End, StringComparison.Ordinal)) throw new InvalidDataException("ZERG 配置段不完整。");
            string prior = before.Substring(pos, end + End.Length - pos);
            var cmd = new Regex("(?m)^command = \"([^\"\\r\\n]+)\"(?=\\r?$)");
            if (cmd.Matches(prior).Count != 1 || !prior.Contains("[mcp_servers.zerg]"))
                throw new InvalidDataException("ZERG 路径被手动修改，已保留原设置。");
            string oldPath = cmd.Match(prior).Groups[1].Value;
            Version installed;
            string parent = Path.GetFileName(Path.GetDirectoryName(oldPath));
            if (Version.TryParse(parent.Split('-')[0], out installed) && installed > new Version(Program.Version))
                throw new IOException("已安装更高版本。");
            after = before.Substring(0, pos) + cmd.Replace(prior, m => "command = \"" + binary.Replace('\\','/') + "\"")
                    + before.Substring(end + End.Length);
        }
        if (before == after) return;
        string unique = config + ".zerg-" + Guid.NewGuid().ToString("N");
        File.WriteAllText(unique + ".new", after, Utf8);
        if (exists)
        {
            if (Utf8.GetString(File.ReadAllBytes(config)) != before) throw new IOException("配置已变更，请重试。");
            File.Replace(unique + ".new", config, unique + ".bak");
        }
        else File.Move(unique + ".new", config);
    }

    internal static void Shortcut(string exe, string folder)
    {
        var shellType = Type.GetTypeFromProgID("WScript.Shell");
        if (shellType == null) return;
        dynamic shell = Activator.CreateInstance(shellType);
        dynamic shortcut = shell.CreateShortcut(Path.Combine(
            folder, "ZERG.lnk"));
        shortcut.TargetPath = exe;
        shortcut.Arguments = "--tray";
        shortcut.WorkingDirectory = Path.GetDirectoryName(exe);
        shortcut.Save();
    }
}
