namespace SynologySync.Core;

/// <summary>Протокол доступа к Synology NAS.</summary>
public enum SyncBackend
{
    FileStation,
    SynologyDrive
}

/// <summary>Файл или папка на NAS.</summary>
public sealed class RemoteFile
{
    public required string Path { get; init; }
    public required string Name { get; init; }
    public bool IsDir { get; init; }
    public long Size { get; init; }
    /// <summary>Unix-время изменения (секунды), как его отдаёт DSM.</summary>
    public long Mtime { get; init; }
}

/// <summary>Запись в манифесте синхронизации (что мы уже синхронизировали).</summary>
public sealed class SyncStateEntry
{
    public long LocalSize { get; set; }
    public long LocalMtimeTicks { get; set; }
    public long RemoteMtime { get; set; }
    public bool IsDir { get; set; }
    public string? Hash { get; set; }
}

/// <summary>Состояние синхронизации: относительный путь -> запись.</summary>
public sealed class SyncState
{
    public Dictionary<string, SyncStateEntry> Entries { get; set; } = new(StringComparer.OrdinalIgnoreCase);
}

public sealed class RemoteEntry
{
    public long Size { get; init; }
    public long Mtime { get; init; }
    public bool IsDir { get; init; }
}

public sealed class LocalEntry
{
    public long Size { get; init; }
    public long MtimeTicks { get; init; }
    public bool IsDir { get; init; }
}

public sealed class SyncReport
{
    public int Uploaded { get; set; }
    public int Downloaded { get; set; }
    public int DeletedLocal { get; set; }
    public int DeletedRemote { get; set; }
    public int FoldersCreated { get; set; }
    public int FoldersDeleted { get; set; }
    public int Conflicts { get; set; }
    public int Skipped { get; set; }
    public int Errors { get; set; }
    public List<string> Messages { get; } = new();

    public override string ToString()
    {
        var folders = FoldersCreated > 0 || FoldersDeleted > 0
            ? $", папок создано: {FoldersCreated}, папок удалено: {FoldersDeleted}"
            : "";

        return $"на NAS: {Uploaded}, с NAS: {Downloaded}, удалено локально: {DeletedLocal}, " +
               $"удалено на NAS: {DeletedRemote}{folders}, конфликтов: {Conflicts}, ошибок: {Errors}";
    }
}
