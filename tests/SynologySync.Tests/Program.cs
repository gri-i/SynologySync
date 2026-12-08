using System.Net;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using SynologySync.Core;

var failures = 0;
var passed = 0;

void Check(bool ok, string name)
{
    if (ok)
    {
        passed++;
        Console.WriteLine($"  PASS  {name}");
    }
    else
    {
        failures++;
        Console.WriteLine($"  FAIL  {name}");
    }
}

// ---------------------------------------------------------------- сценарии

Console.WriteLine("1. Новый локальный файл загружается на NAS");
{
    using var env = new Env();
    env.WriteLocal("docs/a.txt", "hello");
    var r = await env.Sync();
    Check(r.Uploaded == 1, "загружен 1 файл");
    Check(env.Nas.Get("/home/docs/a.txt") == "hello", "содержимое на NAS верное");
}

Console.WriteLine("2. Новый файл с NAS скачивается локально");
{
    using var env = new Env();
    env.Nas.Put("/home/docs/b.txt", "from nas", DateTimeOffset.UtcNow.ToUnixTimeSeconds());
    var r = await env.Sync();
    Check(r.Downloaded == 1, "скачан 1 файл");
    Check(env.ReadLocal("docs/b.txt") == "from nas", "содержимое локально верное");
}

Console.WriteLine("3. Повторный прогон без изменений ничего не делает");
{
    using var env = new Env();
    env.WriteLocal("a.txt", "x");
    await env.Sync();
    var r = await env.Sync();
    Check(r.Uploaded == 0 && r.Downloaded == 0 && r.DeletedLocal == 0 && r.DeletedRemote == 0,
        "нет операций");
    Check(r.Skipped >= 1, "файл пропущен как неизменённый");
}

Console.WriteLine("4. Изменение локального файла уезжает на NAS");
{
    using var env = new Env();
    env.WriteLocal("a.txt", "v1");
    await env.Sync();
    env.WriteLocal("a.txt", "v2-changed");
    var r = await env.Sync();
    Check(r.Uploaded == 1, "загружен изменённый файл");
    Check(env.Nas.Get("/home/a.txt") == "v2-changed", "на NAS новая версия");
}

Console.WriteLine("5. Изменение на NAS приезжает локально");
{
    using var env = new Env();
    env.WriteLocal("a.txt", "v1");
    await env.Sync();
    env.Nas.Put("/home/a.txt", "remote-changed", DateTimeOffset.UtcNow.ToUnixTimeSeconds() + 60);
    var r = await env.Sync();
    Check(r.Downloaded == 1, "скачан изменённый файл");
    Check(env.ReadLocal("a.txt") == "remote-changed", "локально новая версия");
}

Console.WriteLine("6. Конфликт: побеждает более новая версия, старая сохраняется копией");
{
    using var env = new Env();
    env.WriteLocal("a.txt", "base");
    await env.Sync();

    var baseTime = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
    env.WriteLocal("a.txt", "local-edit");
    env.Nas.Put("/home/a.txt", "remote-edit", baseTime + 120);

    var r = await env.Sync();

    Check(r.Conflicts == 1, "зафиксирован 1 конфликт");
    Check(env.ReadLocal("a.txt") == "remote-edit", "победила версия с NAS");
    var conflicts = Directory.GetFiles(env.Local, "*.conflict-*", SearchOption.AllDirectories);
    Check(conflicts.Length == 1, "создана конфликтная копия");
    Check(File.ReadAllText(conflicts[0]) == "local-edit", "в копии проигравшая локальная версия");
}

Console.WriteLine("7. Удаление локально удаляет на NAS");
{
    using var env = new Env();
    env.WriteLocal("a.txt", "x");
    await env.Sync();
    File.Delete(Path.Combine(env.Local, "a.txt"));
    var r = await env.Sync();
    Check(r.DeletedRemote == 1, "удалён на NAS");
    Check(!env.Nas.Has("/home/a.txt"), "файла на NAS нет");
}

