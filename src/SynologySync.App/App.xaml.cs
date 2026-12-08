using System.IO;
using System.Windows;

namespace SynologySync.App;

public partial class App : System.Windows.Application
{
    protected override void OnStartup(StartupEventArgs e)
    {
        base.OnStartup(e);

        var startMinimized = false;
        for (var i = 0; i < e.Args.Length; i++)
        {
            if (string.Equals(e.Args[i], "--minimized", StringComparison.OrdinalIgnoreCase))
            {
                startMinimized = true;
            }
            else if (string.Equals(e.Args[i], "--data-dir", StringComparison.OrdinalIgnoreCase) &&
                     i + 1 < e.Args.Length)
            {
                AppSettings.DataDir = Path.GetFullPath(e.Args[++i]);
            }
        }

        var window = new MainWindow(startMinimized);
        MainWindow = window;

        if (!startMinimized)
            window.Show();
    }
}
