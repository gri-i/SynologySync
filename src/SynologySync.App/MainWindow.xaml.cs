using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.IO;
using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;
using System.Windows.Media.Imaging;
using System.Windows.Threading;
using Microsoft.Win32;
using SynologySync.Core;
using WinForms = System.Windows.Forms;

namespace SynologySync.App;

public partial class MainWindow : Window
{
    private const string AutostartRegPath = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string AutostartAppName = "SynologySync";

    private readonly ObservableCollection<string> _log = new();
    private readonly AppSettings _settings;

    private DispatcherTimer? _timer;
    private FileSystemWatcher? _watcher;
    private DispatcherTimer? _debounce;

    private WinForms.NotifyIcon? _trayIcon;
    private WinForms.ToolStripMenuItem? _trayAutoItem;
    private Icon? _appIcon;
    private nint _hIcon;
    private bool _forceExit;

    private bool _busy;
    private CancellationTokenSource? _cts;
    private ISynologyAuthClient? _client;
    private SyncEngine? _engine;

    public MainWindow() : this(startMinimized: false)
    {
    }

    public MainWindow(bool startMinimized)
    {
        InitializeComponent();

        _settings = AppSettings.Load();
        ServerBox.Text = _settings.Server;
        UserBox.Text = _settings.User;
        RememberPasswordBox.IsChecked = _settings.RememberPassword;
        PasswordBox.Password = _settings.GetPassword();
        LocalBox.Text = _settings.LocalFolder;
        RemoteBox.Text = _settings.RemoteFolder;
        BackendBox.SelectedIndex = _settings.Backend == SyncBackend.FileStation ? 1 : 0;
        IgnoreBox.Text = _settings.IgnorePatterns;
        AllowSelfSignedBox.IsChecked = _settings.AllowSelfSignedCert;
        VerifyHashBox.IsChecked = _settings.VerifyHash;
        SyncEmptyFoldersBox.IsChecked = _settings.SyncEmptyFolders;
        MinimizeToTrayBox.IsChecked = _settings.MinimizeToTray;
        StartWithWindowsBox.IsChecked = _settings.StartWithWindows || IsAutostartEnabled();

        LogList.ItemsSource = _log;

        InitTrayAndIcon();

        Loaded += (_, _) =>
        {
            Log($"SynologySync запущен. Манифест: {StateFile}");
            if (_settings.AutoSync) AutoBox.IsChecked = true;
        };

        Closing += OnWindowClosing;
        Closed += (_, _) => Shutdown();

        if (startMinimized)
        {
            Log($"Запуск свёрнутым в трей. Манифест: {StateFile}");
            if (_settings.AutoSync)
            {
                AutoBox.IsChecked = true;
                StartAuto();
            }
        }
    }

    private string StateFile => Path.Combine(AppSettings.DataDir, "state.json");

    // ------------------------------------------------------------- tray & icon

    private void InitTrayAndIcon()
    {
        _appIcon = CreateAppIcon(out _hIcon);
        Icon = Imaging.CreateBitmapSourceFromHIcon(
            _appIcon.Handle, Int32Rect.Empty, BitmapSizeOptions.FromEmptyOptions());

        var menu = new WinForms.ContextMenuStrip();
        menu.Items.Add("Открыть", null, (_, _) => RestoreFromTray());
        menu.Items.Add("Синхронизировать сейчас", null, async (_, _) => await RunSyncAsync(interactive: false));

        _trayAutoItem = new WinForms.ToolStripMenuItem("Авто-синхронизация")
        {
            CheckOnClick = true,
            Checked = _settings.AutoSync
        };
        _trayAutoItem.Click += (_, _) =>
        {
            Dispatcher.Invoke(() => AutoBox.IsChecked = _trayAutoItem.Checked);
        };
        menu.Items.Add(_trayAutoItem);
        menu.Items.Add(new WinForms.ToolStripSeparator());
        menu.Items.Add("Выход", null, (_, _) => ExitApplication());

        _trayIcon = new WinForms.NotifyIcon
        {
            Icon = _appIcon,
            Text = "SynologySync",
            ContextMenuStrip = menu,
            Visible = true
        };
        _trayIcon.DoubleClick += (_, _) => RestoreFromTray();
    }