Console.WriteLine("8. Удаление на NAS удаляет локально");
{
    using var env = new Env();
    env.WriteLocal("a.txt", "x");
    await env.Sync();
    env.Nas.Remove("/home/a.txt");
    var r = await env.Sync();
    Check(r.DeletedLocal == 1, "удалён локально");
    Check(!File.Exists(Path.Combine(env.Local, "a.txt")), "файла локально нет");
}

Console.WriteLine("9. Пустые папки синхронизируются в обе стороны");
{
    using var env = new Env();
    Directory.CreateDirectory(Path.Combine(env.Local, "empty_local", "nested"));
    await env.Nas.CreateFolderAsync("/home", "empty_remote");
    var r = await env.Sync();
    Check(r.Uploaded == 0 && r.Downloaded == 0, "файлы не передавались");
    Check(r.FoldersCreated == 3, "созданы 3 папки");
    Check(env.Nas.HasDir("/home/empty_local/nested"), "вложенная папка создана на NAS");
    Check(Directory.Exists(Path.Combine(env.Local, "empty_remote")), "удалённая папка создана локально");
}

Console.WriteLine("10. Удаление пустых папок переносится в обе стороны");
{
    using var env = new Env();
    Directory.CreateDirectory(Path.Combine(env.Local, "dir_a"));
    await env.Nas.CreateFolderAsync("/home", "dir_b");
    await env.Sync();

    Directory.Delete(Path.Combine(env.Local, "dir_a"));
    env.Nas.RemoveDir("/home/dir_b");
    var r = await env.Sync();

    Check(r.FoldersDeleted == 2, "удалены 2 пустые папки");
    Check(!env.Nas.HasDir("/home/dir_a"), "dir_a удалена на NAS");
    Check(!Directory.Exists(Path.Combine(env.Local, "dir_b")), "dir_b удалена локально");
}

Console.WriteLine("11. Удаление папки локально не теряет новый файл на NAS внутри неё");
{
    using var env = new Env();
    env.WriteLocal("proj/old.txt", "old");
    await env.Sync();

    Directory.Delete(Path.Combine(env.Local, "proj"), recursive: true);
    env.Nas.Put("/home/proj/new.txt", "brand-new", DateTimeOffset.UtcNow.ToUnixTimeSeconds() + 60);

    var r = await env.Sync();
    Check(r.DeletedRemote == 1, "old.txt удалён на NAS");
    Check(r.Downloaded == 1, "new.txt скачан локально");
    Check(env.ReadLocal("proj/new.txt") == "brand-new", "новый файл с NAS сохранён");
    Check(env.Nas.HasDir("/home/proj"), "папка proj не удалена");
}

Console.WriteLine("12. Смена времени без изменения содержимого не вызывает повторную загрузку");
{
    using var env = new Env();
    env.WriteLocal("same.txt", "unchanged-body");
    await env.Sync();

    var path = Path.Combine(env.Local, "same.txt");
    File.SetLastWriteTimeUtc(path, File.GetLastWriteTimeUtc(path).AddMinutes(5));

    var r = await env.Sync();
    Check(r.Uploaded == 0, "файл не загружен повторно");
    Check(r.Skipped >= 1, "файл пропущен по хешу");
}

Console.WriteLine("13. VerifyHash находит правку при том же размере и времени");
{
    using var env = new Env();
    env.Engine.VerifyHash = true;
    env.WriteLocal("sneaky.txt", "aaaa");
    await env.Sync();

    var path = Path.Combine(env.Local, "sneaky.txt");
    var origMtime = File.GetLastWriteTimeUtc(path);
    File.WriteAllText(path, "bbbb");
    File.SetLastWriteTimeUtc(path, origMtime);

    var r = await env.Sync();
    Check(r.Uploaded == 1, "изменение по SHA-256 обнаружено и загружено");
    Check(env.Nas.Get("/home/sneaky.txt") == "bbbb", "на NAS обновлённое содержимое");
}

