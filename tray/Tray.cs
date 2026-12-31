using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Diagnostics;
using System.IO;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Forms;

internal sealed class Tray : ApplicationContext
{
    private readonly TrayMenu menu;
    private readonly Icon brand;
    private readonly Icon icon;
    private NotifyIcon notify;
    private int busy;

    public Tray() : this(false) { }

    internal Tray(bool silent)
    {
        if (silent) return;

        notify = new NotifyIcon();
        try
        {
            using (Stream resource = typeof(Tray).Assembly.GetManifestResourceStream("ZERG.ico"))
            {
                if (resource == null) throw new InvalidDataException("缺少托盘图标 ZERG.ico。");
                brand = new Icon(resource, SystemInformation.IconSize);
            }
            icon = new Icon(brand, SystemInformation.SmallIconSize);
            menu = new TrayMenu(brand, Program.Version, AtLogin(false));
            menu.CheckItem.Click += delegate { Check(); };
            menu.LoginItem.Click += delegate {
                try { menu.LoginItem.Checked = AtLogin(true); }
                catch { notify.ShowBalloonTip(4000, "ZERG", "无法保存登录启动偏好。", ToolTipIcon.Warning); }
            };
            menu.ExitItem.Click += delegate { ExitThread(); };
            notify.Text = "ZERG v" + Program.Version;
            notify.Icon = icon;
            notify.ContextMenuStrip = menu;
            notify.Visible = true;
        }
        catch
        {
            Dispose();
            throw;
        }
    }

    internal void NotifyUpdated()
    {
        notify.ShowBalloonTip(4000, "ZERG", "已更新至 " + Program.Version + "，现有 Codex 会话可继续使用。", ToolTipIcon.Info);
    }

    // Manual install may replace an older tray with no main window. Ask the
    // message loop of that installation to return so it releases its mutex.
    private delegate bool WindowCallback(IntPtr window, IntPtr param);
    [DllImport("user32.dll")]
    private static extern bool EnumThreadWindows(int id, WindowCallback callback, IntPtr param);
    [DllImport("user32.dll", EntryPoint = "PostThreadMessageW")]
    private static extern bool PostThreadMessage(int id, uint message, IntPtr w, IntPtr l);

    internal static void ExitPrevious(string next)
    {
        const uint WM_QUIT = 0x0012;
        string versions = Path.GetDirectoryName(Path.GetDirectoryName(next));
        int session = Process.GetCurrentProcess().SessionId;
        foreach (Process other in Process.GetProcessesByName("ZERG-Tray"))
        using (other)
        {
            try
            {
                if (other.SessionId != session) continue;
                string path = other.MainModule.FileName;
                if (String.Equals(path, next, StringComparison.OrdinalIgnoreCase) ||
                    !String.Equals(Path.GetDirectoryName(Path.GetDirectoryName(path)), versions, StringComparison.OrdinalIgnoreCase))
                    continue;
                foreach (ProcessThread thread in other.Threads)
                {
                    bool sent = false;
                    EnumThreadWindows(thread.Id, delegate {
                        sent = PostThreadMessage(thread.Id, WM_QUIT, IntPtr.Zero, IntPtr.Zero);
                        return false;
                    }, IntPtr.Zero);
                    if (sent) return;
                }
            }
            catch (InvalidOperationException) { } // Already exited.
            catch (System.ComponentModel.Win32Exception) { } // Inaccessible instance.
        }
    }

    internal static bool AtLogin(bool toggle)
    {
        string startup = Environment.GetFolderPath(Environment.SpecialFolder.Startup);
        string path = System.IO.Path.Combine(startup, "ZERG.lnk");
        if (toggle && System.IO.File.Exists(path))
            Microsoft.VisualBasic.FileIO.FileSystem.DeleteFile(path, Microsoft.VisualBasic.FileIO.UIOption.OnlyErrorDialogs,
                Microsoft.VisualBasic.FileIO.RecycleOption.SendToRecycleBin);
        else if (toggle)
            Installer.Shortcut(Application.ExecutablePath, startup);
        return System.IO.File.Exists(path);
    }

    internal bool Busy { get { return Volatile.Read(ref busy) != 0; } }

    internal async void Check()
    {
        if (Interlocked.CompareExchange(ref busy, 1, 0) != 0) return;
        try
        {
            if (notify != null) { menu.CheckItem.Enabled = false; menu.CheckItem.Text = "正在检查更新…"; }
            string result;
            ToolTipIcon status = ToolTipIcon.Info;
            try
            {
                result = await Task.Run(() => Releases.Update(true));
            }
            catch (Exception ex)
            {
                result = "更新失败，请稍后重试。" + Environment.NewLine + ex.Message;
                status = ToolTipIcon.Warning;
            }

            if (Releases.Upgraded && notify != null) { ExitThread(); return; }
            if (notify != null)
                notify.ShowBalloonTip(5000, "ZERG", string.IsNullOrWhiteSpace(result)
                    ? "检查已结束，未收到更新结果。" : result, status);
        }
        finally
        {
            if (notify != null) { menu.CheckItem.Enabled = true; menu.CheckItem.Text = "检查更新"; }
            Volatile.Write(ref busy, 0);
        }
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing && notify != null)
        {
            notify.Visible = false;
            notify.Dispose();
            notify = null;
            if (menu != null) menu.Dispose();
            if (icon != null) icon.Dispose();
            if (brand != null) brand.Dispose();
        }
        base.Dispose(disposing);
    }
}
