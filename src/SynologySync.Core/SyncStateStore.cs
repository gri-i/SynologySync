using System.Text.Json;

namespace SynologySync.Core;

/// <summary>Хранит манифест синхронизации в JSON-файле.</summary>
public sealed class SyncStateStore
{
    private static readonly JsonSerializerOptions Options = new()
    {
        WriteIndented = true,
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase
    };

    private readonly string _file;
    private readonly object _lock = new();

    public SyncStateStore(string filePath) => _file = filePath;

    public SyncState Load()
    {
        lock (_lock)
        {
            try
            {
                if (!File.Exists(_file))
                    return new SyncState();

                var json = File.ReadAllText(_file);
                var state = JsonSerializer.Deserialize<SyncState>(json, Options) ?? new SyncState();
                state.Entries = new Dictionary<string, SyncStateEntry>(
                    state.Entries ?? new(), StringComparer.OrdinalIgnoreCase);
                return state;
            }
            catch
            {
                return new SyncState();
            }
        }
    }

    public void Save(SyncState state)
    {
        lock (_lock)
        {
            Directory.CreateDirectory(Path.GetDirectoryName(_file)!);
            var tmp = _file + ".tmp";
            File.WriteAllText(tmp, JsonSerializer.Serialize(state, Options));
            File.Move(tmp, _file, overwrite: true);
        }
    }
}