Console.WriteLine("14. Одинаковые файлы с обеих сторон без state не создают конфликт (MD5)");
{
    using var env = new Env();
    env.WriteLocal("both.txt", "identical-bytes");
    env.Nas.Put("/home/both.txt", "identical-bytes", DateTimeOffset.UtcNow.ToUnixTimeSeconds() + 300);

    var r = await env.Sync();
    Check(r.Conflicts == 0, "ложный конфликт не создан");
    Check(r.Skipped >= 1, "файл засчитан как совпавший");
    var conflicts = Directory.GetFiles(env.Local, "*.conflict-*", SearchOption.AllDirectories);
    Check(conflicts.Length == 0, "конфликтных копий нет");
}

Console.WriteLine("15. .syncignore и IgnorePatterns пропускают файлы и папки");
{
    using var env = new Env();
    env.Engine.IgnorePatterns = ["*.log"];
    env.WriteLocal(".syncignore", "secret/\n");
    env.WriteLocal("keep.txt", "ok");
    env.WriteLocal("debug.log", "ignored");
    env.WriteLocal("secret/key.txt", "ignored");

    var r = await env.Sync();
    Check(r.Uploaded == 2, "загружены только keep.txt и .syncignore");
    Check(!env.Nas.Has("/home/debug.log"), "*.log проигнорирован");
    Check(!env.Nas.Has("/home/secret/key.txt"), "папка secret/ проигнорирована");
}

Console.WriteLine("16. SynologyDriveClient синхронизирует файлы и пустые папки по HTTP");
{
    var tmpRoot = Path.Combine(Path.GetTempPath(), "dsync-drv-" + Guid.NewGuid().ToString("N")[..8]);
    var localDir = Path.Combine(tmpRoot, "local");
    var nasDir = Path.Combine(tmpRoot, "nas");
    var stateDir = Path.Combine(tmpRoot, "state");
    Directory.CreateDirectory(Path.Combine(localDir, "empty_drive_dir"));
    Directory.CreateDirectory(Path.Combine(nasDir, "mydrive", "remote_dir"));
    File.WriteAllText(Path.Combine(localDir, "up.txt"), "to-drive");
    File.WriteAllText(Path.Combine(nasDir, "mydrive", "remote_dir", "down.txt"), "from-drive");

    using var server = new MockDriveHttpServer(nasDir);
    using var driveClient = new SynologyDriveClient(server.BaseUrl);
    await driveClient.LoginAsync("user1", "pass1");

    var engine = new SyncEngine(driveClient, new SyncStateStore(Path.Combine(stateDir, "state.json")), localDir, "/mydrive");
    engine.Log += m => Console.WriteLine($"        · {m}");
    var r = await engine.RunAsync();

    Check(server.LastLoginSession == "SynologyDrive", "сессия авторизации SynologyDrive");
    Check(r.Uploaded == 1 && r.Downloaded == 1, "1 файл загружен и 1 скачан");
    Check(r.FoldersCreated == 2, "созданы 2 папки в обе стороны");
    Check(File.Exists(Path.Combine(localDir, "remote_dir", "down.txt")), "файл с Drive скачан локально");
    Check(File.ReadAllText(Path.Combine(nasDir, "mydrive", "up.txt")) == "to-drive", "файл загружен на Drive");
    Check(Directory.Exists(Path.Combine(nasDir, "mydrive", "empty_drive_dir")), "пустая папка создана на Drive");

    // Проверяем удаление файла и пустой папки через SynologyDriveClient
    File.Delete(Path.Combine(localDir, "up.txt"));
    Directory.Delete(Path.Combine(localDir, "empty_drive_dir"));
    var r2 = await engine.RunAsync();
    Check(r2.DeletedRemote == 1 && r2.FoldersDeleted == 1, "удаление файла и пустой папки на Drive");
    Check(!File.Exists(Path.Combine(nasDir, "mydrive", "up.txt")), "файл удалён на Drive");
    Check(!Directory.Exists(Path.Combine(nasDir, "mydrive", "empty_drive_dir")), "папка удалена на Drive");

    await driveClient.LogoutAsync();
    try { Directory.Delete(tmpRoot, true); } catch { }
}

