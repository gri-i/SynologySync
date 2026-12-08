using System.Net;
using System.Security.Authentication;
using System.Text;
using System.Text.Json;

namespace SynologySync.Core;

public sealed class SynologyException : Exception
{
    public int Code { get; }

    public SynologyException(int code, string message) : base(message) => Code = code;

    public SynologyException(int code, string message, Exception innerException)
        : base(message, innerException) => Code = code;

    public static string ErrorText(int code) => code switch
    {
        100 => "Неизвестная ошибка DSM",
        101 => "Некорректный параметр",
        102 => "API не существует",
        103 => "Метод не существует",
        104 => "Версия API не поддерживается",
        105 => "Недостаточно прав",
        106 => "Сессия истекла — войдите заново",
        107 => "Дублирующийся вход",
        119 => "Сессия недействительна (SID не найден)",
        400 => "Файл или папка не найдены",
        401 => "Учётная запись отключена",
        402 => "Доступ запрещён",
        403 => "Требуется двухэтапная аутентификация (otp_code)",
        404 => "Неверный логин или пароль",
        405 => "Учётной записи не разрешён доступ к приложению (или её нет)",
        406 => "Требуется двухэтапная аутентификация (otp_code)",
        407 => "IP заблокирован",
        408 => "Срок действия учётной записи истёк",
        409 => "Требуется смена пароля",
        410 => "Пароль просрочен",
        1000 => "Ошибка Synology Drive (код 1000)",
        1002 => "Файл или папка в Synology Drive не найдены (или нет доступа)",
        1003 => "Не удалось получить сведения о файле в Synology Drive",
        1007 => "Превышена квота или ограничение Synology Drive",
        _ => $"Ошибка DSM (код {code})"
    };
}

/// <summary>Общая HTTP/Auth/TLS-основа для клиентов File Station и Synology Drive.</summary>
public abstract class SynologyClientBase : ISynologyAuthClient
{
    protected readonly HttpClient Http;
    private readonly bool _ignoreCertificateErrors;
    private readonly string _sessionName;
    protected string? Sid;

    public string BaseUrl { get; }
    public bool IsAuthenticated => !string.IsNullOrEmpty(Sid);

    protected SynologyClientBase(string baseUrl, string sessionName, bool ignoreCertificateErrors = false)
    {
        if (string.IsNullOrWhiteSpace(baseUrl))
            throw new ArgumentException("Не задан адрес сервера", nameof(baseUrl));

        BaseUrl = baseUrl.TrimEnd('/');
        _sessionName = sessionName;
        _ignoreCertificateErrors = ignoreCertificateErrors;

        var handler = new HttpClientHandler
        {
            CookieContainer = new CookieContainer(),
            AutomaticDecompression = DecompressionMethods.All
        };

        if (ignoreCertificateErrors)
            handler.ServerCertificateCustomValidationCallback = (_, _, _, _) => true;

        Http = new HttpClient(handler) { Timeout = TimeSpan.FromMinutes(30) };
        Http.DefaultRequestHeaders.UserAgent.ParseAdd("SynologySync/1.0");
    }

    public async Task LoginAsync(string user, string password, string? otpCode = null, CancellationToken ct = default)
    {
        var form = new Dictionary<string, string>
        {
            ["api"] = "SYNO.API.Auth",
            ["version"] = "6",
            ["method"] = "login",
            ["account"] = user,
            ["passwd"] = password,
            ["session"] = _sessionName,
            ["format"] = "sid"
        };

        if (!string.IsNullOrWhiteSpace(otpCode))
            form["otp_code"] = otpCode.Trim();

        using var req = new HttpRequestMessage(HttpMethod.Post, $"{BaseUrl}/webapi/entry.cgi")
        {
            Content = new FormUrlEncodedContent(form)
        };

        using var doc = await SendAsync(req, ct);
        Sid = doc.RootElement.GetProperty("data").GetProperty("sid").GetString()
              ?? throw new SynologyException(-1, "DSM не вернул SID");
    }

    public async Task LogoutAsync(CancellationToken ct = default)
    {
        if (Sid is null) return;

        try
        {
            var url = BuildUrl("SYNO.API.Auth", 6, "logout", new() { ["session"] = _sessionName });
            using var req = new HttpRequestMessage(HttpMethod.Get, url);
            using var doc = await SendAsync(req, ct);
        }
        catch
        {
            // выход не критичен
        }
        finally
        {
            Sid = null;
        }
    }

    public abstract Task<List<RemoteFile>> ListAsync(string folderPath, CancellationToken ct = default);
    public abstract Task<RemoteEntry?> StatAsync(string remotePath, CancellationToken ct = default);
    public abstract Task UploadAsync(string localPath, string remoteDir, CancellationToken ct = default);
    public abstract Task DownloadAsync(string remotePath, string localPath, CancellationToken ct = default);
    public abstract Task CreateFolderAsync(string parent, string name, CancellationToken ct = default);
    public abstract Task DeleteAsync(IEnumerable<string> paths, bool recursive = true, CancellationToken ct = default);

