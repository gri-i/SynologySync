using System.Security.Cryptography;
using System.Text.RegularExpressions;

namespace SynologySync.Core;

/// <summary>
/// Двусторонняя синхронизация локальной папки с папкой на NAS.
/// Поддерживает файлы, пустые папки, .syncignore и проверку хешей.
/// </summary>
public sealed class SyncEngine
{
    private static readonly string[] DefaultIgnorePatterns =
    [
        "*.part",
        "~$*",
        "Thumbs.db",
        "desktop.ini",
        ".DS_Store",
        "*.tmp"
    ];

    private readonly ISynologyClient _client;
    private readonly SyncStateStore _store;
    private readonly string _localRoot;
    private readonly string _remoteRoot;

    private SyncState _state = new();

    public bool DryRun { get; set; }
    public bool VerifyHash { get; set; }
    public bool SyncEmptyFolders { get; set; } = true;
    public IReadOnlyList<string> IgnorePatterns { get; set; } = Array.Empty<string>();

    public event Action<string>? Log;

    public SyncEngine(ISynologyClient client, SyncStateStore store, string localRoot, string remoteRoot)
    {
        _client = client;
        _store = store;
        _localRoot = Path.GetFullPath(localRoot);
        _remoteRoot = "/" + remoteRoot.Trim('/');
    }

    public async Task<SyncReport> RunAsync(CancellationToken ct = default)
    {
        var report = new SyncReport();
        _state = _store.Load();

        Log?.Invoke($"Локальная папка: {_localRoot}");
        Log?.Invoke($"Папка на NAS:   {_remoteRoot}");

        var matcher = BuildIgnoreMatcher();
        var remoteItems = await _client.ListRecursiveAsync(_remoteRoot, ct, msg => Log?.Invoke(msg));

        var remoteFiles = new Dictionary<string, RemoteEntry>(StringComparer.OrdinalIgnoreCase);
        var remoteDirs = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        foreach (var f in remoteItems)
        {
            var rel = ToRelative(f.Path);
            if (rel is null || matcher.IsIgnored(rel)) continue;

            if (f.IsDir)
            {
                remoteDirs.Add(rel);
            }
            else
            {
                remoteFiles[rel] = new RemoteEntry { Size = f.Size, Mtime = f.Mtime };
                AddAncestorDirs(remoteDirs, rel);
            }
        }

        var (localFiles, localDirs) = ScanLocal(matcher);

        Log?.Invoke($"Локально файлов: {localFiles.Count}, на NAS: {remoteFiles.Count}");

        var survivingRemoteFiles = new HashSet<string>(remoteFiles.Keys, StringComparer.OrdinalIgnoreCase);
        var survivingLocalFiles = new HashSet<string>(localFiles.Keys, StringComparer.OrdinalIgnoreCase);

        // ---------- Фаза 1: создание новых папок (сверху вниз) ----------
        if (SyncEmptyFolders)
        {
            await SyncDirectoryCreationsAsync(
                localDirs, remoteDirs, localFiles, remoteFiles, report, ct);
        }

        // ---------- Фаза 2: синхронизация файлов ----------
        var fileKeys = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var k in localFiles.Keys) fileKeys.Add(k);
        foreach (var k in remoteFiles.Keys) fileKeys.Add(k);
        foreach (var (k, v) in _state.Entries)
        {
            if (!v.IsDir) fileKeys.Add(k);
        }

