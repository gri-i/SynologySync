using System.Net.Http.Headers;
using System.Text.Json;

namespace SynologySync.Core;

/// <summary>
/// Клиент Synology Drive API (SYNO.SynologyDrive.Files).
/// Работает через HTTPS-порт Synology Drive (например 443) и не требует прав на File Station.
/// Корневые пути: /mydrive (личный диск) или /team-folders/&lt;имя&gt; (командные папки).
/// </summary>
public sealed class SynologyDriveClient : SynologyClientBase
{
    private sealed record DriveNodeInfo(RemoteEntry Entry, string FileId, long Revisions, string? Hash);

    public SynologyDriveClient(string baseUrl, bool ignoreCertificateErrors = false)
        : base(baseUrl, "SynologyDrive", ignoreCertificateErrors)
    {
    }

    protected override bool IsNotFoundException(SynologyException ex) =>
        ex.Code is 400 or 1002 or 1003;

    // ---------------------------------------------------------------- list

    public override async Task<List<RemoteFile>> ListAsync(string folderPath, CancellationToken ct = default)
    {
        var normalized = NormalizePath(folderPath);

        if (normalized == "/")
        {
            return
            [
                new RemoteFile { Path = "/mydrive", Name = "mydrive", IsDir = true },
                new RemoteFile { Path = "/team-folders", Name = "team-folders", IsDir = true }
            ];
        }

        if (normalized.Equals("/team-folders", StringComparison.OrdinalIgnoreCase))
            return await ListTeamFoldersAsync(ct);

        var result = new List<RemoteFile>();
        var offset = 0;
        const int limit = 1000;

        while (true)
        {
            var url = BuildUrl("SYNO.SynologyDrive.Files", 2, "list", new()
            {
                ["path"] = normalized,
                ["filter"] = "{}",
                ["sort_direction"] = "asc",
                ["sort_by"] = "name",
                ["offset"] = offset.ToString(),
                ["limit"] = limit.ToString()
            });

            using var req = new HttpRequestMessage(HttpMethod.Get, url);
            using var doc = await SendAsync(req, ct);

            var data = doc.RootElement.GetProperty("data");
            if (!TryGetArray(data, "items", "files", out var items))
                break;

            foreach (var item in items.EnumerateArray())
            {
                var name = item.TryGetProperty("name", out var n) ? n.GetString() ?? "" : "";
                if (string.IsNullOrEmpty(name)) continue;

                var isDir = ParseIsDir(item);
                var size = isDir ? 0 : ReadLong(item, "size");
                var mtime = NormalizeUnixSeconds(
                    ReadFirstLong(item, "mtime", "modified_time", "change_time", "sync_time"));

                result.Add(new RemoteFile
                {
                    Path = normalized.TrimEnd('/') + "/" + name,
                    Name = name,
                    IsDir = isDir,
                    Size = size,
                    Mtime = mtime
                });
            }

            var total = data.TryGetProperty("total", out var tot) && tot.ValueKind == JsonValueKind.Number
                ? tot.GetInt32()
                : result.Count;

            offset += limit;
            if (offset >= total || items.GetArrayLength() == 0)
                break;
        }

        return result;
    }

    private async Task<List<RemoteFile>> ListTeamFoldersAsync(CancellationToken ct)
    {
        var result = new List<RemoteFile>();
        var offset = 0;
        const int limit = 1000;

        while (true)
        {
            var url = BuildUrl("SYNO.SynologyDrive.TeamFolders", 1, "list", new()
            {
                ["filter"] = "{}",
                ["sort_direction"] = "asc",
                ["sort_by"] = "owner",
                ["offset"] = offset.ToString(),
                ["limit"] = limit.ToString()
            });

            using var req = new HttpRequestMessage(HttpMethod.Get, url);
            using var doc = await SendAsync(req, ct);

            var data = doc.RootElement.GetProperty("data");
            if (!TryGetArray(data, "items", "files", out var items))
                break;

            foreach (var item in items.EnumerateArray())
            {
                var name = item.TryGetProperty("name", out var n) ? n.GetString() ?? "" : "";
                if (string.IsNullOrEmpty(name)) continue;

                result.Add(new RemoteFile
                {
                    Path = "/team-folders/" + name,
                    Name = name,
                    IsDir = true
                });
            }

            var total = data.TryGetProperty("total", out var tot) && tot.ValueKind == JsonValueKind.Number
                ? tot.GetInt32()
                : result.Count;

            offset += limit;
            if (offset >= total || items.GetArrayLength() == 0)
                break;
        }

        return result;
    }