    private void RestoreFromTray()
    {
        Dispatcher.Invoke(() =>
        {
            Show();
            if (WindowState == WindowState.Minimized)
                WindowState = WindowState.Normal;
            Activate();
        });
    }

    private void ExitApplication()
    {
        _forceExit = true;
        Dispatcher.Invoke(Close);
    }

    private void OnWindowClosing(object? sender, CancelEventArgs e)
    {
        if (!_forceExit && MinimizeToTrayBox.IsChecked == true)
        {
            e.Cancel = true;
            CollectSettings();
            Hide();
            return;
        }
    }

    private static Icon CreateAppIcon(out nint hIcon)
    {
        using var bmp = new Bitmap(32, 32);
        using (var g = Graphics.FromImage(bmp))
        {
            g.SmoothingMode = SmoothingMode.AntiAlias;
            g.Clear(Color.Transparent);

            using var bgBrush = new SolidBrush(Color.FromArgb(37, 99, 235));
            using var path = new GraphicsPath();
            const int r = 7;
            path.AddArc(1, 1, r * 2, r * 2, 180, 90);
            path.AddArc(31 - r * 2, 1, r * 2, r * 2, 270, 90);
            path.AddArc(31 - r * 2, 31 - r * 2, r * 2, r * 2, 0, 90);
            path.AddArc(1, 31 - r * 2, r * 2, r * 2, 90, 90);
            path.CloseFigure();
            g.FillPath(bgBrush, path);

            using var pen = new Pen(Color.White, 2.5f) { StartCap = LineCap.Round, EndCap = LineCap.Round };
            g.DrawArc(pen, 7, 7, 18, 18, 200, 140);
            g.DrawArc(pen, 7, 7, 18, 18, 20, 140);

            using var whiteBrush = new SolidBrush(Color.White);
            g.FillPolygon(whiteBrush, [new PointF(24, 10), new PointF(26, 15), new PointF(20, 14)]);
            g.FillPolygon(whiteBrush, [new PointF(8, 22), new PointF(6, 17), new PointF(12, 18)]);
        }

        hIcon = bmp.GetHicon();
        return System.Drawing.Icon.FromHandle(hIcon);
    }

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool DestroyIcon(nint handle);

    // ------------------------------------------------------------- logging

    private void Log(string message)
    {
        if (!Dispatcher.CheckAccess())
        {
            Dispatcher.Invoke(() => Log(message));
            return;
        }

        var line = $"[{DateTime.Now:HH:mm:ss}] {message}";
        _log.Add(line);

        while (_log.Count > 2000) _log.RemoveAt(0);

        if (LogList.Items.Count > 0)
            LogList.ScrollIntoView(LogList.Items[^1]);
    }

    private void ClearLogClick(object sender, RoutedEventArgs e) => _log.Clear();

    // ------------------------------------------------------------ settings

    private SyncBackend SelectedBackend =>
        BackendBox.SelectedIndex == 1 ? SyncBackend.FileStation : SyncBackend.SynologyDrive;

    private void BackendChanged(object sender, System.Windows.Controls.SelectionChangedEventArgs e)
    {
        if (!IsLoaded) return;

        var current = RemoteBox.Text.Trim();
        if (SelectedBackend == SyncBackend.SynologyDrive && current.Equals("/home", StringComparison.OrdinalIgnoreCase))
            RemoteBox.Text = "/mydrive";
        else if (SelectedBackend == SyncBackend.FileStation && current.Equals("/mydrive", StringComparison.OrdinalIgnoreCase))
            RemoteBox.Text = "/home";
    }

