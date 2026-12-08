using System.Text.Json;
using System.Text.Json.Serialization;
using System.Text.RegularExpressions;

namespace Waybridge.Control.Core;

public sealed record DesktopEntrySnapshot(
    [property: JsonPropertyName("name")] string Name,
    [property: JsonPropertyName("comment")] string Comment,
    [property: JsonPropertyName("icon")] string Icon,
    [property: JsonPropertyName("exec")] string Exec,
    [property: JsonPropertyName("raw_exec")] string RawExec,
    [property: JsonPropertyName("env")] Dictionary<string, string> Env,
    [property: JsonPropertyName("cwd")] string Cwd,
    [property: JsonPropertyName("terminal")] bool Terminal,
    [property: JsonPropertyName("dbus_activatable")] bool DbusActivatable,
    [property: JsonPropertyName("try_exec")] string TryExec);

public sealed record WaybridgeOverrideSection(
    [property: JsonPropertyName("name")] string? Name = null,
    [property: JsonPropertyName("icon")] string? Icon = null,
    [property: JsonPropertyName("exec")] string? Exec = null,
    [property: JsonPropertyName("cwd")] string? Cwd = null,
    [property: JsonPropertyName("terminal")] bool? Terminal = null,
    [property: JsonPropertyName("launch_mode")] string? LaunchMode = null,
    [property: JsonPropertyName("extra_argv")] IReadOnlyList<string>? ExtraArgv = null,
    [property: JsonPropertyName("env")] Dictionary<string, string>? Env = null,
    [property: JsonPropertyName("unset_env")] IReadOnlyList<string>? UnsetEnv = null,
    [property: JsonPropertyName("clear")] IReadOnlyList<string>? Clear = null);

public sealed record WaybridgeOverrideSnapshot(
    [property: JsonPropertyName("default")] WaybridgeOverrideSection Default,
    [property: JsonPropertyName("actions")] Dictionary<string, WaybridgeOverrideSection> Actions);

public sealed record EffectiveLaunchSummary(
    [property: JsonPropertyName("exec")] string Exec,
    [property: JsonPropertyName("cwd")] string Cwd,
    [property: JsonPropertyName("activation")] string Activation,
    [property: JsonPropertyName("launch_mode")] string LaunchMode,
    [property: JsonPropertyName("env_keys")] IReadOnlyList<string> EnvKeys,
    [property: JsonPropertyName("unset_env")] IReadOnlyList<string> UnsetEnv,
    [property: JsonPropertyName("field_sources")] Dictionary<string, string> FieldSources);

public sealed record ApplicationDetails(
    [property: JsonPropertyName("app")] RemoteApplication App,
    [property: JsonPropertyName("desktop_id")] string DesktopId,
    [property: JsonPropertyName("active_path")] string ActivePath,
    [property: JsonPropertyName("user_desktop_path")] string UserDesktopPath,
    [property: JsonPropertyName("has_user_desktop")] bool HasUserDesktop,
    [property: JsonPropertyName("system_desktop_path")] string SystemDesktopPath,
    [property: JsonPropertyName("has_system_desktop")] bool HasSystemDesktop,
    [property: JsonPropertyName("can_reset_user_desktop")] bool CanResetUserDesktop,
    [property: JsonPropertyName("override_path")] string OverridePath,
    [property: JsonPropertyName("has_override")] bool HasOverride,
    [property: JsonPropertyName("default_scope")] string DefaultScope,
    [property: JsonPropertyName("desktop_entry")] DesktopEntrySnapshot DesktopEntry,
    [property: JsonPropertyName("waybridge_override")] WaybridgeOverrideSnapshot WaybridgeOverride,
    [property: JsonPropertyName("effective")] EffectiveLaunchSummary Effective);

public sealed record ApplicationEditPreview(
    [property: JsonPropertyName("scope")] string Scope,
    [property: JsonPropertyName("target_path")] string TargetPath,
    [property: JsonPropertyName("will_delete")] bool WillDelete,
    [property: JsonPropertyName("effective")] EffectiveLaunchSummary Effective);

