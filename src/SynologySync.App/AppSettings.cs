using System.IO;
using System.Text.Json;
using SynologySync.Core;

namespace SynologySync.App;

public sealed class AppSettings
{
    public string Server { get; set; } = "https://drive.example.com";
    public string User { get; set; } = "";
    public string? EncryptedPassword { get; set; }
    public bool RememberPassword { get; set; } = true;
    public string LocalFolder { get; set; } = "";
    public string RemoteFolder { get; set; } = "/mydrive";
    public SyncBackend Backend { get; set; } = SyncBackend.SynologyDrive;
    public bool AutoSync { get; set; }
    public bool AllowSelfSignedCert { get; set; }
    public bool VerifyHash { get; set; }
    public bool SyncEmptyFolders { get; set; } = true;
    public bool MinimizeToTray { get; set; } = true;
    public bool StartWithWindows { get; set; }
    public string IgnorePatterns { get; set; } = "";

    private static readonly JsonSerializerOptions Options = new()
    {
        WriteIndented = true,
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase
    };

    public static string DataDir { get; set; } = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData),
        "SynologySync");

    public static string FilePath => Path.Combine(DataDir, "settings.json");

    public static AppSettings Load()
    {
        try
        {
            if (!File.Exists(FilePath)) return new AppSettings();
            var json = File.ReadAllText(FilePath);
            return JsonSerializer.Deserialize<AppSettings>(json, Options) ?? new AppSettings();
        }
        catch
        {
            return new AppSettings();
        }
    }

    public void Save()
    {
        Directory.CreateDirectory(Path.GetDirectoryName(FilePath)!);
        var tmp = FilePath + ".tmp";
        File.WriteAllText(tmp, JsonSerializer.Serialize(this, Options));
        File.Move(tmp, FilePath, overwrite: true);
    }

    public string GetPassword() =>
        RememberPassword ? DpapiHelper.Unprotect(EncryptedPassword) : "";

    public void SetPassword(string? password)
    {
        EncryptedPassword = RememberPassword && !string.IsNullOrEmpty(password)
            ? DpapiHelper.Protect(password)
            : null;
    }

    public IReadOnlyList<string> ParseIgnorePatterns() =>
        IgnorePatterns
            .Split([',', ';', '\r', '\n'], StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries);
}