    public override async Task<RemoteEntry?> StatAsync(string remotePath, CancellationToken ct = default)
    {
        var node = await GetNodeInfoAsync(remotePath, ct);
        return node?.Entry;
    }

    public override async Task<string?> GetMd5Async(string remotePath, CancellationToken ct = default)
    {
        var node = await GetNodeInfoAsync(remotePath, ct);
        if (node?.Hash is { Length: 32 } h)
            return h;
        return null;
    }

    private async Task<DriveNodeInfo?> GetNodeInfoAsync(string remotePath, CancellationToken ct)
    {
        var normalized = NormalizePath(remotePath);
        var url = $"{BaseUrl}/webapi/entry.cgi?_sid={Uri.EscapeDataString(Sid ?? "")}";
        var form = new Dictionary<string, string>
        {
            ["api"] = "SYNO.SynologyDrive.Files",
            ["version"] = "3",
            ["method"] = "get",
            ["path"] = normalized
        };

        try
        {
            using var req = new HttpRequestMessage(HttpMethod.Post, url)
            {
                Content = new FormUrlEncodedContent(form)
            };
            using var doc = await SendAsync(req, ct);
            var data = doc.RootElement.GetProperty("data");

            var isDir = ParseIsDir(data);
            var size = isDir ? 0 : ReadLong(data, "size");
            var mtime = NormalizeUnixSeconds(
                ReadFirstLong(data, "mtime", "modified_time", "change_time", "sync_time"));
            var fileId = ReadStringOrNumber(data, "file_id") ?? "";
            var revisions = ReadLong(data, "revisions");
            var hash = ReadStringOrNumber(data, "hash") ?? ReadStringOrNumber(data, "md5");

            return new DriveNodeInfo(
                new RemoteEntry { Size = size, Mtime = mtime, IsDir = isDir },
                fileId,
                revisions,
                hash);
        }
        catch (SynologyException ex) when (IsNotFoundException(ex))
        {
            return null;
        }
    }

    // -------------------------------------------------------------- transfer

    public override async Task UploadAsync(string localPath, string remoteDir, CancellationToken ct = default)
    {
        var normalizedDir = NormalizePath(remoteDir);
        try
        {
            await UploadCoreAsync(localPath, normalizedDir, ct);
        }
        catch (SynologyException ex) when (IsNotFoundException(ex))
        {
            await EnsureFolderExistsAsync(normalizedDir, ct);
            await UploadCoreAsync(localPath, normalizedDir, ct);
        }
    }

    private async Task UploadCoreAsync(string localPath, string remoteDir, CancellationToken ct)
    {
        var fileName = Path.GetFileName(localPath);
        var fullRemotePath = remoteDir.TrimEnd('/') + "/" + fileName;

        var url = BuildUrl("SYNO.SynologyDrive.Files", 2, "upload", new()
        {
            ["path"] = fullRemotePath,
            ["type"] = "file",
            ["conflict_action"] = "version"
        });

        await using var fs = File.Open(localPath, FileMode.Open, FileAccess.Read, FileShare.Read);
        using var content = new MultipartFormDataContent();
        var fileContent = new StreamContent(fs);
        fileContent.Headers.ContentType = new MediaTypeHeaderValue("application/octet-stream");
        content.Add(fileContent, "file", fileName);

        using var req = new HttpRequestMessage(HttpMethod.Post, url) { Content = content };
        using var doc = await SendAsync(req, ct);
    }

