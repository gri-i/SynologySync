namespace SynologySync.Core;

/// <summary>Минимальный контракт, нужный движку синхронизации (позволяет подменять NAS в тестах).</summary>
public interface ISynologyClient
{
    Task<List<RemoteFile>> ListRecursiveAsync(string rootPath, CancellationToken ct = default, Action<string>? progress = null);
    Task<RemoteEntry?> StatAsync(string remotePath, CancellationToken ct = default);
    Task UploadAsync(string localPath, string remoteDir, CancellationToken ct = default);
    Task DownloadAsync(string remotePath, string localPath, CancellationToken ct = default);
    Task CreateFolderAsync(string parent, string name, CancellationToken ct = default);
    Task DeleteAsync(IEnumerable<string> paths, bool recursive = true, CancellationToken ct = default);
    Task<string?> GetMd5Async(string remotePath, CancellationToken ct = default) => Task.FromResult<string?>(null);
}

/// <summary>Расширенный контракт реального HTTP-клиента (File Station или Synology Drive).</summary>
public interface ISynologyAuthClient : ISynologyClient, IDisposable
{
    string BaseUrl { get; }
    bool IsAuthenticated { get; }
    Task LoginAsync(string user, string password, string? otpCode = null, CancellationToken ct = default);
    Task LogoutAsync(CancellationToken ct = default);
    Task<List<RemoteFile>> ListAsync(string folderPath, CancellationToken ct = default);
}

public static class SynologyClientFactory
{
    public static ISynologyAuthClient Create(
        SyncBackend backend,
        string baseUrl,
        bool ignoreCertificateErrors = false) =>
        backend switch
        {
            SyncBackend.SynologyDrive => new SynologyDriveClient(baseUrl, ignoreCertificateErrors),
            _ => new SynologyClient(baseUrl, ignoreCertificateErrors)
        };
}
