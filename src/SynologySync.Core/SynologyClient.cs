using System.Net.Http.Headers;
using System.Text.Json;

namespace SynologySync.Core;

/// <summary>Клиент Synology File Station API (работает через HTTPS-порт DSM).</summary>
public sealed class SynologyClient : SynologyClientBase
{
    public SynologyClient(string baseUrl, bool ignoreCertificateErrors = false)
        : base(baseUrl, "FileStation", ignoreCertificateErrors)
    {
    }

    // ---------------------------------------------------------------- list

    public override async Task<List<RemoteFile>> ListAsync(string folderPath, CancellationToken ct = default)
    {
        var result = new List<RemoteFile>();
        var offset = 0;
        const int limit = 2000;

        while (true)
        {
            var url = BuildUrl("SYNO.FileStation.List", 2, "list", new()
            {
                ["folder_path"] = folderPath,
                ["offset"] = offset.ToString(),
                ["limit"] = limit.ToString(),
                ["additional"] = "[\"size\",\"time\",\"type\"]",
                ["sort_by"] = "name",
                ["sort_direction"] = "asc"
            });

            using var req = new HttpRequestMessage(HttpMethod.Get, url);
            using var doc = await SendAsync(req, ct);

            var data = doc.RootElement.GetProperty("data");
            if (!data.TryGetProperty("files", out var files) || files.ValueKind != JsonValueKind.Array)
                break;

            foreach (var f in files.EnumerateArray())
            {
                var path = f.GetProperty("path").GetString() ?? "";
                var name = f.GetProperty("name").GetString() ?? "";
                var isDir = f.TryGetProperty("isdir", out var d) && d.GetBoolean();

                long size = 0;
                long mtime = 0;

                if (f.TryGetProperty("additional", out var add))
                {
                    if (add.TryGetProperty("size", out var sz) && sz.ValueKind == JsonValueKind.Number)
                        size = sz.GetInt64();

                    if (add.TryGetProperty("time", out var t) && t.ValueKind == JsonValueKind.Object &&
                        t.TryGetProperty("mtime", out var mt) && mt.ValueKind == JsonValueKind.Number)
                        mtime = mt.GetInt64();
                }

                result.Add(new RemoteFile { Path = path, Name = name, IsDir = isDir, Size = size, Mtime = mtime });
            }

            var total = data.TryGetProperty("total", out var tot) && tot.ValueKind == JsonValueKind.Number
                ? tot.GetInt32()
                : result.Count;

            offset += limit;
            if (offset >= total || files.GetArrayLength() == 0)
                break;
        }

        return result;
    }

    /// <summary>Актуальные размер/mtime одного файла (или null, если его нет).</summary>
    public override async Task<RemoteEntry?> StatAsync(string remotePath, CancellationToken ct = default)
    {
        var parent = GetParent(remotePath);
        var name = GetName(remotePath);

        List<RemoteFile> items;
        try
        {
            items = await ListAsync(parent, ct);
        }
        catch (SynologyException ex) when (IsNotFoundException(ex))
        {
            return null;
        }

        var hit = items.FirstOrDefault(i =>
            string.Equals(i.Name, name, StringComparison.OrdinalIgnoreCase));

        return hit is null ? null : new RemoteEntry { Size = hit.Size, Mtime = hit.Mtime, IsDir = hit.IsDir };
    }

    // -------------------------------------------------------------- transfer

    public override async Task UploadAsync(string localPath, string remoteDir, CancellationToken ct = default)
    {
        var url = $"{BaseUrl}/webapi/entry.cgi?api=SYNO.FileStation.Upload&version=2&method=upload&_sid={Uri.EscapeDataString(Sid ?? "")}";

        await using var fs = File.Open(localPath, FileMode.Open, FileAccess.Read, FileShare.Read);
        using var content = new MultipartFormDataContent();
        content.Add(new StringContent(remoteDir), "path");
        content.Add(new StringContent("true"), "create_parents");
        content.Add(new StringContent("true"), "overwrite");

        var fileContent = new StreamContent(fs);
        fileContent.Headers.ContentType = new MediaTypeHeaderValue("application/octet-stream");
        content.Add(fileContent, "file", Path.GetFileName(localPath));

        using var req = new HttpRequestMessage(HttpMethod.Post, url) { Content = content };
        using var doc = await SendAsync(req, ct);
    }