Console.WriteLine();
Console.WriteLine($"Итого: {passed} passed, {failures} failed");
return failures == 0 ? 0 : 1;

// ------------------------------------------------------------------ helpers

sealed class Env : IDisposable
{
    public string Local { get; }
    public FakeNas Nas { get; } = new("/home");
    public SyncEngine Engine { get; }
    private readonly string _stateDir;

    public Env()
    {
        Local = Path.Combine(Path.GetTempPath(), "dsync-" + Guid.NewGuid().ToString("N")[..8]);
        Directory.CreateDirectory(Local);

        _stateDir = Path.Combine(Path.GetTempPath(), "dsync-state-" + Guid.NewGuid().ToString("N")[..8]);
        Directory.CreateDirectory(_stateDir);

        Engine = new SyncEngine(Nas, new SyncStateStore(Path.Combine(_stateDir, "state.json")), Local, "/home");
        Engine.Log += m => Console.WriteLine($"        · {m}");
    }

    public void WriteLocal(string rel, string content)
    {
        var path = Path.Combine(Local, rel.Replace('/', Path.DirectorySeparatorChar));
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        File.WriteAllText(path, content);
    }

    public string? ReadLocal(string rel)
    {
        var path = Path.Combine(Local, rel.Replace('/', Path.DirectorySeparatorChar));
        return File.Exists(path) ? File.ReadAllText(path) : null;
    }

    public Task<SyncReport> Sync() => Engine.RunAsync();

    public void Dispose()
    {
        try { Directory.Delete(Local, true); } catch { }
        try { Directory.Delete(_stateDir, true); } catch { }
    }
}

sealed class FakeNas : ISynologyClient
{
    private readonly Dictionary<string, (byte[] Data, long Mtime)> _files = new(StringComparer.OrdinalIgnoreCase);
    private readonly HashSet<string> _dirs = new(StringComparer.OrdinalIgnoreCase);

    public FakeNas(string root) => Root = root.TrimEnd('/');

    public string Root { get; }

    public void Put(string path, string content, long mtime)
    {
        _files[path] = (Encoding.UTF8.GetBytes(content), mtime);
        AddParentDirs(path);
    }

    public string? Get(string path) =>
        _files.TryGetValue(path, out var f) ? Encoding.UTF8.GetString(f.Data) : null;

    public bool Has(string path) => _files.ContainsKey(path);

    public bool HasDir(string path) => _dirs.Contains(path.TrimEnd('/'));

    public void Remove(string path) => _files.Remove(path);