    public override async Task DownloadAsync(string remotePath, string localPath, CancellationToken ct = default)
    {
        var node = await GetNodeInfoAsync(remotePath, ct)
                   ?? throw new SynologyException(1002, SynologyException.ErrorText(1002));

        var fileName = SynologyClient.GetName(remotePath);
        var filesJson = JsonSerializer.Serialize(new[] { $"id:{node.FileId}" });

        var url = BuildUrl(
            "SYNO.SynologyDrive.Files",
            2,
            "download",
            new()
            {
                ["files"] = filesJson,
                ["force_download"] = "true",
                ["json_error"] = "true"
            },
            endpoint: $"entry.cgi/{Uri.EscapeDataString(fileName)}");

        using var req = new HttpRequestMessage(HttpMethod.Get, url);
        await DownloadToFileAsync(req, localPath, ct);
    }

    // -------------------------------------------------------------- metadata

    public override async Task CreateFolderAsync(string parent, string name, CancellationToken ct = default)
    {
        var normalizedParent = NormalizePath(parent);
        var target = normalizedParent.TrimEnd('/') + "/" + name;

        var existing = await StatAsync(target, ct);
        if (existing is { IsDir: true })
            return;

        await EnsureFolderExistsAsync(normalizedParent, ct);

        var url = BuildUrl("SYNO.SynologyDrive.Files", 2, "create", new()
        {
            ["path"] = target,
            ["type"] = "folder",
            ["conflict_action"] = "autorename"
        });

        using var req = new HttpRequestMessage(HttpMethod.Put, url);
        using var doc = await SendAsync(req, ct);
    }

    private async Task EnsureFolderExistsAsync(string folderPath, CancellationToken ct)
    {
        var normalized = NormalizePath(folderPath);
        if (IsDriveRoot(normalized))
            return;

        var stat = await StatAsync(normalized, ct);
        if (stat is { IsDir: true })
            return;

        var parent = SynologyClient.GetParent(normalized);
        var name = SynologyClient.GetName(normalized);
        await CreateFolderAsync(parent, name, ct);
    }

    public override async Task DeleteAsync(IEnumerable<string> paths, bool recursive = true, CancellationToken ct = default)
    {
        foreach (var path in paths)
        {
            var node = await GetNodeInfoAsync(path, ct);
            if (node is null) continue;

            var url = $"{BaseUrl}/webapi/entry.cgi?_sid={Uri.EscapeDataString(Sid ?? "")}";
            var form = new Dictionary<string, string>
            {
                ["api"] = "SYNO.SynologyDrive.Files",
                ["version"] = "2",
                ["method"] = "delete",
                ["files"] = JsonSerializer.Serialize(new[] { $"id:{node.FileId}" }),
                ["permanent"] = "false",
                ["revisions"] = node.Revisions.ToString()
            };

            using var req = new HttpRequestMessage(HttpMethod.Post, url)
            {
                Content = new FormUrlEncodedContent(form)
            };
            using var doc = await SendAsync(req, ct);

            if (doc.RootElement.TryGetProperty("data", out var data) &&
                data.TryGetProperty("async_task_id", out var tidProp) &&
                tidProp.GetString() is { Length: > 0 } taskId)
            {
                await WaitForTaskAsync(taskId, ct);
            }
        }
    }