    public override async Task DownloadAsync(string remotePath, string localPath, CancellationToken ct = default)
    {
        var url = BuildUrl("SYNO.FileStation.Download", 2, "download", new()
        {
            ["path"] = remotePath,
            ["mode"] = "download"
        });

        using var req = new HttpRequestMessage(HttpMethod.Get, url);
        await DownloadToFileAsync(req, localPath, ct);
    }

    // -------------------------------------------------------------- metadata

    public override async Task CreateFolderAsync(string parent, string name, CancellationToken ct = default)
    {
        var url = BuildUrl("SYNO.FileStation.CreateFolder", 2, "create", new()
        {
            ["folder_path"] = parent,
            ["name"] = name,
            ["force_parent"] = "true"
        });

        try
        {
            using var req = new HttpRequestMessage(HttpMethod.Get, url);
            using var doc = await SendAsync(req, ct);
        }
        catch (SynologyException)
        {
            var target = parent.TrimEnd('/') + "/" + name;
            var stat = await StatAsync(target, ct);
            if (stat is not { IsDir: true })
                throw;
        }
    }

    public override async Task<string?> GetMd5Async(string remotePath, CancellationToken ct = default)
    {
        string? taskId = null;
        var finished = false;
        try
        {
            var startUrl = BuildUrl("SYNO.FileStation.MD5", 2, "start", new()
            {
                ["file_path"] = remotePath
            });
            using var startReq = new HttpRequestMessage(HttpMethod.Get, startUrl);
            using var startDoc = await SendAsync(startReq, ct);

            if (!startDoc.RootElement.GetProperty("data").TryGetProperty("taskid", out var tidProp))
                return null;
            taskId = tidProp.GetString();
            if (string.IsNullOrEmpty(taskId))
                return null;

            using var timeoutCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
            timeoutCts.CancelAfter(TimeSpan.FromSeconds(15));

            while (!timeoutCts.IsCancellationRequested)
            {
                await Task.Delay(100, timeoutCts.Token);
                var statusUrl = BuildUrl("SYNO.FileStation.MD5", 2, "status", new()
                {
                    ["taskid"] = taskId
                });
                using var statusReq = new HttpRequestMessage(HttpMethod.Get, statusUrl);
                using var statusDoc = await SendAsync(statusReq, timeoutCts.Token);

                var data = statusDoc.RootElement.GetProperty("data");
                if (data.TryGetProperty("finished", out var fin) && fin.GetBoolean())
                {
                    finished = true;
                    return data.TryGetProperty("md5", out var md5) ? md5.GetString() : null;
                }
            }

            return null;
        }
        catch (OperationCanceledException) when (ct.IsCancellationRequested)
        {
            throw;
        }
        catch
        {
            return null;
        }
        finally
        {
            if (!finished && !string.IsNullOrEmpty(taskId))
            {
                try
                {
                    var stopUrl = BuildUrl("SYNO.FileStation.MD5", 2, "stop", new()
                    {
                        ["taskid"] = taskId
                    });
                    using var stopReq = new HttpRequestMessage(HttpMethod.Get, stopUrl);
                    using var stopDoc = await SendAsync(stopReq, CancellationToken.None);
                }
                catch
                {
                    // best-effort cleanup
                }
            }
        }
    }

    public override async Task DeleteAsync(IEnumerable<string> paths, bool recursive = true, CancellationToken ct = default)
    {
        var url = BuildUrl("SYNO.FileStation.Delete", 2, "delete", new()
        {
            ["path"] = JsonSerializer.Serialize(paths.ToArray()),
            ["recursive"] = recursive ? "true" : "false"
        });

        using var req = new HttpRequestMessage(HttpMethod.Get, url);
        using var doc = await SendAsync(req, ct);
    }

    public async Task RenameAsync(string path, string newName, CancellationToken ct = default)
    {
        var url = BuildUrl("SYNO.FileStation.Rename", 2, "rename", new()
        {
            ["path"] = path,
            ["name"] = newName
        });

        using var req = new HttpRequestMessage(HttpMethod.Get, url);
        using var doc = await SendAsync(req, ct);
    }

    // ---------------------------------------------------------------- utils

    public static string GetParent(string path)
    {
        var idx = path.TrimEnd('/').LastIndexOf('/');
        return idx <= 0 ? "/" : path[..idx];
    }

    public static string GetName(string path)
    {
        var trimmed = path.TrimEnd('/');
        var idx = trimmed.LastIndexOf('/');
        return idx < 0 ? trimmed : trimmed[(idx + 1)..];
    }
}
