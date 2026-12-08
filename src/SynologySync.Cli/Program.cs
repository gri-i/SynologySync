using SynologySync.Core;

var opts = new Dictionary<string, string?>(StringComparer.OrdinalIgnoreCase);
for (var i = 0; i < args.Length; i++)
{
    var a = args[i];
    if (!a.StartsWith("--")) continue;

    var key = a[2..];
    string? value = null;
    if (i + 1 < args.Length && !args[i + 1].StartsWith("--"))
    {
        value = args[i + 1];
        i++;
    }
    opts[key] = value;
}

if (opts.ContainsKey("help") || args.Length == 0)
{
    Console.WriteLine("""
        SynologySync — двусторонняя синхронизация папки с Synology NAS.

        Использование:
          synologysync --server https://nas.example.com --user admin --pass secret \
                    --local "C:\Files" --remote /home/Files [опции]

        Параметры:
          --server         Адрес DSM, например https://drive.example.com
          --user           Логин DSM
          --pass           Пароль DSM (или задайте переменную окружения SYNOLOGYSYNC_PASS)
          --otp            Код двухэтапной аутентификации (если включена)
          --local          Локальная папка
          --remote         Папка на NAS (File Station: /home/Files, Synology Drive: /mydrive)
          --mode           Режим API: drive или filestation (по умолчанию filestation)
          --dry-run        Только показать, что было бы сделано
          --interval       Повторять синхронизацию каждые N секунд (0 = один прогон)
          --state          Файл манифеста (по умолчанию %APPDATA%\SynologySync\state.json)
          --insecure       Доверять самоподписанному TLS-сертификату
          --verify-hash    Сверять содержимое локальных файлов по SHA-256
          --no-empty-dirs  Не синхронизировать пустые папки
          --ignore         Дополнительные маски исключений через запятую (например "*.log,build")
        """);
    return 0;
}

string? Get(string key) => opts.TryGetValue(key, out var v) ? v : null;

var server = Get("server");
var user = Get("user");
var pass = Get("pass") ?? Environment.GetEnvironmentVariable("SYNOLOGYSYNC_PASS");
var local = Get("local");
var remote = Get("remote");

if (server is null || user is null || pass is null || local is null || remote is null)
{
    Console.Error.WriteLine("Не хватает параметров. Запустите с --help.");
    return 2;
}

var dryRun = opts.ContainsKey("dry-run");
var insecure = opts.ContainsKey("insecure");
var verifyHash = opts.ContainsKey("verify-hash");
var syncEmptyDirs = !opts.ContainsKey("no-empty-dirs");
var modeArg = Get("mode");
var backend = opts.ContainsKey("drive") ||
              string.Equals(modeArg, "drive", StringComparison.OrdinalIgnoreCase) ||
              string.Equals(modeArg, "synologydrive", StringComparison.OrdinalIgnoreCase)
    ? SyncBackend.SynologyDrive
    : SyncBackend.FileStation;
var ignorePatterns = (Get("ignore") ?? "")
    .Split([',', ';'], StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries);
var interval = int.TryParse(Get("interval"), out var iv) ? iv : 0;
var otp = Get("otp");

var stateFile = Get("state") ?? Path.Combine(
    Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "SynologySync", "state.json");

using var client = SynologyClientFactory.Create(backend, server, ignoreCertificateErrors: insecure);
var store = new SyncStateStore(stateFile);
var engine = new SyncEngine(client, store, local, remote)
{
    DryRun = dryRun,
    VerifyHash = verifyHash,
    SyncEmptyFolders = syncEmptyDirs,
    IgnorePatterns = ignorePatterns
};
engine.Log += msg => Console.WriteLine($"[{DateTime.Now:HH:mm:ss}] {msg}");

try
{
    Console.WriteLine($"Вход на {server} как {user}…");
    await client.LoginAsync(user, pass, otp);
    Console.WriteLine("Вход выполнен.");
}
catch (SynologyException ex)
{
    Console.Error.WriteLine($"Ошибка входа: {ex.Message}");
    return 3;
}

if (interval <= 0)
{
    var report = await engine.RunAsync();
    Console.WriteLine();
    Console.WriteLine($"Итог: {report}");
    return report.Errors > 0 ? 1 : 0;
}

using var cts = new CancellationTokenSource();
Console.CancelKeyPress += (_, e) => { e.Cancel = true; cts.Cancel(); };

while (!cts.IsCancellationRequested)
{
    try
    {
        var report = await engine.RunAsync(cts.Token);
        Console.WriteLine($"Итог: {report}");
    }
    catch (OperationCanceledException)
    {
        break;
    }
    catch (Exception ex)
    {
        Console.Error.WriteLine($"Ошибка прогона: {ex.Message}");
    }

    try
    {
        await Task.Delay(TimeSpan.FromSeconds(interval), cts.Token);
    }
    catch (OperationCanceledException)
    {
        break;
    }
}

await client.LogoutAsync();
return 0;