    public void RemoveDir(string path)
    {
        var p = path.TrimEnd('/');
        var prefix = p + "/";
        _dirs.RemoveWhere(d => d.Equals(p, StringComparison.OrdinalIgnoreCase) ||
                               d.StartsWith(prefix, StringComparison.OrdinalIgnoreCase));
        foreach (var k in _files.Keys.Where(k => k.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)).ToList())
            _files.Remove(k);
    }

    private void AddParentDirs(string path)
    {
        var cur = SynologyClient.GetParent(path);
        while (cur.Length > Root.Length && cur.StartsWith(Root + "/", StringComparison.OrdinalIgnoreCase))
        {
            _dirs.Add(cur);
            cur = SynologyClient.GetParent(cur);
        }
    }

    public Task<List<RemoteFile>> ListRecursiveAsync(string rootPath, CancellationToken ct = default, Action<string>? progress = null)
    {
        var prefix = rootPath.TrimEnd('/') + "/";
        var list = new List<RemoteFile>();

        foreach (var d in _dirs.Where(d => d.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)))
        {
            list.Add(new RemoteFile
            {
                Path = d,
                Name = d.Split('/')[^1],
                IsDir = true
            });
        }

        foreach (var kv in _files.Where(kv => kv.Key.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)))
        {
            list.Add(new RemoteFile
            {
                Path = kv.Key,
                Name = kv.Key.Split('/')[^1],
                IsDir = false,
                Size = kv.Value.Data.Length,
                Mtime = kv.Value.Mtime
            });
        }

        return Task.FromResult(list);
    }

    public Task<RemoteEntry?> StatAsync(string remotePath, CancellationToken ct = default)
    {
        if (_files.TryGetValue(remotePath, out var f))
        {
            return Task.FromResult<RemoteEntry?>(new RemoteEntry
            {
                Size = f.Data.Length,
                Mtime = f.Mtime,
                IsDir = false
            });
        }

        if (_dirs.Contains(remotePath.TrimEnd('/')))
        {
            return Task.FromResult<RemoteEntry?>(new RemoteEntry { IsDir = true });
        }

        return Task.FromResult<RemoteEntry?>(null);
    }

    public Task UploadAsync(string localPath, string remoteDir, CancellationToken ct = default)
    {
        var data = File.ReadAllBytes(localPath);
        var mtime = new DateTimeOffset(File.GetLastWriteTimeUtc(localPath)).ToUnixTimeSeconds();
        var path = remoteDir.TrimEnd('/') + "/" + Path.GetFileName(localPath);
        _files[path] = (data, mtime);
        AddParentDirs(path);
        return Task.CompletedTask;
    }

    public Task DownloadAsync(string remotePath, string localPath, CancellationToken ct = default)
    {
        if (!_files.TryGetValue(remotePath, out var f))
            throw new InvalidOperationException("нет такого файла: " + remotePath);

        Directory.CreateDirectory(Path.GetDirectoryName(localPath)!);
        File.WriteAllBytes(localPath, f.Data);
        File.SetLastWriteTimeUtc(localPath, DateTimeOffset.FromUnixTimeSeconds(f.Mtime).UtcDateTime);
        return Task.CompletedTask;
    }

    public Task CreateFolderAsync(string parent, string name, CancellationToken ct = default)
    {
        var full = parent.TrimEnd('/') + "/" + name;
        AddParentDirs(full + "/dummy");
        _dirs.Add(full);
        return Task.CompletedTask;
    }

    public Task DeleteAsync(IEnumerable<string> paths, bool recursive = true, CancellationToken ct = default)
    {
        foreach (var p in paths)
        {
            var trimmed = p.TrimEnd('/');
            var prefix = trimmed + "/";
            foreach (var k in _files.Keys
                         .Where(k => k.Equals(trimmed, StringComparison.OrdinalIgnoreCase) ||
                                     k.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
                         .ToList())
                _files.Remove(k);

            _dirs.RemoveWhere(d => d.Equals(trimmed, StringComparison.OrdinalIgnoreCase) ||
                                   d.StartsWith(prefix, StringComparison.OrdinalIgnoreCase));
        }

        return Task.CompletedTask;
    }

    public Task<string?> GetMd5Async(string remotePath, CancellationToken ct = default)
    {
        if (!_files.TryGetValue(remotePath, out var f))
            return Task.FromResult<string?>(null);

        return Task.FromResult<string?>(Convert.ToHexString(MD5.HashData(f.Data)).ToLowerInvariant());
    }
}

sealed class MockDriveHttpServer : IDisposable
{
    private readonly HttpListener _listener = new();
    private readonly string _nasRoot;
    private readonly Dictionary<string, string> _ids = new(StringComparer.OrdinalIgnoreCase);
    private readonly CancellationTokenSource _cts = new();
    private int _nextId = 1;

    public string BaseUrl { get; }
    public string? LastLoginSession { get; private set; }

    public MockDriveHttpServer(string nasRoot)
    {
        _nasRoot = Path.GetFullPath(nasRoot);
        var tcp = new TcpListener(IPAddress.Loopback, 0);
        tcp.Start();
        var port = ((IPEndPoint)tcp.LocalEndpoint).Port;
        tcp.Stop();

        BaseUrl = $"http://127.0.0.1:{port}";
        _listener.Prefixes.Add(BaseUrl + "/");
        _listener.Start();
        _ = Task.Run(ListenLoopAsync);
    }