    private void CollectSettings()
    {
        _settings.Server = ServerBox.Text.Trim();
        _settings.User = UserBox.Text.Trim();
        _settings.RememberPassword = RememberPasswordBox.IsChecked == true;
        _settings.SetPassword(PasswordBox.Password);
        _settings.LocalFolder = LocalBox.Text.Trim();
        _settings.RemoteFolder = RemoteBox.Text.Trim();
        _settings.Backend = SelectedBackend;
        _settings.IgnorePatterns = IgnoreBox.Text.Trim();
        _settings.AutoSync = AutoBox.IsChecked == true;
        _settings.AllowSelfSignedCert = AllowSelfSignedBox.IsChecked == true;
        _settings.VerifyHash = VerifyHashBox.IsChecked == true;
        _settings.SyncEmptyFolders = SyncEmptyFoldersBox.IsChecked == true;
        _settings.MinimizeToTray = MinimizeToTrayBox.IsChecked == true;
        _settings.StartWithWindows = StartWithWindowsBox.IsChecked == true;
        _settings.Save();
    }

    private bool Validate(out string error)
    {
        error = "";

        if (string.IsNullOrWhiteSpace(ServerBox.Text))
            error = "Укажите адрес сервера.";
        else if (!Uri.TryCreate(ServerBox.Text.Trim(), UriKind.Absolute, out var uri) ||
                 (uri.Scheme != Uri.UriSchemeHttp && uri.Scheme != Uri.UriSchemeHttps))
            error = "Адрес сервера должен быть вида https://nas.example.com";
        else if (string.IsNullOrWhiteSpace(UserBox.Text))
            error = "Укажите логин DSM.";
        else if (string.IsNullOrEmpty(PasswordBox.Password))
            error = "Укажите пароль DSM.";
        else if (string.IsNullOrWhiteSpace(LocalBox.Text))
            error = "Выберите локальную папку.";
        else if (!RemoteBox.Text.TrimStart().StartsWith('/'))
            error = "Путь на NAS должен начинаться с /";

        return error.Length == 0;
    }

    // ----------------------------------------------------------- autostart

    private void AutostartChanged(object sender, RoutedEventArgs e)
    {
        if (!IsLoaded) return;

        var enable = StartWithWindowsBox.IsChecked == true;
        try
        {
            SetAutostart(enable);
            CollectSettings();
            Log(enable ? "Автозапуск с Windows включён." : "Автозапуск с Windows отключён.");
        }
        catch (Exception ex)
        {
            Log($"✗ Не удалось изменить автозапуск: {ex.Message}");
        }
    }

    private static bool IsAutostartEnabled()
    {
        try
        {
            using var key = Registry.CurrentUser.OpenSubKey(AutostartRegPath, writable: false);
            return key?.GetValue(AutostartAppName) is string s && !string.IsNullOrWhiteSpace(s);
        }
        catch
        {
            return false;
        }
    }

    private static void SetAutostart(bool enable)
    {
        using var key = Registry.CurrentUser.OpenSubKey(AutostartRegPath, writable: true)
                        ?? Registry.CurrentUser.CreateSubKey(AutostartRegPath);

        if (enable)
        {
            var exe = Environment.ProcessPath ?? Process.GetCurrentProcess().MainModule?.FileName;
            if (!string.IsNullOrEmpty(exe))
                key.SetValue(AutostartAppName, $"\"{exe}\" --minimized");
        }
        else
        {
            key.DeleteValue(AutostartAppName, throwOnMissingValue: false);
        }
    }

    // -------------------------------------------------------------- actions

    private void BrowseClick(object sender, RoutedEventArgs e)
    {
        var dialog = new OpenFolderDialog
        {
            Title = "Выберите локальную папку для синхронизации",
            Multiselect = false
        };

        if (Directory.Exists(LocalBox.Text))
            dialog.InitialDirectory = LocalBox.Text;

        if (dialog.ShowDialog(this) == true)
            LocalBox.Text = dialog.FolderName;
    }

    private void OpenFolderClick(object sender, RoutedEventArgs e)
    {
        var path = LocalBox.Text.Trim();
        if (!Directory.Exists(path))
        {
            System.Windows.MessageBox.Show(this, "Папка ещё не создана.", "SynologySync",
                MessageBoxButton.OK, MessageBoxImage.Information);
            return;
        }

        Process.Start(new ProcessStartInfo("explorer.exe", $"\"{path}\"") { UseShellExecute = true });
    }