    public virtual Task<string?> GetMd5Async(string remotePath, CancellationToken ct = default) =>
        Task.FromResult<string?>(null);

    protected virtual bool IsNotFoundException(SynologyException ex) => ex.Code == 400;

    /// <summary>Обход дерева в ширину, возвращает все файлы и папки под rootPath.</summary>
    public async Task<List<RemoteFile>> ListRecursiveAsync(
        string rootPath,
        CancellationToken ct = default,
        Action<string>? progress = null)
    {
        var all = new List<RemoteFile>();
        var queue = new Queue<string>();
        var normalizedRoot = rootPath.TrimEnd('/');
        queue.Enqueue(string.IsNullOrEmpty(normalizedRoot) ? "/" : normalizedRoot);
        var visited = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        while (queue.Count > 0)
        {
            ct.ThrowIfCancellationRequested();
            var dir = queue.Dequeue();

            if (!visited.Add(dir)) continue;

            progress?.Invoke($"Сканирую: {dir}");

            List<RemoteFile> items;
            try
            {
                items = await ListAsync(dir, ct);
            }
            catch (SynologyException ex) when (IsNotFoundException(ex))
            {
                continue;
            }

            foreach (var item in items)
            {
                all.Add(item);
                if (item.IsDir)
                    queue.Enqueue(item.Path);
            }
        }

        return all;
    }

    protected async Task DownloadToFileAsync(HttpRequestMessage req, string localPath, CancellationToken ct)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(localPath)!);

        using var resp = await SendHttpAsync(req, HttpCompletionOption.ResponseHeadersRead, ct);

        var mediaType = resp.Content.Headers.ContentType?.MediaType ?? "";
        if (mediaType.Contains("json", StringComparison.OrdinalIgnoreCase))
        {
            var text = await resp.Content.ReadAsStringAsync(ct);
            throw new SynologyException(-1, $"DSM вернул ошибку вместо файла: {Truncate(text)}");
        }

        resp.EnsureSuccessStatusCode();

        var tmp = localPath + ".part";
        await using (var fs = File.Create(tmp))
            await resp.Content.CopyToAsync(fs, ct);

        if (File.Exists(localPath))
            File.Delete(localPath);

        File.Move(tmp, localPath);
    }

    protected string BuildUrl(
        string api,
        int version,
        string method,
        Dictionary<string, string>? extra = null,
        string endpoint = "entry.cgi")
    {
        var sb = new StringBuilder($"{BaseUrl}/webapi/{endpoint}?api={api}&version={version}&method={method}");

        if (Sid is not null)
            sb.Append("&_sid=").Append(Uri.EscapeDataString(Sid));

        if (extra is not null)
        {
            foreach (var (k, v) in extra)
                sb.Append('&').Append(k).Append('=').Append(Uri.EscapeDataString(v));
        }

        return sb.ToString();
    }

    protected async Task<HttpResponseMessage> SendHttpAsync(
        HttpRequestMessage req,
        HttpCompletionOption completionOption,
        CancellationToken ct)
    {
        try
        {
            return await Http.SendAsync(req, completionOption, ct);
        }
        catch (HttpRequestException ex) when (!_ignoreCertificateErrors && IsTlsError(ex))
        {
            throw new SynologyException(
                -1,
                "Ошибка проверки TLS-сертификата сервера. Если используется самоподписанный сертификат, включите опцию доверия самоподписанному сертификату.",
                ex);
        }
    }

    protected async Task<JsonDocument> SendAsync(HttpRequestMessage req, CancellationToken ct)
    {
        using var resp = await SendHttpAsync(req, HttpCompletionOption.ResponseContentRead, ct);
        var text = await resp.Content.ReadAsStringAsync(ct);

        JsonDocument doc;
        try
        {
            doc = JsonDocument.Parse(text);
        }
        catch
        {
            throw new SynologyException(-1, $"Некорректный ответ ({(int)resp.StatusCode}): {Truncate(text)}");
        }

        if (!doc.RootElement.TryGetProperty("success", out var ok) || !ok.GetBoolean())
        {
            var code = -1;
            if (doc.RootElement.TryGetProperty("error", out var err) &&
                err.TryGetProperty("code", out var c) && c.ValueKind == JsonValueKind.Number)
                code = c.GetInt32();

            doc.Dispose();
            throw new SynologyException(code, SynologyException.ErrorText(code));
        }

        return doc;
    }

    private static bool IsTlsError(Exception ex)
    {
        for (var cur = ex; cur is not null; cur = cur.InnerException)
        {
            if (cur is AuthenticationException)
                return true;
        }

        return false;
    }

    protected static string Truncate(string s, int max = 300) =>
        s.Length <= max ? s : s[..max] + "…";

    public void Dispose() => Http.Dispose();
}
