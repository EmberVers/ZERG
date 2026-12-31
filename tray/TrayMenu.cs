using System;
using System.ComponentModel;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Runtime.InteropServices;
using System.Windows.Forms;

internal sealed class TrayMenu : ContextMenuStrip
{
    internal readonly ToolStripMenuItem CheckItem, LoginItem, ExitItem;

    private const int MenuWidth = 280;
    private const int RowHeight = 28;
    private const int SeparatorHeight = 17;
    private const int CornerRadius = 7;
    private const int Gutter = 20;
    private const int GlyphSize = 16;
    private readonly MenuShadow shadow = new MenuShadow();

    private readonly Icon brand; // Borrowed from Tray for the lifetime of the menu.
    private readonly string versionText;
    private Font menuFont;
    private float scale;

    internal TrayMenu(Icon brand, string version, bool login)
    {
        this.brand = brand;
        versionText = "v" + version;
        AutoSize = false;
        DropShadowEnabled = false;
        ShowImageMargin = false;
        ShowCheckMargin = false;
        ShowItemToolTips = false;
        BackColor = Color.FromArgb(32, 32, 32);
        ForeColor = Color.FromArgb(245, 245, 245);
        Renderer = new MenuRenderer(this);

        var header = new ToolStripLabel("ZERG") {
            Enabled = false, AccessibleName = "ZERG " + versionText
        };
        // Otherwise WinForms issues a second text draw for the empty shortcut column.
        CheckItem = new ToolStripMenuItem("检查更新") { ShowShortcutKeys = false };
        LoginItem = new ToolStripMenuItem("登录时启动") { ShowShortcutKeys = false, Checked = login };
        ExitItem = new ToolStripMenuItem("退出托盘") { ShowShortcutKeys = false };
        Items.AddRange(new ToolStripItem[] {
            header, new ToolStripSeparator(), CheckItem, LoginItem, new ToolStripSeparator(), ExitItem
        });
        UpdateMetrics();
    }

    private int Px(int logical)
    {
        return (int)Math.Round(logical * scale, MidpointRounding.AwayFromZero);
    }

    // ToolStripDropDownMenu reapplies DefaultPadding when item text changes.
    protected override Padding DefaultPadding
    {
        get { return new Padding(0, Px(7), 0, Px(7)); }
    }

    protected override void OnOpening(CancelEventArgs e)
    {
        UpdateMetrics();
        base.OnOpening(e);
    }

    private void UpdateMetrics()
    {
        float nextScale;
        using (Graphics g = CreateGraphics())
            nextScale = g.DpiX / 96f;
        if (nextScale == scale) return;

        SuspendLayout();
        scale = nextScale;
        Font previous = menuFont;
        menuFont = new Font("Microsoft YaHei UI", 13 * scale, FontStyle.Regular, GraphicsUnit.Pixel);
        Font = menuFont;
        if (previous != null) previous.Dispose();

        Padding = DefaultPadding;
        int width = Px(MenuWidth);
        int height = Padding.Vertical;
        foreach (ToolStripItem item in Items)
        {
            int row = Px(item is ToolStripSeparator ? SeparatorHeight :
                item is ToolStripLabel ? 32 : RowHeight);
            item.AutoSize = false;
            item.Margin = Padding.Empty;
            item.Size = new Size(width, row);
            height += row;
        }
        Size = new Size(width, height);
        using (GraphicsPath outline = Rounded(ClientRectangle, Px(CornerRadius)))
            Region = new Region(outline);
        ResumeLayout(true);
    }

    protected override void OnOpened(EventArgs e)
    {
        base.OnOpened(e);
        if (!Visible || SystemInformation.HighContrast) return;
        try { shadow.ShowBehind(this); }
        catch (Win32Exception) { shadow.Hide(); }
        catch (ExternalException) { shadow.Hide(); }
    }