    private async void TestClick(object sender, RoutedEventArgs e)
    {
        if (_busy) return;

        if (!Validate(out var error))
        {
            System.Windows.MessageBox.Show(this, error, "SynologySync", MessageBoxButton.OK, MessageBoxImage.Warning);
            return;
        }

        CollectSettings();
        SetBusy(true, "Проверяю подключение…");

        try
        {
            using var client = SynologyClientFactory.Create(
                SelectedBackend,
                ServerBox.Text.Trim(),
                ignoreCertificateErrors: AllowSelfSignedBox.IsChecked == true);
            await client.LoginAsync(UserBox.Text.Trim(), PasswordBox.Password, OtpBox.Text);

            var remote = RemoteBox.Text.Trim();
            var items = await client.ListAsync(remote);

            Log($"Подключение успешно ({SelectedBackend}). В {remote} элементов: {items.Count}");
            await client.LogoutAsync();

            StatusText.Text = "Подключение успешно";
        }
        catch (Exception ex)
        {
            Log($"✗ Ошибка: {ex.Message}");
            StatusText.Text = "Ошибка подключения";
            System.Windows.MessageBox.Show(this, ex.Message, "Не удалось подключиться",
                MessageBoxButton.OK, MessageBoxImage.Error);
        }
        finally
        {
            SetBusy(false, null);
        }
    }

    private async void DryRunClick(object sender, RoutedEventArgs e)
    {
        await RunSyncAsync(interactive: true, dryRun: true);
    }

    private async void SyncClick(object sender, RoutedEventArgs e)
    {
        await RunSyncAsync(interactive: true, dryRun: false);
    }

    private void CancelClick(object sender, RoutedEventArgs e)
    {
        try
        {
            _cts?.Cancel();
            StatusText.Text = "Отмена…";
        }
        catch
        {
        }
    }

    private async Task RunSyncAsync(bool interactive, bool dryRun = false)
    {
        if (_busy) return;

        if (!Validate(out var error))
        {
            if (interactive)
                System.Windows.MessageBox.Show(this, error, "SynologySync", MessageBoxButton.OK, MessageBoxImage.Warning);
            return;
        }

        CollectSettings();
        SetBusy(true, dryRun ? "Расчёт плана (Dry-Run)…" : "Синхронизация…");

        _cts = new CancellationTokenSource();

        try
        {
            _client = SynologyClientFactory.Create(
                _settings.Backend,
                ServerBox.Text.Trim(),
                ignoreCertificateErrors: _settings.AllowSelfSignedCert);
            await _client.LoginAsync(UserBox.Text.Trim(), PasswordBox.Password, OtpBox.Text, _cts.Token);

            var store = new SyncStateStore(StateFile);
            _engine = new SyncEngine(_client, store, LocalBox.Text.Trim(), RemoteBox.Text.Trim())
            {
                DryRun = dryRun,
                VerifyHash = _settings.VerifyHash,
                SyncEmptyFolders = _settings.SyncEmptyFolders,
                IgnorePatterns = _settings.ParseIgnorePatterns()
            };
            _engine.Log += Log;

            var report = await _engine.RunAsync(_cts.Token);

            var prefix = dryRun ? "План (Dry-Run)" : "Готово";
            StatusText.Text = $"{prefix} — {report}";
            if (!dryRun && _trayIcon is not null)
                _trayIcon.Text = TruncateTrayText($"SynologySync — {report}");
            Log($"{(dryRun ? "План синхронизации" : "Синхронизация завершена")}. {report}");

            if (interactive && report.Errors > 0)
            {
                System.Windows.MessageBox.Show(this,
                    $"Завершено с ошибками: {report.Errors}.\nПодробности в логе.",
                    "SynologySync", MessageBoxButton.OK, MessageBoxImage.Warning);
            }
        }
        catch (OperationCanceledException)
        {
            Log("Синхронизация отменена.");
            StatusText.Text = "Отменено";
        }
        catch (SynologyException ex)
        {
            Log($"✗ Ошибка DSM: {ex.Message}");
            StatusText.Text = "Ошибка";
        }
        catch (Exception ex)
        {
            Log($"✗ Ошибка: {ex.Message}");
            StatusText.Text = "Ошибка";
        }
        finally
        {
            if (_client is not null)
            {
                try { await _client.LogoutAsync(); } catch { }
                _client.Dispose();
                _client = null;
            }

            _engine = null;
            _cts?.Dispose();
            _cts = null;
            SetBusy(false, null);
        }
    }