    private async Task WaitForTaskAsync(string taskId, CancellationToken ct)
    {
        using var timeoutCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        timeoutCts.CancelAfter(TimeSpan.FromSeconds(15));

        while (!timeoutCts.IsCancellationRequested)
        {
            var compound = JsonSerializer.Serialize(new[]
            {
                new { api = "SYNO.SynologyDrive.Tasks", method = "get", version = 1, task_id = taskId }
            });

            var url = $"{BaseUrl}/webapi/entry.cgi?_sid={Uri.EscapeDataString(Sid ?? "")}";
            var form = new Dictionary<string, string>
            {
                ["api"] = "SYNO.Entry.Request",
                ["version"] = "1",
                ["method"] = "request",
                ["mode"] = "parallel",
                ["stop_when_error"] = "false",
                ["compound"] = compound
            };

            using var req = new HttpRequestMessage(HttpMethod.Post, url)
            {
                Content = new FormUrlEncodedContent(form)
            };
            using var doc = await SendAsync(req, timeoutCts.Token);

            if (doc.RootElement.TryGetProperty("data", out var data) &&
                data.TryGetProperty("result", out var results) &&
                results.ValueKind == JsonValueKind.Array &&
                results.GetArrayLength() > 0)
            {
                var first = results[0];
                if (first.TryGetProperty("data", out var tdata) &&
                    tdata.TryGetProperty("finished", out var fin) &&
                    fin.GetBoolean())
                {
                    return;
                }

                if (first.TryGetProperty("success", out var ok) && !ok.GetBoolean())
                    return;
            }

            await Task.Delay(150, timeoutCts.Token);
        }
    }

    // ---------------------------------------------------------------- utils

    private static string NormalizePath(string path)
    {
        var p = "/" + path.Trim().Trim('/');
        return p == "/" ? "/" : p;
    }

    private static bool IsDriveRoot(string normalizedPath)
    {
        if (normalizedPath == "/" ||
            normalizedPath.Equals("/mydrive", StringComparison.OrdinalIgnoreCase) ||
            normalizedPath.Equals("/team-folders", StringComparison.OrdinalIgnoreCase))
            return true;

        // /team-folders/<TeamFolderName> также является корнем командной папки
        var parts = normalizedPath.Trim('/').Split('/');
        return parts.Length == 2 && parts[0].Equals("team-folders", StringComparison.OrdinalIgnoreCase);
    }

    private static bool ParseIsDir(JsonElement el)
    {
        if (el.TryGetProperty("isdir", out var d) && d.ValueKind is JsonValueKind.True or JsonValueKind.False)
            return d.GetBoolean();

        if (el.TryGetProperty("type", out var t) && t.ValueKind == JsonValueKind.String)
        {
            var s = t.GetString();
            if (string.Equals(s, "dir", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(s, "folder", StringComparison.OrdinalIgnoreCase))
                return true;
        }

        if (el.TryGetProperty("content_type", out var ct) && ct.ValueKind == JsonValueKind.String &&
            string.Equals(ct.GetString(), "dir", StringComparison.OrdinalIgnoreCase))
            return true;

        return false;
    }

    private static bool TryGetArray(JsonElement obj, string name1, string name2, out JsonElement array)
    {
        if (obj.TryGetProperty(name1, out array) && array.ValueKind == JsonValueKind.Array)
            return true;
        if (obj.TryGetProperty(name2, out array) && array.ValueKind == JsonValueKind.Array)
            return true;
        array = default;
        return false;
    }

    private static long ReadLong(JsonElement el, string prop)
    {
        if (!el.TryGetProperty(prop, out var v)) return 0;
        if (v.ValueKind == JsonValueKind.Number && v.TryGetInt64(out var n)) return n;
        if (v.ValueKind == JsonValueKind.String && long.TryParse(v.GetString(), out var s)) return s;
        return 0;
    }

    private static long ReadFirstLong(JsonElement el, params string[] props)
    {
        foreach (var p in props)
        {
            var val = ReadLong(el, p);
            if (val > 0) return val;
        }
        return 0;
    }

    private static long NormalizeUnixSeconds(long ts) =>
        ts > 10_000_000_000L ? ts / 1000 : ts;

    private static string? ReadStringOrNumber(JsonElement el, string prop)
    {
        if (!el.TryGetProperty(prop, out var v)) return null;
        return v.ValueKind switch
        {
            JsonValueKind.String => v.GetString(),
            JsonValueKind.Number => v.GetRawText(),
            _ => null
        };
    }
}