        foreach (var key in fileKeys.OrderBy(k => k, StringComparer.OrdinalIgnoreCase))
        {
            ct.ThrowIfCancellationRequested();

            if (matcher.IsIgnored(key))
            {
                _state.Entries.Remove(key);
                continue;
            }

            if (localDirs.Contains(key) || remoteDirs.Contains(key))
                continue;

            localFiles.TryGetValue(key, out var l);
            remoteFiles.TryGetValue(key, out var r);
            _state.Entries.TryGetValue(key, out var st);
            if (st is { IsDir: true }) st = null;

            var inLocal = l is not null;
            var inRemote = r is not null;
            var inState = st is not null;

            try
            {
                if (inLocal && inRemote)
                {
                    var localChanged = IsLocalChanged(l!, st, LocalPath(key));
                    var remoteChanged = !inState || r!.Mtime != st!.RemoteMtime;

                    if (localChanged && remoteChanged)
                    {
                        if (l!.Size == r!.Size && await IsRemoteContentIdenticalAsync(key, ct))
                        {
                            Log?.Invoke($"≡ {key} (идентичен по MD5)");
                            if (!DryRun)
                                await RecordStateAsync(key, LocalPath(key), RemotePath(key), ct);
                            report.Skipped++;
                        }
                        else
                        {
                            await ResolveConflictAsync(
                                key, l, r, report, survivingLocalFiles, survivingRemoteFiles,
                                localDirs, remoteDirs, ct);
                        }
                    }
                    else if (localChanged)
                    {
                        await UploadAsync(key, report, survivingRemoteFiles, remoteDirs, ct);
                    }
                    else if (remoteChanged)
                    {
                        await DownloadAsync(key, report, survivingLocalFiles, localDirs, ct);
                    }
                    else
                    {
                        report.Skipped++;
                    }
                }
                else if (inLocal && !inRemote)
                {
                    if (inState)
                    {
                        if (IsLocalChanged(l!, st, LocalPath(key)))
                        {
                            Log?.Invoke($"↑ {key} (удалён на NAS, но изменён локально — загружаю)");
                            await UploadAsync(key, report, survivingRemoteFiles, remoteDirs, ct);
                        }
                        else
                        {
                            await DeleteLocalAsync(key, report, survivingLocalFiles);
                        }
                    }
                    else
                    {
                        await UploadAsync(key, report, survivingRemoteFiles, remoteDirs, ct);
                    }
                }
                else if (!inLocal && inRemote)
                {
                    if (inState)
                    {
                        var remoteChanged = r!.Mtime != st!.RemoteMtime;
                        if (remoteChanged)
                        {
                            Log?.Invoke($"↓ {key} (удалён локально, но изменён на NAS — скачиваю)");
                            await DownloadAsync(key, report, survivingLocalFiles, localDirs, ct);
                        }
                        else
                        {
                            await DeleteRemoteAsync(key, report, survivingRemoteFiles, ct);
                        }
                    }
                    else
                    {
                        await DownloadAsync(key, report, survivingLocalFiles, localDirs, ct);
                    }
                }
                else if (inState)
                {
                    _state.Entries.Remove(key);
                }
            }
            catch (OperationCanceledException)
            {
                throw;
            }
            catch (Exception ex)
            {
                report.Errors++;
                var msg = $"✗ {key}: {ex.Message}";
                report.Messages.Add(msg);
                Log?.Invoke(msg);
            }
        }

        // ---------- Фаза 3: удаление пустых/удалённых папок (снизу вверх) ----------
        if (SyncEmptyFolders)
        {
            await SyncDirectoryDeletionsAsync(
                localDirs, remoteDirs, localFiles, remoteFiles,
                survivingLocalFiles, survivingRemoteFiles, matcher, report, ct);
        }

        if (!DryRun)
            _store.Save(_state);

