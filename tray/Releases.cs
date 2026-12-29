using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading.Tasks;
using System.Web.Script.Serialization;

internal static class Releases
{
    private const string Repo = "EmberVers/ZERG";
    private const string Setup = "ZERG-Setup.exe";

    internal sealed class Release
    {
        public string tag_name { get; set; }
        public bool? prerelease { get; set; }
        public bool? draft { get; set; }
        public Asset[] assets { get; set; }
    }

    internal sealed class Asset
    {
        public string name { get; set; }
        public long size { get; set; }
        public string digest { get; set; }
    }

    private sealed class UpdateError : Exception
    {
        internal UpdateError(string message) : base(message) { }
    }

    internal static bool Upgraded { get; private set; }

    public static string Update(bool install)
    {
        string current = Program.Version;
        string prefix = "当前版本 " + current + "，";
        try
        {
            string gh = FindGh();
            string json = Run(gh, "api --hostname github.com repos/" + Repo + "/releases/latest",
                30000, "查询失败，请检查 GitHub CLI 登录、仓库权限和网络");
            Release release = Parse(json, current);
            if (release == null) return prefix + "已是最新版";
            if (!install) return prefix + "发现新版本 " + release.tag_name;

            Asset asset = (release.assets ?? new Asset[0]).SingleOrDefault(a => a != null && a.name == Setup);
            if (asset == null || asset.size <= 0 || !Regex.IsMatch(asset.digest ?? "", @"\Asha256:[0-9a-f]{64}\z"))
                throw new UpdateError("安装包或 SHA-256 信息无效");
            string dir = CreateDownloadDirectory();
            Run(gh, "release download " + release.tag_name + " --repo github.com/" + Repo +
                " --pattern " + Setup + " -D \"" + dir + "\"", 180000, "下载安装包失败，请检查仓库权限和网络");
            string path = Path.Combine(dir, Setup);
            CheckDirectory(new DirectoryInfo(dir));
            if ((File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0)
                throw new UpdateError("拒绝运行链接文件");
            using (FileStream file = File.Open(path, FileMode.Open, FileAccess.Read, FileShare.Read))
            {
                Verify(file, asset);
                Run(path, "--upgrade", 300000, "安装程序升级失败", false);
            }
            Upgraded = true;
            return "已从 " + current + " 升级到 " + release.tag_name;
        }
        catch (UpdateError e) { return prefix + e.Message; }
        catch (Exception) { return prefix + "更新失败，请检查版本信息和本机文件权限"; }
    }

    internal static Release Parse(string json, string current)
    {
        Release release = new JavaScriptSerializer().Deserialize<Release>(json);
        Version version;
        string tag = release == null ? null : release.tag_name;
        if (string.IsNullOrEmpty(tag) || release.draft != false || release.prerelease != false ||
            !Version.TryParse(tag.Substring(1), out version) || version.Build < 0 ||
            version.Revision >= 0 || tag != "v" + version.ToString())
            throw new UpdateError("无效的正式版本");
        int order = version.CompareTo(new Version(current));
        if (order < 0) throw new UpdateError("拒绝降级到 " + tag);
        return order == 0 ? null : release;
    }

    internal static void Verify(Stream file, Asset asset)
    {
        if (asset.size <= 0 || file.Length != asset.size)
            throw new UpdateError("安装包大小不匹配");
        using (SHA256 sha = SHA256.Create())
        {
            string hex = BitConverter.ToString(sha.ComputeHash(file)).Replace("-", "").ToLowerInvariant();
            if (asset.digest != "sha256:" + hex) throw new UpdateError("安装包 SHA-256 不匹配");
        }
    }

    private static string CreateDownloadDirectory()
    {
        string root = Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
        if (string.IsNullOrEmpty(root) || new DriveInfo(root).DriveType != DriveType.Fixed)
            throw new UpdateError("本机下载目录不可用");
        string dir = Path.Combine(root, "ZERG", "Downloads", Guid.NewGuid().ToString("N"));
        CheckDirectory(Directory.CreateDirectory(dir));
        return dir;
    }

    private static void CheckDirectory(DirectoryInfo dir)
    {
        for (DirectoryInfo d = dir; d != null; d = d.Parent)
            if ((d.Attributes & FileAttributes.ReparsePoint) != 0)
                throw new UpdateError("拒绝使用链接目录");
    }

    private static string FindGh()
    {
        foreach (var folder in new[] { Environment.SpecialFolder.ProgramFiles, Environment.SpecialFolder.ProgramFilesX86 })
        {
            string root = Environment.GetFolderPath(folder);
            if (string.IsNullOrEmpty(root)) continue;
            string path = Path.Combine(root, "GitHub CLI", "gh.exe");
            if (File.Exists(path)) return path;
        }
        throw new UpdateError("未找到 GitHub CLI，请安装到 Program Files");
    }

    private static string Run(string exe, string args, int timeout, string error, bool gh = true)
    {
        var info = new ProcessStartInfo(exe, args)
        {
            UseShellExecute = false, CreateNoWindow = true, WorkingDirectory = Path.GetDirectoryName(exe),
            RedirectStandardOutput = gh, RedirectStandardError = gh
        };
        if (gh)
        {
            info.StandardOutputEncoding = Encoding.UTF8;
            info.EnvironmentVariables["GH_PROMPT_DISABLED"] = "1";
        }
        using (Process process = Process.Start(info))
        {
            Task<string> output = gh ? process.StandardOutput.ReadToEndAsync() : null;
            Task<string> errors = gh ? process.StandardError.ReadToEndAsync() : null;
            if (!process.WaitForExit(timeout))
            {
                try { process.Kill(); } catch (InvalidOperationException) { }
                throw new UpdateError(gh ? "GitHub CLI 操作超时" : "安装程序超时");
            }
            if (process.ExitCode != 0) throw new UpdateError(error);
            if (!gh) return "";
            if (!Task.WaitAll(new Task[] { output, errors }, 5000))
                throw new UpdateError("读取进程输出超时");
            return output.Result;
        }
    }
}