    private string GetOrCreateId(string relPath)
    {
        var key = "/" + relPath.Trim('/');
        if (!_ids.TryGetValue(key, out var id))
        {
            id = (_nextId++).ToString();
            _ids[key] = id;
        }
        return id;
    }

    private string? FindPathById(string fileId) =>
        _ids.FirstOrDefault(kv => kv.Value == fileId).Key;

    private string Resolve(string drivePath)
    {
        var rel = drivePath.Trim('/').Replace('/', Path.DirectorySeparatorChar);
        return string.IsNullOrEmpty(rel) ? _nasRoot : Path.GetFullPath(Path.Combine(_nasRoot, rel));
    }

    private async Task ListenLoopAsync()
    {
        while (!_cts.IsCancellationRequested)
        {
            HttpListenerContext ctx;
            try { ctx = await _listener.GetContextAsync(); }
            catch { break; }

            try { await HandleAsync(ctx); }
            catch { try { ctx.Response.Abort(); } catch { } }
        }
    }

    private async Task HandleAsync(HttpListenerContext ctx)
    {
        var req = ctx.Request;
        var resp = ctx.Response;
        var q = req.QueryString;
        var api = q["api"];
        var method = q["method"];

        Dictionary<string, string>? form = null;
        if (req.HttpMethod == "POST" && (req.ContentType?.Contains("x-www-form-urlencoded") ?? false))
        {
            using var sr = new StreamReader(req.InputStream, Encoding.UTF8);
            var body = await sr.ReadToEndAsync();
            form = body.Split('&', StringSplitOptions.RemoveEmptyEntries)
                .Select(p => p.Split('=', 2))
                .ToDictionary(
                    p => Uri.UnescapeDataString(p[0].Replace('+', ' ')),
                    p => p.Length > 1 ? Uri.UnescapeDataString(p[1].Replace('+', ' ')) : "");
            api ??= form.GetValueOrDefault("api");
            method ??= form.GetValueOrDefault("method");
        }

        if (api == "SYNO.API.Auth" && method == "login")
        {
            LastLoginSession = form?.GetValueOrDefault("session");
            await WriteJson(resp, new { success = true, data = new { sid = "drv-sid-1" } });
            return;
        }

        if (api == "SYNO.API.Auth" && method == "logout")
        {
            await WriteJson(resp, new { success = true });
            return;
        }

        if (api == "SYNO.SynologyDrive.Files")
        {
            if (method == "list")
            {
                var path = q["path"] ?? "/mydrive";
                var full = Resolve(path);
                if (!Directory.Exists(full))
                {
                    await WriteJson(resp, new { success = false, error = new { code = 1002 } });
                    return;
                }

                var items = new DirectoryInfo(full).GetFileSystemInfos()
                    .OrderBy(i => i.Name, StringComparer.OrdinalIgnoreCase)
                    .Select(i =>
                    {
                        var rpath = path.TrimEnd('/') + "/" + i.Name;
                        var isDir = i is DirectoryInfo;
                        return new
                        {
                            name = i.Name,
                            display_path = rpath,
                            file_id = GetOrCreateId(rpath),
                            type = isDir ? "dir" : "file",
                            content_type = isDir ? "dir" : "file",
                            size = i is FileInfo fi ? fi.Length : 0L,
                            modified_time = new DateTimeOffset(i.LastWriteTimeUtc).ToUnixTimeSeconds()
                        };
                    }).ToList();

                await WriteJson(resp, new { success = true, data = new { total = items.Count, items } });
                return;
            }

            if (method == "get")
            {
                var path = form?.GetValueOrDefault("path") ?? q["path"] ?? "";
                var full = Resolve(path);
                if (Directory.Exists(full))
                {
                    var di = new DirectoryInfo(full);
                    await WriteJson(resp, new
                    {
                        success = true,
                        data = new
                        {
                            name = di.Name,
                            file_id = GetOrCreateId(path),
                            type = "dir",
                            revisions = 1,
                            modified_time = new DateTimeOffset(di.LastWriteTimeUtc).ToUnixTimeSeconds()
                        }
                    });
                    return;
                }

                if (File.Exists(full))
                {
                    var fi = new FileInfo(full);
                    await WriteJson(resp, new
                    {
                        success = true,
                        data = new
                        {
                            name = fi.Name,
                            file_id = GetOrCreateId(path),
                            type = "file",
                            size = fi.Length,
                            revisions = 1,
                            modified_time = new DateTimeOffset(fi.LastWriteTimeUtc).ToUnixTimeSeconds()
                        }
                    });
                    return;
                }

                await WriteJson(resp, new { success = false, error = new { code = 1002 } });
                return;
            }

            if (method == "create")
            {
                var path = q["path"] ?? "";
                Directory.CreateDirectory(Resolve(path));
                GetOrCreateId(path);
                await WriteJson(resp, new { success = true, data = new { file_id = GetOrCreateId(path) } });
                return;
            }

            if (method == "upload")
            {
                var path = q["path"] ?? "";
                using var ms = new MemoryStream();
                await req.InputStream.CopyToAsync(ms);
                var raw = ms.ToArray();
                // Извлекаем тело файла из multipart/form-data (между \r\n\r\n и следующим --boundary)
                var boundary = req.ContentType!.Split("boundary=")[1].Trim('"');
                var sep = Encoding.ASCII.GetBytes("\r\n\r\n");
                var start = IndexOf(raw, sep, 0) + 4;
                var endMarker = Encoding.ASCII.GetBytes("\r\n--" + boundary);
                var end = IndexOf(raw, endMarker, start);
                var full = Resolve(path);
                Directory.CreateDirectory(Path.GetDirectoryName(full)!);
                await File.WriteAllBytesAsync(full, raw[start..end]);
                GetOrCreateId(path);
                await WriteJson(resp, new { success = true, data = new { file_id = GetOrCreateId(path) } });
                return;
            }

            if (method == "download")
            {
                var files = JsonSerializer.Deserialize<string[]>(q["files"] ?? "[]") ?? [];
                var fid = files[0].Replace("id:", "");
                var rpath = FindPathById(fid);
                var full = rpath is null ? null : Resolve(rpath);
                if (full is null || !File.Exists(full))
                {
                    await WriteJson(resp, new { success = false, error = new { code = 1002 } });
                    return;
                }
                var bytes = await File.ReadAllBytesAsync(full);
                resp.ContentType = "application/octet-stream";
                resp.ContentLength64 = bytes.Length;
                await resp.OutputStream.WriteAsync(bytes);
                resp.Close();
                return;
            }

            if (method == "delete")
            {
                var files = JsonSerializer.Deserialize<string[]>(form?.GetValueOrDefault("files") ?? "[]") ?? [];
                foreach (var f in files)
                {
                    var rpath = FindPathById(f.Replace("id:", ""));
                    if (rpath is null) continue;
                    var full = Resolve(rpath);
                    if (Directory.Exists(full)) Directory.Delete(full, true);
                    else if (File.Exists(full)) File.Delete(full);
                }
                await WriteJson(resp, new { success = true, data = new { } });
                return;
            }
        }

        await WriteJson(resp, new { success = false, error = new { code = 103 } });
    }

    private static int IndexOf(byte[] haystack, byte[] needle, int start)
    {
        for (var i = start; i <= haystack.Length - needle.Length; i++)
        {
            var match = true;
            for (var j = 0; j < needle.Length; j++)
            {
                if (haystack[i + j] != needle[j]) { match = false; break; }
            }
            if (match) return i;
        }
        return -1;
    }

    private static async Task WriteJson(HttpListenerResponse resp, object obj)
    {
        var bytes = Encoding.UTF8.GetBytes(JsonSerializer.Serialize(obj));
        resp.ContentType = "application/json; charset=utf-8";
        resp.ContentLength64 = bytes.Length;
        await resp.OutputStream.WriteAsync(bytes);
        resp.Close();
    }

    public void Dispose()
    {
        _cts.Cancel();
        try { _listener.Stop(); _listener.Close(); } catch { }
        _cts.Dispose();
    }
}