        Log?.Invoke($"Готово. {report}");
        return report;
    }

    // --------------------------------------------------------- directories

    private async Task SyncDirectoryCreationsAsync(
        HashSet<string> localDirs,
        HashSet<string> remoteDirs,
        Dictionary<string, LocalEntry> localFiles,
        Dictionary<string, RemoteEntry> remoteFiles,
        SyncReport report,
        CancellationToken ct)
    {
        var dirKeys = new HashSet<string>(localDirs, StringComparer.OrdinalIgnoreCase);
        dirKeys.UnionWith(remoteDirs);

        foreach (var dirKey in OrderTopDown(dirKeys))
        {
            ct.ThrowIfCancellationRequested();

            if (localFiles.ContainsKey(dirKey) || remoteFiles.ContainsKey(dirKey))
            {
                report.Errors++;
                var msg = $"✗ {dirKey}: конфликт типов (файл с одной стороны, папка с другой)";
                report.Messages.Add(msg);
                Log?.Invoke(msg);
                continue;
            }

            var inLocal = localDirs.Contains(dirKey);
            var inRemote = remoteDirs.Contains(dirKey);
            var inState = _state.Entries.TryGetValue(dirKey, out var st) && st.IsDir;

            try
            {
                if (inLocal && inRemote)
                {
                    _state.Entries[dirKey] = new SyncStateEntry { IsDir = true };
                }
                else if (inLocal && !inRemote && !inState)
                {
                    var remotePath = RemotePath(dirKey);
                    if (DryRun)
                    {
                        Log?.Invoke($"📁+ на NAS {dirKey} (dry-run)");
                        report.FoldersCreated++;
                    }
                    else
                    {
                        Log?.Invoke($"📁+ на NAS {dirKey}");
                        await _client.CreateFolderAsync(
                            SynologyClient.GetParent(remotePath),
                            SynologyClient.GetName(remotePath),
                            ct);
                        remoteDirs.Add(dirKey);
                        _state.Entries[dirKey] = new SyncStateEntry { IsDir = true };
                        report.FoldersCreated++;
                    }
                }
                else if (!inLocal && inRemote && !inState)
                {
                    if (DryRun)
                    {
                        Log?.Invoke($"📁+ локально {dirKey} (dry-run)");
                        report.FoldersCreated++;
                    }
                    else
                    {
                        Log?.Invoke($"📁+ локально {dirKey}");
                        Directory.CreateDirectory(LocalPath(dirKey));
                        localDirs.Add(dirKey);
                        _state.Entries[dirKey] = new SyncStateEntry { IsDir = true };
                        report.FoldersCreated++;
                    }
                }
            }
            catch (OperationCanceledException)
            {
                throw;
            }
            catch (Exception ex)
            {
                report.Errors++;
                var msg = $"✗ папка {dirKey}: {ex.Message}";
                report.Messages.Add(msg);
                Log?.Invoke(msg);
            }
        }
    }

    private async Task SyncDirectoryDeletionsAsync(
        HashSet<string> localDirs,
        HashSet<string> remoteDirs,
        Dictionary<string, LocalEntry> localFiles,
        Dictionary<string, RemoteEntry> remoteFiles,
        HashSet<string> survivingLocalFiles,
        HashSet<string> survivingRemoteFiles,
        IgnoreMatcher matcher,
        SyncReport report,
        CancellationToken ct)
    {
        var dirKeys = new HashSet<string>(localDirs, StringComparer.OrdinalIgnoreCase);
        dirKeys.UnionWith(remoteDirs);
        foreach (var (k, v) in _state.Entries)
        {
            if (v.IsDir) dirKeys.Add(k);
        }

        foreach (var dirKey in OrderBottomUp(dirKeys))
        {
            ct.ThrowIfCancellationRequested();

            if (matcher.IsIgnored(dirKey))
            {
                _state.Entries.Remove(dirKey);
                continue;
            }

            if (localFiles.ContainsKey(dirKey) || remoteFiles.ContainsKey(dirKey))
                continue;

            var inLocal = localDirs.Contains(dirKey);
            var inRemote = remoteDirs.Contains(dirKey);
            var inState = _state.Entries.TryGetValue(dirKey, out var st) && st.IsDir;

            if (!inState) continue;

            try
            {
                if (!inLocal && !inRemote)
                {
                    _state.Entries.Remove(dirKey);
                }
                else if (inLocal && !inRemote)
                {
                    var localPath = LocalPath(dirKey);
                    var hasChildren = HasDescendant(dirKey, survivingLocalFiles, localDirs);
                    if (hasChildren)
                    {
                        // В папке появились/остались живые файлы — не удаляем её
                        _state.Entries[dirKey] = new SyncStateEntry { IsDir = true };
                        continue;
                    }

                    if (DryRun)
                    {
                        Log?.Invoke($"📁✗ локально {dirKey} (dry-run)");
                        localDirs.Remove(dirKey);
                        report.FoldersDeleted++;
                    }
                    else if (Directory.Exists(localPath) && !Directory.EnumerateFileSystemEntries(localPath).Any())
                    {
                        Log?.Invoke($"📁✗ локально {dirKey}");
                        Directory.Delete(localPath, recursive: false);
                        localDirs.Remove(dirKey);
                        _state.Entries.Remove(dirKey);
                        report.FoldersDeleted++;
                    }
                }
                else if (!inLocal && inRemote)
                {
                    var hasChildren = HasDescendant(dirKey, survivingRemoteFiles, remoteDirs);
                    if (hasChildren)
                    {
                        _state.Entries[dirKey] = new SyncStateEntry { IsDir = true };
                        continue;
                    }

                    if (DryRun)
                    {
                        Log?.Invoke($"📁✗ на NAS {dirKey} (dry-run)");
                        remoteDirs.Remove(dirKey);
                        report.FoldersDeleted++;
                    }
                    else
                    {
                        Log?.Invoke($"📁✗ на NAS {dirKey}");
                        await _client.DeleteAsync([RemotePath(dirKey)], recursive: true, ct);
                        remoteDirs.Remove(dirKey);
                        _state.Entries.Remove(dirKey);
                        report.FoldersDeleted++;
                    }
                }
            }
            catch (OperationCanceledException)
            {
                throw;
            }
            catch (Exception ex)
            {
                report.Errors++;
                var msg = $"✗ удаление папки {dirKey}: {ex.Message}";
                report.Messages.Add(msg);
                Log?.Invoke(msg);
            }
        }
    }

    // ------------------------------------------------------------- actions

    private async Task UploadAsync(
        string key,
        SyncReport report,
        HashSet<string> survivingRemoteFiles,
        HashSet<string> remoteDirs,
        CancellationToken ct)
    {
        var localPath = LocalPath(key);
        var remotePath = RemotePath(key);

        if (DryRun)
        {
            Log?.Invoke($"↑ {key} (dry-run)");
            survivingRemoteFiles.Add(key);
            AddAncestorDirs(remoteDirs, key);
            report.Uploaded++;
            return;
        }

        Log?.Invoke($"↑ {key}");
        await _client.UploadAsync(localPath, SynologyClient.GetParent(remotePath), ct);
        report.Uploaded++;

        survivingRemoteFiles.Add(key);
        RecordAncestorDirs(remoteDirs, key);
        await RecordStateAsync(key, localPath, remotePath, ct);
    }

    private async Task DownloadAsync(
        string key,
        SyncReport report,
        HashSet<string> survivingLocalFiles,
        HashSet<string> localDirs,
        CancellationToken ct)
    {
        var localPath = LocalPath(key);
        var remotePath = RemotePath(key);

        if (DryRun)
        {
            Log?.Invoke($"↓ {key} (dry-run)");
            survivingLocalFiles.Add(key);
            AddAncestorDirs(localDirs, key);
            report.Downloaded++;
            return;
        }

        Log?.Invoke($"↓ {key}");
        await _client.DownloadAsync(remotePath, localPath, ct);

        var stat = await _client.StatAsync(remotePath, ct);
        if (stat is not null)
            File.SetLastWriteTimeUtc(localPath, DateTimeOffset.FromUnixTimeSeconds(stat.Mtime).UtcDateTime);

        report.Downloaded++;
        survivingLocalFiles.Add(key);
        RecordAncestorDirs(localDirs, key);
        await RecordStateAsync(key, localPath, remotePath, ct);
    }

    private Task DeleteLocalAsync(string key, SyncReport report, HashSet<string> survivingLocalFiles)
    {
        var localPath = LocalPath(key);

        if (DryRun)
        {
            Log?.Invoke($"✗ локально {key} (dry-run)");
            survivingLocalFiles.Remove(key);
            report.DeletedLocal++;
            return Task.CompletedTask;
        }

        Log?.Invoke($"✗ локально {key}");
        if (File.Exists(localPath)) File.Delete(localPath);
        survivingLocalFiles.Remove(key);
        report.DeletedLocal++;

        _state.Entries.Remove(key);
        _store.Save(_state);
        return Task.CompletedTask;
    }

    private async Task DeleteRemoteAsync(
        string key,
        SyncReport report,
        HashSet<string> survivingRemoteFiles,
        CancellationToken ct)
    {
        var remotePath = RemotePath(key);

        if (DryRun)
        {
            Log?.Invoke($"✗ на NAS {key} (dry-run)");
            survivingRemoteFiles.Remove(key);
            report.DeletedRemote++;
            return;
        }

        Log?.Invoke($"✗ на NAS {key}");
        await _client.DeleteAsync([remotePath], recursive: true, ct);
        survivingRemoteFiles.Remove(key);
        report.DeletedRemote++;

        _state.Entries.Remove(key);
        _store.Save(_state);
    }

    private async Task ResolveConflictAsync(
        string key,
        LocalEntry local,
        RemoteEntry remote,
        SyncReport report,
        HashSet<string> survivingLocalFiles,
        HashSet<string> survivingRemoteFiles,
        HashSet<string> localDirs,
        HashSet<string> remoteDirs,
        CancellationToken ct)
    {
        report.Conflicts++;
        var localPath = LocalPath(key);
        var remotePath = RemotePath(key);

        var localTime = new DateTime(local.MtimeTicks, DateTimeKind.Utc);
        var remoteTime = DateTimeOffset.FromUnixTimeSeconds(remote.Mtime).UtcDateTime;
        var localWins = localTime >= remoteTime;

        Log?.Invoke($"⚠ конфликт {key}: локально {localTime:u}, на NAS {remoteTime:u} — побеждает {(localWins ? "локальная" : "NAS")}");

        var conflictKey = MakeConflictName(key);
        var conflictLocalPath = LocalPath(conflictKey);
        var conflictRemotePath = RemotePath(conflictKey);

        if (DryRun)
        {
            report.Messages.Add($"конфликт {key} -> {conflictKey}");
            return;
        }

        if (localWins)
        {
            await _client.DownloadAsync(remotePath, conflictLocalPath, ct);
            await _client.UploadAsync(localPath, SynologyClient.GetParent(remotePath), ct);
            await _client.UploadAsync(conflictLocalPath, SynologyClient.GetParent(conflictRemotePath), ct);
        }
        else
        {
            Directory.CreateDirectory(Path.GetDirectoryName(conflictLocalPath)!);
            File.Copy(localPath, conflictLocalPath, overwrite: true);
            await _client.DownloadAsync(remotePath, localPath, ct);
            await _client.UploadAsync(conflictLocalPath, SynologyClient.GetParent(conflictRemotePath), ct);
        }

        survivingLocalFiles.Add(conflictKey);
        survivingRemoteFiles.Add(conflictKey);
        RecordAncestorDirs(localDirs, conflictKey);
        RecordAncestorDirs(remoteDirs, conflictKey);

        await RecordStateAsync(key, localPath, remotePath, ct);
        await RecordStateAsync(conflictKey, conflictLocalPath, conflictRemotePath, ct);
    }

    private async Task RecordStateAsync(string key, string localPath, string remotePath, CancellationToken ct)
    {
        var stat = await _client.StatAsync(remotePath, ct);
        var info = new FileInfo(localPath);

        _state.Entries[key] = new SyncStateEntry
        {
            LocalSize = info.Exists ? info.Length : 0,
            LocalMtimeTicks = info.Exists ? info.LastWriteTimeUtc.Ticks : 0,
            RemoteMtime = stat?.Mtime ?? 0,
            IsDir = false,
            Hash = info.Exists ? ComputeSha256(localPath) : null
        };
    }

    // ------------------------------------------------------------- hashing

    private bool IsLocalChanged(LocalEntry l, SyncStateEntry? st, string localPath)
    {
        if (st is null) return true;
        if (l.Size != st.LocalSize) return true;

        if (VerifyHash)
        {
            if (!string.IsNullOrEmpty(st.Hash))
            {
                var hash = ComputeSha256(localPath);
                if (string.Equals(hash, st.Hash, StringComparison.OrdinalIgnoreCase))
                {
                    st.LocalMtimeTicks = l.MtimeTicks;
                    return false;
                }
                return true;
            }

            return l.MtimeTicks != st.LocalMtimeTicks;
        }

        if (l.MtimeTicks == st.LocalMtimeTicks)
            return false;

        // Время изменилось при том же размере — сверяем SHA-256, чтобы не загружать зря
        if (!string.IsNullOrEmpty(st.Hash))
        {
            var hash = ComputeSha256(localPath);
            if (string.Equals(hash, st.Hash, StringComparison.OrdinalIgnoreCase))
            {
                st.LocalMtimeTicks = l.MtimeTicks;
                return false;
            }
        }

        return true;
    }

    private async Task<bool> IsRemoteContentIdenticalAsync(string key, CancellationToken ct)
    {
        var remoteMd5 = await _client.GetMd5Async(RemotePath(key), ct);
        if (string.IsNullOrEmpty(remoteMd5))
            return false;

        var localMd5 = ComputeMd5(LocalPath(key));
        return string.Equals(remoteMd5, localMd5, StringComparison.OrdinalIgnoreCase);
    }

    private static string ComputeSha256(string path)
    {
        using var fs = File.Open(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite);
        return Convert.ToHexString(SHA256.HashData(fs)).ToLowerInvariant();
    }

    private static string ComputeMd5(string path)
    {
        using var fs = File.Open(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite);
        return Convert.ToHexString(MD5.HashData(fs)).ToLowerInvariant();
    }

    // --------------------------------------------------------------- local

    private (Dictionary<string, LocalEntry> Files, HashSet<string> Dirs) ScanLocal(IgnoreMatcher matcher)
    {
        var files = new Dictionary<string, LocalEntry>(StringComparer.OrdinalIgnoreCase);
        var dirs = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        if (!Directory.Exists(_localRoot))
        {
            Directory.CreateDirectory(_localRoot);
            return (files, dirs);
        }

        foreach (var dir in Directory.EnumerateDirectories(_localRoot, "*", SearchOption.AllDirectories))
        {
            var rel = Path.GetRelativePath(_localRoot, dir).Replace('\\', '/');
            if (string.IsNullOrEmpty(rel) || rel == "." || matcher.IsIgnored(rel))
                continue;

            dirs.Add(rel);
        }

        foreach (var file in Directory.EnumerateFiles(_localRoot, "*", SearchOption.AllDirectories))
        {
            var rel = Path.GetRelativePath(_localRoot, file).Replace('\\', '/');
            if (matcher.IsIgnored(rel)) continue;

            var info = new FileInfo(file);
            files[rel] = new LocalEntry
            {
                Size = info.Length,
                MtimeTicks = info.LastWriteTimeUtc.Ticks
            };
            AddAncestorDirs(dirs, rel);
        }

        return (files, dirs);
    }

    // -------------------------------------------------------------- ignore

    private IgnoreMatcher BuildIgnoreMatcher()
    {
        var patterns = new List<string>(DefaultIgnorePatterns);
        patterns.AddRange(IgnorePatterns);

        var syncIgnoreFile = Path.Combine(_localRoot, ".syncignore");
        if (File.Exists(syncIgnoreFile))
        {
            foreach (var raw in File.ReadAllLines(syncIgnoreFile))
            {
                var line = raw.Trim();
                if (line.Length == 0 || line.StartsWith('#')) continue;
                patterns.Add(line);
            }
        }

        return new IgnoreMatcher(patterns);
    }

    private sealed class IgnoreMatcher
    {
        private readonly List<(bool HasSlash, Regex Regex, string? Prefix)> _rules = new();

        public IgnoreMatcher(IEnumerable<string> patterns)
        {
            foreach (var raw in patterns)
            {
                var p = raw.Trim().Replace('\\', '/').Trim('/');
                if (p.Length == 0) continue;

                var hasSlash = p.Contains('/');
                var regexPattern = "^" + Regex.Escape(p)
                    .Replace(@"\*\*", ".*")
                    .Replace(@"\*", "[^/]*")
                    .Replace(@"\?", "[^/]") + "$";
                var rx = new Regex(regexPattern, RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);

                string? prefix = !p.Contains('*') && !p.Contains('?') ? p : null;
                _rules.Add((hasSlash, rx, prefix));
            }
        }

        public bool IsIgnored(string relativePath)
        {
            var segments = relativePath.Split('/');

            foreach (var (hasSlash, rx, prefix) in _rules)
            {
                if (hasSlash)
                {
                    if (rx.IsMatch(relativePath))
                        return true;
                    if (prefix is not null &&
                        relativePath.StartsWith(prefix + "/", StringComparison.OrdinalIgnoreCase))
                        return true;
                }
                else
                {
                    foreach (var seg in segments)
                    {
                        if (rx.IsMatch(seg))
                            return true;
                    }
                }
            }

            return false;
        }
    }

    // --------------------------------------------------------------- paths

    private void RecordAncestorDirs(HashSet<string> dirs, string fileKey)
    {
        var idx = fileKey.LastIndexOf('/');
        while (idx > 0)
        {
            var parent = fileKey[..idx];
            dirs.Add(parent);
            if (!_state.Entries.ContainsKey(parent))
                _state.Entries[parent] = new SyncStateEntry { IsDir = true };
            idx = parent.LastIndexOf('/');
        }
    }

    private static void AddAncestorDirs(HashSet<string> dirs, string fileKey)
    {
        var idx = fileKey.LastIndexOf('/');
        while (idx > 0)
        {
            var parent = fileKey[..idx];
            dirs.Add(parent);
            idx = parent.LastIndexOf('/');
        }
    }

    private static bool HasDescendant(
        string dirKey,
        HashSet<string> files,
        HashSet<string> dirs)
    {
        var prefix = dirKey + "/";
        return files.Any(f => f.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)) ||
               dirs.Any(d => d.StartsWith(prefix, StringComparison.OrdinalIgnoreCase));
    }

    private static IEnumerable<string> OrderTopDown(IEnumerable<string> keys) =>
        keys.OrderBy(k => k.Count(c => c == '/'))
            .ThenBy(k => k, StringComparer.OrdinalIgnoreCase);

    private static IEnumerable<string> OrderBottomUp(IEnumerable<string> keys) =>
        keys.OrderByDescending(k => k.Count(c => c == '/'))
            .ThenByDescending(k => k.Length)
            .ThenBy(k => k, StringComparer.OrdinalIgnoreCase);

    private string LocalPath(string key) =>
        Path.Combine(_localRoot, key.Replace('/', Path.DirectorySeparatorChar));

    private string RemotePath(string key) => _remoteRoot.TrimEnd('/') + "/" + key;

    private string? ToRelative(string remotePath)
    {
        var root = _remoteRoot.TrimEnd('/');
        if (!remotePath.StartsWith(root, StringComparison.OrdinalIgnoreCase)) return null;

        var rel = remotePath[root.Length..].TrimStart('/');
        return string.IsNullOrEmpty(rel) ? null : rel;
    }

    private static string MakeConflictName(string key)
    {
        var stamp = DateTime.Now.ToString("yyyyMMdd-HHmmss");
        var dir = Path.GetDirectoryName(key)?.Replace('\\', '/');
        var name = Path.GetFileNameWithoutExtension(key);
        var ext = Path.GetExtension(key);
        var file = $"{name}.conflict-{stamp}{ext}";
        return string.IsNullOrEmpty(dir) ? file : $"{dir}/{file}";
    }
}
