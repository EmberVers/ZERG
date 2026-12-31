using System;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;

internal static class Program
{
    internal const int ConfigConflict = 3;
    internal static string Version { get { return Assembly.GetExecutingAssembly().GetName().Version.ToString(3); } }
    internal static string Root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "ZERG");
    internal static string CodexHome = Environment.GetEnvironmentVariable("CODEX_HOME") ??
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".codex");

    [DllImport("user32.dll")]
    private static extern bool SetProcessDPIAware();

    [STAThread]
    private static int Main(string[] args)
    {
        SetProcessDPIAware();
        Application.EnableVisualStyles();
        string mode = args.Length == 0 ? "" : args[0];
        try
        {
            if (mode == "--tray" || mode == "--updated" || (mode == "" && Path.GetFileName(Application.ExecutablePath) == "ZERG-Tray.exe"))
            {
                using (var mutex = new Mutex(false, @"Local\ZERG.Tray"))
                {
                    try { if (!mutex.WaitOne(TimeSpan.FromSeconds(10))) return 0; }
                    catch (AbandonedMutexException) { }
                    try
                    {
                        using (var tray = new Tray())
                        {
                            if (mode == "--updated") tray.NotifyUpdated();
                            Application.Run(tray);
                        }
                    }
                    finally { mutex.ReleaseMutex(); }
                }
                return 0;
            }
            bool attach = mode == "--attach" && args.Length == 2;
            if (mode != "" && mode != "--upgrade" && !attach) return 2;
            if (mode == "" && MessageBox.Show(
                "安装 ZERG " + Version + " 到当前用户并启动托盘？\n\n将为 Codex 注册本机 MCP，支持本机执行、文件写入和并行派工。保留其他设置，不自动信任 Hook，不关闭现有会话。\n\n右键单击 ZERG 托盘图标即可检查并安装公开更新，无需登录 GitHub。",
                "ZERG", MessageBoxButtons.OKCancel, MessageBoxIcon.Information) != DialogResult.OK) return 0;
            bool first;
            using (var guard = new Mutex(true, @"Local\ZERG.Install", out first))
            {
                if (!first) throw new InvalidOperationException("另一次安装仍在进行。");
                string exe = Installer.Apply(Root, CodexHome, attach ? args[1] : null, mode == "--upgrade");
                Installer.Shortcut(exe, Environment.GetFolderPath(Environment.SpecialFolder.Programs));
                if (Tray.AtLogin(false)) Installer.Shortcut(exe, Environment.GetFolderPath(Environment.SpecialFolder.Startup));
                bool upgrade = mode == "--upgrade";
                Process.Start(new ProcessStartInfo(exe, upgrade ? "--updated" : "--tray") { UseShellExecute = false });
                if (!upgrade) Tray.ExitPrevious(exe);
            }
            if (mode == "") MessageBox.Show("安装完成。新建 Codex 会话即可检查版本。旧连接可在工作结束后重启 Codex 刷新。", "ZERG");
            return 0;
        }
        catch (Exception error)
        {
            if (mode == "") MessageBox.Show(error.Message, "ZERG 安装失败", MessageBoxButtons.OK, MessageBoxIcon.Warning);
            return error is InvalidDataException ? ConfigConflict : 1;
        }
    }
}