public sealed record ApplicationEditFields(
    [property: JsonPropertyName("name")] string? Name = null,
    [property: JsonPropertyName("comment")] string? Comment = null,
    [property: JsonPropertyName("icon")] string? Icon = null,
    [property: JsonPropertyName("exec")] string? Exec = null,
    [property: JsonPropertyName("extra_argv")] IReadOnlyList<string>? ExtraArgv = null,
    [property: JsonPropertyName("cwd")] string? Cwd = null,
    [property: JsonPropertyName("env")] Dictionary<string, string>? Env = null,
    [property: JsonPropertyName("unset_env")] IReadOnlyList<string>? UnsetEnv = null,
    [property: JsonPropertyName("terminal")] bool? Terminal = null,
    [property: JsonPropertyName("launch_mode")] string? LaunchMode = null);

public static partial class ApplicationEditModel
{
    public const string ScopeWaybridge = "waybridge";
    public const string ScopeUserDesktop = "user_desktop";

    [GeneratedRegex("^[A-Za-z_][A-Za-z0-9_]*$")]
    private static partial Regex EnvKeyPattern();

    public static string FormatEnvironment(IReadOnlyDictionary<string, string>? env)
    {
        if (env is null || env.Count == 0) return "";
        return string.Join(Environment.NewLine, env.OrderBy(pair => pair.Key, StringComparer.Ordinal)
            .Select(pair => $"{pair.Key}={pair.Value}"));
    }

    public static Dictionary<string, string> ParseEnvironment(string text)
    {
        var result = new Dictionary<string, string>(StringComparer.Ordinal);
        if (string.IsNullOrWhiteSpace(text)) return result;
        foreach (string rawLine in text.Replace("\r\n", "\n").Split('\n'))
        {
            string line = rawLine.Trim();
            if (line.Length == 0 || line.StartsWith('#')) continue;
            int sep = line.IndexOf('=');
            if (sep <= 0)
                throw new ArgumentException(Tr("Environment lines must use KEY=VALUE format: {0}", line));
            string key = line[..sep].Trim();
            string value = line[(sep + 1)..];
            if (!EnvKeyPattern().IsMatch(key))
                throw new ArgumentException(Tr("Invalid environment variable name: {0}", key));
            result[key] = value;
        }
        if (result.Count > 128)
            throw new ArgumentException(Tr("Too many environment variables (maximum 128)"));
        return result;
    }

    public static string FormatUnsetEnvironment(IReadOnlyList<string>? names) =>
        names is { Count: > 0 } ? string.Join(Environment.NewLine, names) : "";

    public static List<string> ParseUnsetEnvironment(string text)
    {
        var result = new List<string>();
        if (string.IsNullOrWhiteSpace(text)) return result;
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (string token in text.Split(['\r', '\n', ',', ';', ' '], StringSplitOptions.RemoveEmptyEntries))
        {
            string key = token.Trim();
            if (key.Length == 0) continue;
            if (!EnvKeyPattern().IsMatch(key))
                throw new ArgumentException(Tr("Invalid environment variable name: {0}", key));
            if (seen.Add(key)) result.Add(key);
        }
        return result;
    }

    public static async Task<ApplicationDetails> GetDetailsAsync(
        DirectAgent agent, string appId, string? session, CancellationToken token)
    {
        var payload = await agent.CallAsync(new { op = "application_details", app = appId, session }, token);
        return payload.Deserialize<ApplicationDetails>(Wire.Json)
            ?? throw new IOException(Tr("The server returned an empty application details response"));
    }

    public static async Task<ApplicationEditPreview> PreviewEditAsync(
        DirectAgent agent, string appId, string scope, string? action, bool reset,
        ApplicationEditFields? fields, string? session, CancellationToken token)
    {
        var payload = await agent.CallAsync(new
        {
            op = "preview_application_edit",
            app = appId,
            scope,
            action,
            reset,
            fields,
            session
        }, token);
        return payload.Deserialize<ApplicationEditPreview>(Wire.Json)
            ?? throw new IOException(Tr("The server returned an empty preview response"));
    }

    public static async Task<ApplicationDetails> SaveEditAsync(
        DirectAgent agent, string appId, string scope, string? action, bool reset,
        ApplicationEditFields? fields, string? session, CancellationToken token)
    {
        var payload = await agent.CallAsync(new
        {
            op = "save_application_edit",
            app = appId,
            scope,
            action,
            reset,
            fields,
            session
        }, token);
        return payload.Deserialize<ApplicationDetails>(Wire.Json)
            ?? throw new IOException(Tr("The server returned an empty application details response"));
    }
}
