using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net;
using System.Text;
using System.Text.RegularExpressions;
using System.Web.Script.Serialization;

internal static class Releases
{
    private const string Repo = "EmberVers/ZERG";
    private const string Setup = "ZERG-Setup.exe";
    private const long MaxSetup = 256 * 1024 * 1024;
    private const string InvalidPackage = "安装包缺失或校验失败，请稍后重试";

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
            Release release = Parse(FetchLatest(), current);
            if (release == null) return prefix + "已是最新版";
            if (!install) return prefix + "发现新版本 " + release.tag_name;

            using (FileStream file = Download(release, Program.Root))
                Upgrade(file.Name);
            Upgraded = true;
            return "已从 " + current + " 升级到 " + release.tag_name;
        }
        catch (UpdateError e) { return prefix + e.Message; }
        catch (IOException) { return prefix + "更新中断，请检查网络和磁盘空间后重试"; }
        catch (Exception) { return prefix + "更新失败，请检查版本信息和本机文件权限"; }
    }

    internal static Release Parse(string json, string current)
    {
        Release release = new JavaScriptSerializer().Deserialize<Release>(json);
        int order = StableVersion(release).CompareTo(new Version(current));
        if (order < 0) throw new UpdateError("拒绝降级到 " + release.tag_name);
        return order == 0 ? null : release;
    }

    private static Version StableVersion(Release release)
    {
        Version version;
        string tag = release == null ? null : release.tag_name;
        if (string.IsNullOrEmpty(tag) || release.draft != false || release.prerelease != false ||
            !Version.TryParse(tag.Substring(1), out version) || version.Build < 0 ||
            version.Revision >= 0 || tag != "v" + version.ToString())
            throw new UpdateError("正式版本信息无效，请稍后重试");
        return version;
    }

    internal static string FetchLatest()
    {
        using (var json = new MemoryStream())
        {
            Fetch("https://api.github.com/repos/" + Repo + "/releases/latest", json, null);
            return Encoding.UTF8.GetString(json.GetBuffer(), 0, (int)json.Length);
        }
    }

    internal static FileStream Download(Release release, string root)
    {
        string tag = "v" + StableVersion(release);
        var matches = (release.assets ?? new Asset[0]).Where(a => a != null && a.name == Setup).Take(2).ToArray();
        if (matches.Length != 1) throw new UpdateError(InvalidPackage);
        Asset asset = matches[0];
        if (asset.size <= 0 || asset.size > MaxSetup || !Regex.IsMatch(asset.digest ?? "", @"\Asha256:[0-9a-f]{64}\z"))
            throw new UpdateError(InvalidPackage);

        // The installer and tray are the same executable. A completed download is
        // already in its final version folder; activation is still up to --upgrade.
        string path = Installer.TrayPath(root, tag.Substring(1), asset.digest.Substring(7));
        var directory = new DirectoryInfo(Path.GetDirectoryName(path));
        CheckDirectory(directory);
        if (!File.Exists(path))
        {
            directory.Create();
            string temp = path + "." + Guid.NewGuid().ToString("N") + ".part";
            var stream = File.Open(temp, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None);
            try
            {
                using (stream)
                {
                    Fetch("https://github.com/" + Repo + "/releases/download/" + tag + "/" + Setup, stream, asset.size);
                    Verify(stream, asset);
                }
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

        FileStream file = File.Open(path, FileMode.Open, FileAccess.Read, FileShare.Read);
        try
        {
            CheckDirectory(new DirectoryInfo(directory.FullName));
            if ((File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0)
                throw new UpdateError("拒绝运行链接文件");
            Verify(file, asset);
            file.Position = 0;
            return file;
        }
        catch
        {
            file.Dispose();
            throw;
        }
    }

    internal static void Verify(Stream file, Asset asset)
    {
        if (asset.size <= 0 || asset.size > MaxSetup || file.Length != asset.size)
            throw new UpdateError(InvalidPackage);
        if ("sha256:" + Installer.Hash(file) != asset.digest) throw new UpdateError(InvalidPackage);
    }

    private static void CheckDirectory(DirectoryInfo dir)
    {
        for (DirectoryInfo d = dir; d != null; d = d.Parent)
            if (d.Exists && (d.Attributes & FileAttributes.ReparsePoint) != 0)
                throw new UpdateError("拒绝使用链接目录");
    }

    private static void Fetch(string url, Stream output, long? size)
    {
        ServicePointManager.SecurityProtocol = SecurityProtocolType.Tls12;
        var uri = new Uri(url);
        var timer = Stopwatch.StartNew();
        long limit = size ?? 2 * 1024 * 1024;
        for (int hop = 0; hop <= 5; hop++)
        {
            if (uri.Scheme != Uri.UriSchemeHttps || !uri.IsDefaultPort || uri.UserInfo.Length != 0 ||
                (size.HasValue ? uri.Host != "github.com" && uri.Host != "release-assets.githubusercontent.com" &&
                    uri.Host != "objects.githubusercontent.com" && uri.Host != "github-releases.githubusercontent.com"
                    : uri.Host != "api.github.com"))
                break;
            using (var response = Request(uri))
            {
                int code = (int)response.StatusCode;
                if (code == 301 || code == 302 || code == 303 || code == 307 || code == 308)
                {
                    if (!Uri.TryCreate(uri, response.Headers["Location"], out uri)) break;
                    continue;
                }
                if (code != 200 || response.ContentLength > limit ||
                    (size.HasValue && response.ContentLength >= 0 && response.ContentLength != size.Value))
                    throw new UpdateError(InvalidPackage);
                using (Stream input = response.GetResponseStream())
                {
                    byte[] buffer = new byte[65536];
                    int count;
                    while ((count = input.Read(buffer, 0, (int)Math.Min(buffer.Length, limit + 1))) > 0)
                    {
                        if (timer.ElapsedMilliseconds > (size.HasValue ? 180000 : 30000))
                            throw new UpdateError("连接超时，请检查网络后重试");
                        if (count > limit) throw new UpdateError(InvalidPackage);
                        output.Write(buffer, 0, count);
                        limit -= count;
                    }
                }
                return;
            }
        }
        throw new UpdateError("GitHub 重定向异常，请稍后重试");
    }

    private static HttpWebResponse Request(Uri uri)
    {
        var request = (HttpWebRequest)WebRequest.Create(uri);
        request.UserAgent = "ZERG-Tray/" + Program.Version;
        request.AllowAutoRedirect = false;
        request.Timeout = request.ReadWriteTimeout = 30000;
        try { return (HttpWebResponse)request.GetResponse(); }
        catch (WebException e)
        {
            using (var response = e.Response as HttpWebResponse)
            {
                int code = response == null ? 0 : (int)response.StatusCode;
                if (code == 429 || code == 403) throw new UpdateError("GitHub 访问受限，请稍后重试");
                if (code == 404) throw new UpdateError("未找到发布版本或安装包，请稍后重试");
            }
            throw new UpdateError("无法连接 GitHub，请检查网络和系统代理后重试");
        }
    }

    private static void Upgrade(string exe)
    {
        var info = new ProcessStartInfo(exe, "--upgrade")
        {
            UseShellExecute = false, CreateNoWindow = true, WorkingDirectory = Path.GetDirectoryName(exe)
        };
        using (Process process = Process.Start(info))
        {
            if (!process.WaitForExit(300000))
            {
                try { process.Kill(); } catch (InvalidOperationException) { }
                throw new UpdateError("安装程序超时，请重试");
            }
            if (process.ExitCode == Program.ConfigConflict)
                throw new UpdateError("已保留原设置，请检查 Codex 的 config.toml 文件路径和 ZERG 配置段");
            if (process.ExitCode != 0) throw new UpdateError("更新未完成，可手动运行新版安装包查看原因");
        }
    }
}