    // ----------------------------------------------------------- automation

    private void AutoChanged(object sender, RoutedEventArgs e)
    {
        if (!IsLoaded) return;

        var enabled = AutoBox.IsChecked == true;
        if (_trayAutoItem is not null)
            _trayAutoItem.Checked = enabled;

        CollectSettings();

        if (enabled)
        {
            StartAuto();
            Log("Авто-синхронизация включена (каждые 60 с + по изменению файлов).");
        }
        else
        {
            StopAuto();
            Log("Авто-синхронизация выключена.");
        }
    }

    private void StartAuto()
    {
        StopAuto();

        _timer = new DispatcherTimer { Interval = TimeSpan.FromSeconds(60) };
        _timer.Tick += async (_, _) => await RunSyncAsync(interactive: false);
        _timer.Start();

        var folder = LocalBox.Text.Trim();
        if (Directory.Exists(folder))
        {
            _debounce = new DispatcherTimer { Interval = TimeSpan.FromSeconds(5) };
            _debounce.Tick += async (_, _) =>
            {
                _debounce!.Stop();
                await RunSyncAsync(interactive: false);
            };

            _watcher = new FileSystemWatcher(folder)
            {
                IncludeSubdirectories = true,
                NotifyFilter = NotifyFilters.FileName | NotifyFilters.DirectoryName |
                               NotifyFilters.LastWrite | NotifyFilters.Size,
                EnableRaisingEvents = true
            };

            void TriggerDebounce()
            {
                if (_debounce is null) return;
                Dispatcher.Invoke(() =>
                {
                    _debounce.Stop();
                    _debounce.Start();
                });
            }

            _watcher.Changed += (_, _) => TriggerDebounce();
            _watcher.Created += (_, _) => TriggerDebounce();
            _watcher.Deleted += (_, _) => TriggerDebounce();
            _watcher.Renamed += (_, _) => TriggerDebounce();
        }
        else
        {
            Log($"Папка {folder} не существует — слежение за изменениями не включено.");
        }
    }

    private void StopAuto()
    {
        _timer?.Stop();
        _timer = null;

        _debounce?.Stop();
        _debounce = null;

        if (_watcher is not null)
        {
            _watcher.EnableRaisingEvents = false;
            _watcher.Dispose();
            _watcher = null;
        }
    }

    // ---------------------------------------------------------------- utils

    private void SetBusy(bool busy, string? status)
    {
        _busy = busy;

        TestBtn.IsEnabled = !busy;
        DryRunBtn.IsEnabled = !busy;
        SyncBtn.IsEnabled = !busy;
        CancelBtn.IsEnabled = busy;

        Progress.Visibility = busy ? Visibility.Visible : Visibility.Hidden;
        Progress.IsIndeterminate = busy;

        if (status is not null) StatusText.Text = status;
    }

    private static string TruncateTrayText(string s) =>
        s.Length <= 63 ? s : s[..62] + "…";

    private void Shutdown()
    {
        StopAuto();

        try { _cts?.Cancel(); } catch { }
        try { _client?.Dispose(); } catch { }

        if (_trayIcon is not null)
        {
            _trayIcon.Visible = false;
            _trayIcon.Dispose();
            _trayIcon = null;
        }

        _appIcon?.Dispose();
        _appIcon = null;
        if (_hIcon != nint.Zero)
        {
            DestroyIcon(_hIcon);
            _hIcon = nint.Zero;
        }

        CollectSettings();
    }
}