    protected override void OnClosed(ToolStripDropDownClosedEventArgs e)
    {
        shadow.Hide();
        base.OnClosed(e);
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing && shadow != null) shadow.Hide();
        base.Dispose(disposing);
        if (disposing && menuFont != null)
        {
            menuFont.Dispose();
            menuFont = null;
        }
    }

    private static GraphicsPath Rounded(Rectangle bounds, int radius)
    {
        int d = radius * 2;
        var path = new GraphicsPath();
        path.AddArc(bounds.Left, bounds.Top, d, d, 180, 90);
        path.AddArc(bounds.Right - d, bounds.Top, d, d, 270, 90);
        path.AddArc(bounds.Right - d, bounds.Bottom - d, d, d, 0, 90);
        path.AddArc(bounds.Left, bounds.Bottom - d, d, d, 90, 90);
        path.CloseFigure();
        return path;
    }

    private sealed class MenuRenderer : ToolStripRenderer
    {
        private static readonly Color Line = Color.FromArgb(91, 91, 91);
        private static readonly Color Muted = Color.FromArgb(170, 170, 170);
        private static readonly Color Symbol = Color.FromArgb(218, 218, 218);
        private const TextFormatFlags TextFlags = TextFormatFlags.SingleLine | TextFormatFlags.NoPrefix |
            TextFormatFlags.VerticalCenter | TextFormatFlags.NoPadding | TextFormatFlags.EndEllipsis;
        private readonly TrayMenu menu;

        internal MenuRenderer(TrayMenu menu)
        {
            this.menu = menu;
        }

        protected override void OnRenderToolStripBorder(ToolStripRenderEventArgs e) { }

        protected override void OnRenderSeparator(ToolStripSeparatorRenderEventArgs e)
        {
            int y = e.Item.Height / 2;
            using (var pen = new Pen(Line))
                e.Graphics.DrawLine(pen, 0, y, e.Item.Width - 1, y);
        }

        protected override void OnRenderMenuItemBackground(ToolStripItemRenderEventArgs e)
        {
            if (e.Item.Enabled && e.Item.Selected)
                using (var brush = new SolidBrush(Color.FromArgb(53, 53, 53)))
                    e.Graphics.FillRectangle(brush, new Rectangle(Point.Empty, e.Item.Size));
        }

        protected override void OnRenderItemText(ToolStripItemTextRenderEventArgs e)
        {
            Graphics g = e.Graphics;
            ToolStripItem item = e.Item;
            int gutter = menu.Px(Gutter);
            int size = menu.Px(GlyphSize);
            int top = (item.Height - size) / 2;
            int right = item.Width - gutter;
            int left = gutter;
            Color color = menu.ForeColor;
            if (item is ToolStripLabel)
            {
                g.DrawIcon(menu.brand, new Rectangle(gutter, top, size, size));
                left += size + menu.Px(8);
                int split = item.Width / 2;
                var version = new Rectangle(split, 0, right - split, item.Height);
                TextRenderer.DrawText(g, menu.versionText, menu.Font, version, Muted, TextFlags | TextFormatFlags.Right);
                right = split;
            }
            else if (item == menu.LoginItem && menu.LoginItem.Checked)
            {
                right -= size;
                g.SmoothingMode = SmoothingMode.AntiAlias;
                using (var pen = new Pen(Symbol, 1.5f * menu.scale))
                    g.DrawLines(pen, new[] {
                        new Point(right + menu.Px(2), top + menu.Px(8)),
                        new Point(right + menu.Px(6), top + menu.Px(12)),
                        new Point(right + menu.Px(14), top + menu.Px(4))
                    });
            }
            else if (!item.Enabled) color = Muted;
            TextRenderer.DrawText(g, e.Text, menu.Font,
                new Rectangle(left, 0, right - left, item.Height), color, TextFlags);
        }
    }

    // Win10 clips the stock drop shadow to a rounded menu's window region.
    // A click-through layer behind the popup leaves its hit area unchanged.
    internal sealed class MenuShadow : NativeWindow
    {
        private const int Popup = unchecked((int)0x80000000);
        private const int Layered = 0x80000, NoActivate = 0x8000000, Transparent = 0x20, ToolWindow = 0x80;
        private const int NoActivatePos = 0x10, ShowWindow = 0x40;
        private const int Alpha = 2, SourceOverPerPixel = 0x01ff0000;

        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool UpdateLayeredWindow(IntPtr window, IntPtr dest, ref Point position,
            ref Size size, IntPtr source, ref Point origin, int key, ref int blend, int flags);
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int w, int h, int flags);
        [DllImport("gdi32.dll")] private static extern IntPtr CreateCompatibleDC(IntPtr dc);
        [DllImport("gdi32.dll")] private static extern bool DeleteDC(IntPtr dc);
        [DllImport("gdi32.dll")] private static extern IntPtr SelectObject(IntPtr dc, IntPtr obj);
        [DllImport("gdi32.dll")] private static extern bool DeleteObject(IntPtr obj);

        internal static Bitmap Render(TrayMenu menu, out Point offset)
        {
            int pad = menu.Px(16);
            offset = new Point(-pad, -pad + menu.Px(5));
            var bitmap = new Bitmap(menu.Width + pad * 2, menu.Height + pad * 2);
            using (Graphics g = Graphics.FromImage(bitmap))
            {
                g.SmoothingMode = SmoothingMode.AntiAlias;
                for (int i = 0; i < 16; ++i)
                {
                    int radius = menu.Px(16 - i);
                    var rect = new Rectangle(pad, pad, menu.Width, menu.Height);
                    rect.Inflate(radius, radius);
                    using (GraphicsPath path = Rounded(rect, menu.Px(CornerRadius) + radius))
                    using (var fill = new SolidBrush(Color.FromArgb(1 + i, Color.Black)))
                        g.FillPath(fill, path);
                }
            }
            return bitmap;
        }

        internal void ShowBehind(TrayMenu menu)
        {
            if (Handle == IntPtr.Zero)
                CreateHandle(new CreateParams { Style = Popup, ExStyle = Layered | NoActivate | Transparent | ToolWindow });
            Point offset;
            using (var surface = Render(menu, out offset))
            {
                var position = new Point(menu.Left + offset.X, menu.Top + offset.Y);
                var size = surface.Size;
                var origin = Point.Empty;
                int blend = SourceOverPerPixel;
                IntPtr bits = surface.GetHbitmap(Color.FromArgb(0));
                IntPtr dc = CreateCompatibleDC(IntPtr.Zero);
                IntPtr previous = SelectObject(dc, bits);
                try
                {
                    if (!UpdateLayeredWindow(Handle, IntPtr.Zero, ref position, ref size, dc, ref origin,
                        0, ref blend, Alpha) || !SetWindowPos(Handle, menu.Handle, position.X, position.Y,
                        size.Width, size.Height, ShowWindow | NoActivatePos))
                        throw new Win32Exception();
                }
                finally
                {
                    SelectObject(dc, previous);
                    DeleteDC(dc);
                    DeleteObject(bits);
                }
            }
        }

        internal void Hide()
        {
            if (Handle != IntPtr.Zero) DestroyHandle();
        }
    }
}
