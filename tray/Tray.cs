using System;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Forms;

internal sealed class Tray : ApplicationContext
{
    private readonly ContextMenuStrip menu;
    private readonly ToolStripItem checkItem;
    private readonly Icon icon;
    private NotifyIcon notify;
    private int busy;

    public Tray() : this(false) { }

    internal Tray(bool silent)
    {
        if (silent) return;

        string title = "ZERG v" + Program.Version;
        menu = new ContextMenuStrip();
        menu.Items.Add(title).Enabled = false;
        checkItem = menu.Items.Add("检查更新", null, delegate { Check(); });
        var login = new ToolStripMenuItem("登录时启动") { Checked = AtLogin(false) };
        login.Click += delegate {
            try { login.Checked = AtLogin(true); }
            catch { notify.ShowBalloonTip(4000, "ZERG", "无法保存登录启动偏好。", ToolTipIcon.Warning); }
        };
        menu.Items.Add(login);
        menu.Items.Add("退出托盘", null, delegate { ExitThread(); });
        icon = CreateIcon();
        notify = new NotifyIcon
        {
            Text = title,
            Icon = icon,
            ContextMenuStrip = menu,
            Visible = true
        };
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
            if (notify != null) checkItem.Enabled = false;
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
            if (notify != null) checkItem.Enabled = true;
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
            menu.Dispose();
            icon.Dispose();
        }
        base.Dispose(disposing);
    }

    [DllImport("user32.dll")]
    private static extern bool DestroyIcon(IntPtr handle);

    private static Icon CreateIcon()
    {
        int size = SystemInformation.SmallIconSize.Width;
        using (Bitmap bitmap = new Bitmap(size, size))
        {
            using (Graphics g = Graphics.FromImage(bitmap))
            using (GraphicsPath background = new GraphicsPath())
            using (Brush dark = new SolidBrush(Color.FromArgb(28, 16, 45)))
            using (Brush mint = new SolidBrush(Color.FromArgb(91, 255, 201)))
            {
                g.SmoothingMode = SmoothingMode.AntiAlias;
                g.PixelOffsetMode = PixelOffsetMode.Half;
                g.ScaleTransform(size / 16f, size / 16f);
                background.AddArc(0, 0, 7, 7, 180, 90);
                background.AddArc(9, 0, 7, 7, 270, 90);
                background.AddArc(9, 9, 7, 7, 0, 90);
                background.AddArc(0, 9, 7, 7, 90, 90);
                background.CloseFigure();
                g.FillPath(dark, background);
                g.FillPolygon(mint, new Point[] {
                    new Point(4, 3), new Point(14, 3), new Point(8, 10), new Point(14, 10),
                    new Point(12, 13), new Point(2, 13), new Point(8, 6), new Point(2, 6)
                });
            }

            IntPtr handle = bitmap.GetHicon();
            try
            {
                using (Icon borrowed = Icon.FromHandle(handle))
                    return (Icon)borrowed.Clone();
            }
            finally
            {
                DestroyIcon(handle);
            }
        }
    }
}
