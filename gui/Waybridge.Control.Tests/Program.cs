using System.IO.Pipes;
using System.Globalization;
using System.Reflection;
using System.Security.Authentication;
using System.Text;
using System.Text.Json;
using System.Threading.Channels;
using Waybridge.Control.Core;

static void Check(bool condition, string message) { if (!condition) throw new Exception(message); }
static async Task Reject<T>(Func<Task> action) where T : Exception
{
    try { await action(); } catch (T) { return; }
    throw new Exception("Expected " + typeof(T).Name);
}

if (args is ["--silent-engine", var silentMarkerArgument, "--control-pipe", var silentPipe])
{
    using var pipe = new NamedPipeClientStream(".", silentPipe, PipeDirection.InOut, PipeOptions.Asynchronous);
    await pipe.ConnectAsync(5000);
    var start = await new JsonLines(pipe).ReadAsync(default);
    Check(start?.GetProperty("type").GetString() == "start", "missing silent-worker bootstrap");
    await File.WriteAllTextAsync(silentMarkerArgument, Environment.ProcessId.ToString());
    // Reproduce an alive worker that never reports ready or closes stderr.
    await Task.Delay(Timeout.Infinite);
    return;
}

if (args is ["--control-pipe", var pipeName])
{
    using var pipe = new NamedPipeClientStream(".", pipeName, PipeDirection.InOut, PipeOptions.Asynchronous);
    await pipe.ConnectAsync(5000);
    var input = new JsonLines(pipe);
    var start = (await input.ReadAsync(default))!.Value;
    Check(start.GetProperty("type").GetString() == "start", "missing start");
    string secret = start.GetProperty("token").GetString()!;
    Check(secret.Length >= 16 && !Environment.GetCommandLineArgs().Any(a => a.Contains(secret, StringComparison.Ordinal)), "secret leaked to argv");
    if (start.TryGetProperty("transport", out var transport) && transport.ValueKind == JsonValueKind.Object)
    {
        string clientSecret = transport.GetProperty("client_token").GetString()!;
        Check(clientSecret.Length >= 32, "missing direct client credential");
        Check(!Environment.GetCommandLineArgs().Any(argument => argument.Contains(clientSecret, StringComparison.Ordinal)), "direct credential leaked to argv");
        Check(!Environment.GetEnvironmentVariables().Values.Cast<string>().Any(value => value.Contains(clientSecret, StringComparison.Ordinal) || value.Contains(secret, StringComparison.Ordinal)), "credential leaked to environment");
        Check(transport.GetProperty("type").GetString() == "tls", "direct transport type changed");
        string fingerprint = transport.GetProperty("fingerprint").GetString()!;
        Check(fingerprint.Length == 64 && fingerprint.All(Uri.IsHexDigit), "direct transport omitted certificate pin");
        Check(!string.IsNullOrWhiteSpace(transport.GetProperty("client_id").GetString()), "direct transport omitted client identity");
        await pipe.WriteAsync(Wire.Encode(new { type = "bootstrap_verified", transport_type = "tls", session = transport.GetProperty("session").GetString() }));
    }
    // This process is the IPC boundary: report the actual serialized settings,
    // without echoing credentials, before acknowledging startup.
    await pipe.WriteAsync(Wire.Encode(new { type = "bootstrap_settings", settings = start.GetProperty("settings") }));
    await pipe.WriteAsync(Wire.Encode(new { type = "connected", version = 3 }));
    while (await input.ReadAsync(default) is { } request)
    {
        if (request.GetProperty("type").GetString() == "disconnect") break;
        if (request.GetProperty("type").GetString() == "crash") Environment.Exit(3);
        await pipe.WriteAsync(Wire.Encode(new { type = "observed", request }));
    }
    return;
}
if (args is ["--direct-smoke"])
{
    using var deadline = new CancellationTokenSource(TimeSpan.FromSeconds(120));
    var bootstrap = (await new JsonLines(Console.OpenStandardInput(), 65536).ReadAsync(deadline.Token))
        ?? throw new IOException("missing private direct-test bootstrap");
    string pairingCode = bootstrap.GetProperty("pair_code").GetString()!;
    string directRuntime = bootstrap.GetProperty("runtime").GetString()!;
    string sessionName = bootstrap.GetProperty("session").GetString()!;
    var unpaired = new ConnectionProfile { Host = bootstrap.GetProperty("host").GetString()!,
        Port = bootstrap.GetProperty("port").GetInt32(), CertificateSha256 = bootstrap.GetProperty("certificate_sha256").GetString()!,
        Session = sessionName, Settings = new ClientSettings {Codec = "png", Audio = false} };
    Check(!Environment.GetCommandLineArgs().Any(argument => argument.Contains(pairingCode, StringComparison.Ordinal)), "pair code leaked to argv");
    Check(!Environment.GetEnvironmentVariables().Values.Cast<string>().Any(value => value.Contains(pairingCode, StringComparison.Ordinal)), "pair code leaked to environment");
    string changedPin = (unpaired.CertificateSha256[0] == '0' ? "1" : "0") + unpaired.CertificateSha256[1..];
    await Reject<AuthenticationException>(() => DirectAgent.PairAsync(unpaired with {CertificateSha256 = changedPin}, pairingCode, "test", deadline.Token));
    await Reject<AuthenticationException>(() => DirectAgent.PairAsync(unpaired, new string('x', 43), "test", deadline.Token));
    var credentials = await DirectAgent.PairAsync(unpaired, pairingCode, "Windows 测试设备", deadline.Token);
    await Reject<AuthenticationException>(() => DirectAgent.PairAsync(unpaired, pairingCode, "replay", deadline.Token));
    var directProfile = unpaired with {ClientId = credentials.ClientId};
    directProfile.Validate();
    var direct = new DirectAgent(directProfile, credentials.ClientToken);
    await Reject<AuthenticationException>(() => new DirectAgent(directProfile, new string('x', 43)).CallAsync(new {op="list"}, deadline.Token));
    var initialSessions = await direct.CallAsync(new {op="list"}, deadline.Token);
    Check(initialSessions.ValueKind == JsonValueKind.Array && initialSessions.GetArrayLength() == 0, "private direct service did not start empty");
    Console.WriteLine("PASS: .NET pinned TLS rejects changed identity, invalid/replayed pairing codes and incorrect credentials");

    var actualSession = await direct.CallAsync(new {op="ensure",session=sessionName,mode="auto",codec="png",audio=false,xwayland=false}, deadline.Token);
    int pid = actualSession.GetProperty("pid").GetInt32();
    string sessionSecret = actualSession.GetProperty("token").GetString()!;
    Check(actualSession.GetProperty("created").GetBoolean(), "actual session was not created");
    var listed = await direct.CallAsync(new {op="list"}, deadline.Token);
    Check(listed.EnumerateArray().Any(item => item.GetProperty("pid").GetInt32() == pid), "created session missing from list");
    Check(listed.EnumerateArray().All(item => !item.TryGetProperty("token", out _)), "list leaked session credentials");
    var information = await direct.CallAsync(new {op="info",session=sessionName}, deadline.Token);
    Check(information.GetProperty("pid").GetInt32() == pid && !information.TryGetProperty("token",out _), "invalid session info");
    var directApplications = await direct.CallAsync(new {op="applications"}, deadline.Token);
    Check(directApplications.ValueKind == JsonValueKind.Array && directApplications.EnumerateArray().Any(item => item.GetProperty("id").GetString() == "waybridge-direct-smoke.desktop"), "private application fixture missing from direct catalog");
    string marker = Path.Combine(directRuntime,"direct-marker");
    await direct.CallAsync(new {op="launch",session=sessionName,argv=new[]{"python3","-I","-c","import pathlib,sys;pathlib.Path(sys.argv[1]).write_text(sys.argv[2])",marker,"你好 ; $(literal)"}}, deadline.Token);
    for (int i=0;i<100 && !File.Exists(marker);i++) await Task.Delay(25, deadline.Token);
    Check(File.ReadAllText(marker) == "你好 ; $(literal)", "direct literal Unicode application launch failed");
    Console.WriteLine("PASS: .NET direct RPC creates real compositor, lists sessions/applications and launches Unicode argv without shell evaluation");

    string settingsDirectory = Path.Combine(directRuntime,"direct settings 你好");
    var profileStore = new ProfileStore(settingsDirectory);
    await profileStore.SaveAsync([directProfile]);
    string stored = File.ReadAllText(Path.Combine(settingsDirectory,"profiles.json"));
    Check(!stored.Contains(credentials.ClientToken,StringComparison.Ordinal) && !stored.Contains(sessionSecret,StringComparison.Ordinal), "direct credential persisted in profile JSON");
    var firstTransport = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var languageChanged = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var restored = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    int connections = 0, bootstraps = 0;
    string appHost = Path.Combine(Path.GetDirectoryName(Assembly.GetExecutingAssembly().Location)!, "Waybridge.Control.Tests" + (OperatingSystem.IsWindows() ? ".exe" : ""));
    await using (var controller = new SessionController(appHost))
    {
        controller.Message += message => {
            if (message.GetProperty("type").GetString() == "bootstrap_verified")
            {
                Check(message.GetProperty("transport_type").GetString() == "tls" && message.GetProperty("session").GetString() == sessionName, "native transport bootstrap changed");
                Interlocked.Increment(ref bootstraps); firstTransport.TrySetResult();
            }
            else if (message.GetProperty("type").GetString() == "observed" &&
                     message.GetProperty("request") is var request && request.GetProperty("type").GetString() == "language" &&
                     request.GetProperty("language").GetString() == "zh-Hans") languageChanged.TrySetResult();
        };
        controller.ConnectionChanged += value => {if (value && Interlocked.Increment(ref connections) == 2) restored.TrySetResult();};
        await controller.ConnectAsync(directProfile with {SessionMode="attach"},credentials.ClientToken);
        await firstTransport.Task.WaitAsync(TimeSpan.FromSeconds(5));
        Check(controller.Connected && controller.CurrentSession == sessionName,"direct controller did not attach");
        Localization.Initialize("zh-Hans");
        await controller.UpdateLanguageAsync();
        await languageChanged.Task.WaitAsync(TimeSpan.FromSeconds(5));
        Check(controller.CurrentStatus == "已连接" && controller.CurrentSession == sessionName && bootstraps == 1,
            "language change must update the connected worker and status without a new session or worker");
        Localization.Initialize("system");
        await controller.UpdateLanguageAsync();
        Console.WriteLine("PASS: language changes reach the connected worker without restarting it");
        var launcherApp = (await controller.ApplicationsAsync(directProfile.Id)).Single(app => app.Id == "waybridge-direct-smoke.desktop");
        Check(launcherApp.GenericName == "Direct editor" && launcherApp.Comment == "Desktop metadata fixture" &&
            launcherApp.Categories.SequenceEqual(["Development"]) && launcherApp.Keywords.SequenceEqual(["launcher"]) &&
            launcherApp.StartupWmClass == "WaybridgeDirect" &&
            launcherApp.Actions.SequenceEqual([new RemoteDesktopAction("NewWindow", "Open a window", "Open a new editor")]),
            "direct controller application catalog metadata failed");
        var desktopPreview = await controller.PreviewLaunchAsync(app: launcherApp.Id, action: "NewWindow", cwd: directRuntime,
            extraArgv: ["中文文字"], expectedProfileId: directProfile.Id, cancellationToken: deadline.Token);
        Check(desktopPreview.GetProperty("action").GetString() == "NewWindow" &&
            desktopPreview.GetProperty("cwd").GetString() == directRuntime &&
            desktopPreview.GetProperty("extra_argv")[0].GetString() == "中文文字", "direct Desktop Action preview failed");
        await controller.LaunchAsync(app: launcherApp.Id, action: "NewWindow", expectedProfileId: directProfile.Id,
            cancellationToken: deadline.Token);
        string appLink = AppLaunchLink.Create(directProfile.Id, launcherApp.Id).ToString();
        if (!AppLaunchLink.TryParse(appLink, out var target)) throw new Exception("could not resolve the paired application's link");
        await controller.LaunchAsync(app: target.AppId, expectedProfileId: target.ProfileId,
            cancellationToken: deadline.Token, shellActivation: true);
        string controllerMarker = Path.Combine(directRuntime,"controller-marker");
        string[] command = ["python3", "-I", "-c", "import pathlib,sys;pathlib.Path(sys.argv[1]).write_text(sys.argv[2])",
            controllerMarker, "controller 你好"];
        await Reject<InvalidOperationException>(() => controller.LaunchAsync(argv: command, expectedProfileId: Guid.NewGuid()));
        await Reject<OperationCanceledException>(() => controller.LaunchAsync(argv: command, expectedProfileId: directProfile.Id,
            cancellationToken: new CancellationToken(true)));
        Check(!File.Exists(controllerMarker), "cancelled or stale host launch reached the session");
        var commandPreview = await controller.PreviewLaunchAsync(argv: command, cwd: directRuntime,
            expectedProfileId: directProfile.Id, cancellationToken: deadline.Token);
        Check(!File.Exists(controllerMarker) && commandPreview.GetProperty("cwd").GetString() == directRuntime,
            "literal command preview executed or lost working directory");
        await controller.LaunchAsync(argv: command, cwd: directRuntime, expectedProfileId: directProfile.Id, cancellationToken: deadline.Token);
        for (int i=0;i<100 && !File.Exists(controllerMarker);i++) await Task.Delay(25,deadline.Token);
        Check(File.ReadAllText(controllerMarker)=="controller 你好","controller direct launch failed");
        await controller.SendEngineAsync(new {type="crash"});
        await restored.Task.WaitAsync(TimeSpan.FromSeconds(15));
        Check(bootstraps >= 2 && controller.Connected,"direct controller did not repeat private transport bootstrap on reconnect");
        Check((await direct.CallAsync(new {op="info",session=sessionName},deadline.Token)).GetProperty("pid").GetInt32() == pid,"engine restart replaced remote session");
        await controller.DisconnectAsync();
        Check(!controller.IsRunning && !controller.Connected && controller.ActiveProfileId is null,
            "direct controller did not disconnect or clear the previous host");
        var attached = await direct.CallAsync(new {op="ensure",session=sessionName,mode="attach"},deadline.Token);
        Check(!attached.GetProperty("created").GetBoolean() && attached.GetProperty("pid").GetInt32() == pid,"viewer disconnect killed direct session");
        Check(controller.Logs.All(line => !line.Contains(credentials.ClientToken,StringComparison.Ordinal) && !line.Contains(sessionSecret,StringComparison.Ordinal)),"direct credentials leaked to diagnostics");
        await controller.ConnectAsync(directProfile with {SessionMode="attach"},credentials.ClientToken);
        await controller.EndSessionAsync();
        Check(!controller.IsRunning,"explicit direct session end did not stop controller");
    }
    for(int i=0;i<100;i++)
    {
        var sessions=await direct.CallAsync(new{op="list"},deadline.Token);
        if(sessions.GetArrayLength()==0) break;
        await Task.Delay(25,deadline.Token);
    }
    Check((await direct.CallAsync(new{op="list"},deadline.Token)).GetArrayLength()==0,"explicit direct end did not remove session");
    var clients=await direct.CallAsync(new{op="clients"},deadline.Token);
    Check(clients.EnumerateArray().Any(item=>item.GetProperty("client_id").GetString()==credentials.ClientId),"paired client missing from trust list");
    var revoked=await direct.CallAsync(new{op="revoke",revoke_client_id=credentials.ClientId},deadline.Token);
    Check(revoked.GetProperty("revoked").GetBoolean(),"direct client was not revoked");
    await Reject<AuthenticationException>(()=>direct.CallAsync(new{op="list"},deadline.Token));
    Console.WriteLine("PASS: direct controller privately bootstraps native transport, reconnects retained session, ends explicitly, keeps credentials out of profiles/logs and enforces revocation");
    return;
}
string directory = Path.Combine(Path.GetTempPath(), "waybridge-core-tests-" + Guid.NewGuid().ToString("N"));
Directory.CreateDirectory(directory);
try
{
    var uiCulture = CultureInfo.CurrentUICulture;
    CultureInfo.CurrentUICulture = CultureInfo.GetCultureInfo("zh-CN");
    Localization.Initialize("system");
    Check(Localization.Tr("Connected") == "已连接" && Localization.Tr("{0} apps", 4) == "4 个应用",
        "system Chinese locale must resolve translated labels and format placeholders");
    Localization.Initialize("en");
    Check(Localization.Tr("Connected") == "Connected", "explicit English must override the operating system language");
    CultureInfo.CurrentUICulture = CultureInfo.GetCultureInfo("fr-FR");
    Localization.Initialize("system");
    Check(Localization.Language == "en", "unsupported locales must fall back to English");
    Localization.Initialize("zh-Hans");
    Check(Localization.TrDiagnostic("Could not open the SDL controller: no device") == "无法打开 SDL 手柄：no device" &&
        Localization.Tr("Unknown remote message") == "Unknown remote message",
        "localizing diagnostics must preserve external details and unknown messages");
    CultureInfo.CurrentUICulture = uiCulture;
    Localization.Initialize("system");
    Console.WriteLine("PASS: client language selection, formatting, and diagnostic fallback");

    var profile = new ConnectionProfile { Host = "linux.example" };
    profile.Validate();
    Check(profile.Port == 49092, "new profiles must default to the Waybridge TLS endpoint");
    foreach (string host in new[] { "::1", "[::1]", "2001:db8::1" }) (profile with { Host = host }).Validate();
    foreach (var host in new[] { "--not-a-host", "host;other", "u@host", "x\nbad", "host\n", "[[::1]]", "127.0.0.1:49092" })
        await Reject<ArgumentException>(() => { (profile with { Host = host }).Validate(); return Task.CompletedTask; });
    foreach (string session in new[] { "../other", "/tmp/session", "x;rm", "bad\nname", "session\n" })
        await Reject<ArgumentException>(() => { (profile with { Session = session }).Validate(); return Task.CompletedTask; });
    await Reject<ArgumentException>(() => { new ClientSettings { Fps = 10000 }.Validate(); return Task.CompletedTask; });
    Check(new ClientSettings { Codec = "auto", Hdr = true }.ServerCodec == "auto", "GUI must preserve auto/HDR policy for the shared server resolver");
    var directProfile = profile with { CertificateSha256 = new string('a', 64), ClientId = "paired-client" };
    directProfile.Validate();
    await Reject<ArgumentException>(() => { (directProfile with { CertificateSha256 = "bad-pin" }).Validate(); return Task.CompletedTask; });
    await Reject<ArgumentException>(() => { (directProfile with { Port = 0 }).Validate(); return Task.CompletedTask; });
    await Reject<ArgumentException>(() => { _ = new DirectAgent(directProfile with { CertificateSha256 = "" }, new string('b',64)); return Task.CompletedTask; });
    Console.WriteLine("PASS: TLS profile validates host, port, pin and session name");

    var launchLink = AppLaunchLink.Create(profile.Id, "org.example.中文 桌面.desktop");
    string launchUrl = launchLink.ToString();
    Check(AppLaunchLink.TryParse(launchUrl, out var parsedLink) && parsedLink == launchLink,
        "application links must retain the exact profile and Unicode desktop ID");
    foreach (var invalidLink in new[] { launchUrl + "?argv=other", launchUrl + "#test", launchUrl + "/extra",
        launchUrl + "=", launchUrl + "\n", launchUrl.Replace("://launch/", "://open/"),
        $"waybridge://launch/{Guid.Empty:N}/ZGlzcGxheS5kZXNrdG9w",
        $"waybridge://launch/{profile.Id:N}/A", $"waybridge://launch/{profile.Id:N}/_w",
        $"waybridge://launch/{profile.Id:N}/" + new string('A', AppLaunchLink.MaxLength) })
        Check(!AppLaunchLink.TryParse(invalidLink, out _), "invalid application link was accepted");
    foreach (var invalidApp in new[] { "argv", ".desktop", "../test.desktop", "test\\app.desktop", "test\0.desktop", new string('桌', 400) + ".desktop" })
        await Reject<ArgumentException>(() => { _ = AppLaunchLink.Create(profile.Id, invalidApp); return Task.CompletedTask; });
    Console.WriteLine("PASS: app launch links round-trip Unicode and reject malformed targets and extra parameters");

    var defaultSettings = new ClientSettings { Files = false };
    Check(!defaultSettings.Files && defaultSettings.DragText, "file sharing defaults must not disable text drags");
    Check(!defaultSettings.Touch && defaultSettings.TouchModes.Count == 0, "touch must default to mouse-compatible mode");
    Check(!defaultSettings.Pen && defaultSettings.PenPressureGamma == 1 && !defaultSettings.Gamepads &&
        defaultSettings.GamepadRumble && defaultSettings.GamepadDeadzone == 15, "new profiles must use independent opt-in and calibration defaults");
    foreach (double invalid in new[] { .249, 4.001, double.NaN, double.PositiveInfinity, double.NegativeInfinity })
        await Reject<ArgumentException>(() => { new ClientSettings { PenPressureGamma = invalid }.Validate(); return Task.CompletedTask; });
    foreach (int invalid in new[] { -1, 51 })
        await Reject<ArgumentException>(() => { new ClientSettings { GamepadDeadzone = invalid }.Validate(); return Task.CompletedTask; });
    new ClientSettings { PenPressureGamma = .25, GamepadDeadzone = 0 }.Validate();
    new ClientSettings { PenPressureGamma = 4, GamepadDeadzone = 50 }.Validate();
    var textDisabled = JsonSerializer.Deserialize<ClientSettings>(JsonSerializer.Serialize(new ClientSettings { DragText = false }, ProfileStore.Json), ProfileStore.Json)!;
    Check(!textDisabled.DragText && textDisabled.Files, "independent text drag policy failed to persist");
    var store = new ProfileStore(directory);
    await store.SaveAsync([profile]);
    var loaded = await store.LoadAsync();
    Check(JsonSerializer.Serialize(loaded.Single(), ProfileStore.Json) ==
        JsonSerializer.Serialize(profile, ProfileStore.Json), "profile round trip");
    Check(!File.ReadAllText(Path.Combine(directory, "profiles.json")).Contains("token", StringComparison.OrdinalIgnoreCase), "credential field in profile");
    await Task.WhenAll(Enumerable.Range(0, 8).Select(_ => store.SaveAsync([profile])));
    Check((await store.LoadAsync()).Count == 1, "atomic concurrent save");
    Console.WriteLine("PASS: atomic profile persistence without credential fields");

    var touchProfile = profile with { Settings = new ClientSettings {
        Touch = true, Ime = false, ReadOnly = true, Files = false, DragText = false, Clipboard = "off",
        TouchModes = new() { ["org.example.Drawing"] = "native", ["org.example.Editor"] = "mouse" } } };
    await store.SaveAsync([touchProfile]);
    var touchLoaded = (await new ProfileStore(directory).LoadAsync()).Single();
    Check(touchLoaded.Settings.Touch && !touchLoaded.Settings.Ime && touchLoaded.Settings.ReadOnly &&
        !touchLoaded.Settings.Files && !touchLoaded.Settings.DragText && touchLoaded.Settings.Clipboard == "off",
        "native touch preference did not persist independently of IME/read-only/file policy");
    Check(touchLoaded.Settings.TouchModes["org.example.Editor"] == "mouse" &&
        touchLoaded.Settings.TouchModes["org.example.Drawing"] == "native", "per-application touch modes did not persist");
    await Reject<ArgumentException>(() => Task.Run(() => (new ClientSettings { TouchModes = new() { ["app"] = "guess" } }).Validate()));
    await store.SaveAsync([touchLoaded with { Settings = touchLoaded.Settings with { Touch = false } }]);
    var touchDisabled = (await new ProfileStore(directory).LoadAsync()).Single();
    Check(!touchDisabled.Settings.Touch && !touchDisabled.Settings.Ime && touchDisabled.Settings.ReadOnly &&
        !touchDisabled.Settings.Files && !touchDisabled.Settings.DragText,
        "disabling saved native touch changed an unrelated input/sharing policy");
    using (var saved = JsonDocument.Parse(await File.ReadAllTextAsync(Path.Combine(directory, "profiles.json"))))
        Check(saved.RootElement[0].GetProperty("settings").GetProperty("touch").ValueKind == JsonValueKind.False,
            "disabled touch was not persisted as an explicit false setting");
    var professional = touchProfile with { Settings = touchProfile.Settings with {
        Pen = true, PenPressureGamma = 1.75, Gamepads = true, GamepadRumble = false, GamepadDeadzone = 27 } };
    await store.SaveAsync([professional]);
    var professionalLoaded = (await new ProfileStore(directory).LoadAsync()).Single();
    Check(professionalLoaded.Settings.Pen && professionalLoaded.Settings.PenPressureGamma == 1.75 &&
        professionalLoaded.Settings.Gamepads && !professionalLoaded.Settings.GamepadRumble && professionalLoaded.Settings.GamepadDeadzone == 27,
        "professional input settings did not persist through disk");
    Check(professionalLoaded.Settings.Touch && !professionalLoaded.Settings.Ime && professionalLoaded.Settings.ReadOnly &&
        !professionalLoaded.Settings.Files && professionalLoaded.Settings.TouchModes["org.example.Editor"] == "mouse",
        "professional input settings changed existing independent policies");
    await store.SaveAsync([professionalLoaded with { Settings = professionalLoaded.Settings with { Pen = false } }]);
    var penDisabled = (await store.LoadAsync()).Single();
    Check(!penDisabled.Settings.Pen && penDisabled.Settings.Gamepads && penDisabled.Settings.PenPressureGamma == 1.75,
        "disabling pen changed gamepad or pressure calibration");
    await store.SaveAsync([penDisabled with { Settings = penDisabled.Settings with { Gamepads = false, GamepadRumble = true } }]);
    var professionalDisabled = (await store.LoadAsync()).Single();
    Check(!professionalDisabled.Settings.Pen && !professionalDisabled.Settings.Gamepads && professionalDisabled.Settings.GamepadRumble &&
        professionalDisabled.Settings.GamepadDeadzone == 27 && professionalDisabled.Settings.ReadOnly,
        "disabling gamepad lost saved calibration or input policies");
    Console.WriteLine("PASS: independent touch, pen and gamepad policies and bounded calibration persist");
    using var bytes = new MemoryStream(Encoding.UTF8.GetBytes("{\"value\":\"中文😀\"}\n{\"id\":2}\n"));
    var lines = new JsonLines(bytes, 1024);
    Check((await lines.ReadAsync(default))!.Value.GetProperty("value").GetString() == "中文😀", "unicode framing");
    Check((await lines.ReadAsync(default))!.Value.GetProperty("id").GetInt32() == 2, "coalesced framing");
    Check(await lines.ReadAsync(default) is null, "EOF");
    await Reject<IOException>(async () => { using var huge = new MemoryStream(new byte[1024]); await new JsonLines(huge, 1024).ReadAsync(default); });
    await Reject<IOException>(async () => { using var partial = new MemoryStream(Encoding.UTF8.GetBytes("{\"a\":1}")); await new JsonLines(partial).ReadAsync(default); });
    Console.WriteLine("PASS: UTF-8/coalesced JSON framing rejects oversized and incomplete messages");

    var observed = new TaskCompletionSource<JsonElement>(TaskCreationOptions.RunContinuationsAsynchronously);
    await using (var engine = await EngineChannel.StartAsync("dotnet", "127.0.0.1", 49090, "test-secret-" + new string('a', 40),
        new(), message => { if (message.GetProperty("type").GetString() == "observed") observed.TrySetResult(message); },
        _ => { }, default, [Assembly.GetExecutingAssembly().Location]))
    {
        await engine.SendAsync(new { type = "settings", settings = new ClientSettings { ReadOnly = true, Clipboard = "off" } });
        var reply = await observed.Task.WaitAsync(TimeSpan.FromSeconds(5));
        Check(reply.GetProperty("request").GetProperty("settings").GetProperty("read_only").GetBoolean(), "IPC settings");
        Check(reply.GetProperty("request").GetProperty("settings").GetProperty("clipboard").GetString() == "off", "IPC clipboard");
    }
    Console.WriteLine("PASS: separate-process named-pipe bootstrap, private credential transport, commands and graceful disconnect");

    foreach (bool initialTouch in new[] { false, true })
    {
        var settings = new ClientSettings { Touch = initialTouch, Ime = false, ReadOnly = true, Files = false };
        var channelEvents = Channel.CreateUnbounded<JsonElement>();
        await using var touchEngine = await EngineChannel.StartAsync("dotnet", "127.0.0.1", 49090,
            "test-touch-" + new string('d', 40), settings,
            message => channelEvents.Writer.TryWrite(message), _ => { }, default,
            [Assembly.GetExecutingAssembly().Location]);
        var bootstrapSettings = await channelEvents.Reader.ReadAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(5));
        Check(bootstrapSettings.GetProperty("type").GetString() == "bootstrap_settings", "missing native touch bootstrap observation");
        var actual = bootstrapSettings.GetProperty("settings");
        Check(actual.GetProperty("touch").GetBoolean() == initialTouch && !actual.GetProperty("ime").GetBoolean() &&
            actual.GetProperty("read_only").GetBoolean() && !actual.GetProperty("files").GetBoolean(),
            "EngineChannel start lost native touch or unrelated policy fields");
        foreach (bool liveTouch in new[] { !initialTouch, initialTouch })
        {
            await touchEngine.SendAsync(new { type = "settings", settings = settings with { Touch = liveTouch } });
            JsonElement response;
            do { response = await channelEvents.Reader.ReadAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(5)); }
            while (response.GetProperty("type").GetString() != "observed");
            var live = response.GetProperty("request").GetProperty("settings");
            Check(live.GetProperty("touch").GetBoolean() == liveTouch && !live.GetProperty("ime").GetBoolean() &&
                live.GetProperty("read_only").GetBoolean() && !live.GetProperty("files").GetBoolean(),
                "EngineChannel live native touch toggle changed or lost independent policies");
        }
    }
    Console.WriteLine("PASS: separate-process native touch startup and live on/off settings retain explicit booleans and independent policies");
    foreach (bool initial in new[] { false, true })
    {
        var settings = new ClientSettings { Pen = initial, PenPressureGamma = .75, Gamepads = !initial,
            GamepadRumble = false, GamepadDeadzone = 23, Touch = true, Ime = false, ReadOnly = true, Files = false };
        var messages = Channel.CreateUnbounded<JsonElement>();
        await using var engine = await EngineChannel.StartAsync("dotnet", "127.0.0.1", 49090,
            "test-input-" + new string('e', 40), settings, value => messages.Writer.TryWrite(value), _ => { },
            default, [Assembly.GetExecutingAssembly().Location]);
        var startup = await messages.Reader.ReadAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(5));
        Check(startup.GetProperty("type").GetString() == "bootstrap_settings", "missing professional input startup observation");
        var serialized = startup.GetProperty("settings");
        Check(serialized.GetProperty("pen").GetBoolean() == initial && serialized.GetProperty("pen_pressure_gamma").GetDouble() == .75 &&
            serialized.GetProperty("gamepads").GetBoolean() == !initial && !serialized.GetProperty("gamepad_rumble").GetBoolean() &&
            serialized.GetProperty("gamepad_deadzone").GetInt32() == 23, "professional startup settings did not cross process boundary");
        foreach (var liveSettings in new[] { settings with { Pen = !initial, PenPressureGamma = 2 },
                     settings with { Gamepads = initial, GamepadRumble = true, GamepadDeadzone = 0 } })
        {
            await engine.SendAsync(new { type = "settings", settings = liveSettings });
            JsonElement response;
            do { response = await messages.Reader.ReadAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(5)); }
            while (response.GetProperty("type").GetString() != "observed");
            var actualSettings = response.GetProperty("request").GetProperty("settings");
            Check(actualSettings.GetProperty("pen").GetBoolean() == liveSettings.Pen &&
                actualSettings.GetProperty("pen_pressure_gamma").GetDouble() == liveSettings.PenPressureGamma &&
                actualSettings.GetProperty("gamepads").GetBoolean() == liveSettings.Gamepads &&
                actualSettings.GetProperty("gamepad_rumble").GetBoolean() == liveSettings.GamepadRumble &&
                actualSettings.GetProperty("gamepad_deadzone").GetInt32() == liveSettings.GamepadDeadzone,
                "professional live settings lost independent feature toggles or calibration");
            Check(actualSettings.GetProperty("touch").GetBoolean() && !actualSettings.GetProperty("ime").GetBoolean() &&
                actualSettings.GetProperty("read_only").GetBoolean() && !actualSettings.GetProperty("files").GetBoolean(),
                "professional live settings altered unrelated input policies");
        }
    }
    Console.WriteLine("PASS: separate-process pen/gamepad startup and independent live toggles carry pressure, deadzone and rumble without changing touch/read-only/IME/files");

    string silentMarker = Path.Combine(directory, "silent-worker.pid");
    using (var cancellation = new CancellationTokenSource())
    {
        var startup = EngineChannel.StartAsync("dotnet", "127.0.0.1", 49090, "test-secret-" + new string('c', 40),
            new(), _ => { }, _ => { }, cancellation.Token,
            [Assembly.GetExecutingAssembly().Location, "--silent-engine", silentMarker]);
        int silentProcessId = 0;
        for (int i = 0; i < 250; i++)
        {
            try { if (File.Exists(silentMarker) && int.TryParse(File.ReadAllText(silentMarker), out silentProcessId)) break; }
            catch (IOException) { }
            await Task.Delay(20);
        }
        Check(silentProcessId > 0, "silent worker never received bootstrap");
        using var silentWorker = System.Diagnostics.Process.GetProcessById(silentProcessId);
        cancellation.Cancel();
        try
        {
            await Reject<OperationCanceledException>(async () =>
            {
                await using var unexpected = await startup.WaitAsync(TimeSpan.FromSeconds(8));
            });
            Check(silentWorker.HasExited, "cancelled startup left its worker alive");
        }
        finally
        {
            if (!silentWorker.HasExited) silentWorker.Kill(true);
            try { await startup.WaitAsync(TimeSpan.FromSeconds(4)); } catch (OperationCanceledException) { }
        }
    }
    Console.WriteLine("PASS: cancellation of a silent connected worker is bounded and terminates it without waiting for live stderr EOF");

    // Connection lookup, Windows Terminal fragments, shell framing, and Control IPC tests.
    Check(!new ClientSettings().WindowsTerminalProfile, "Windows Terminal profile sync must default to off");
    var wtFirst = directProfile with { Id = Guid.Parse("11111111-2222-3333-4444-555555555555"), Name = "Studio Linux",
        Settings = new ClientSettings { WindowsTerminalProfile = true } };
    var wtSecond = directProfile with { Id = Guid.Parse("66666666-7777-8888-9999-aaaaaaaaaaaa"), Name = "Gaming Box",
        Settings = new ClientSettings { WindowsTerminalProfile = false } };
    var wtUnpaired = wtFirst with { Id = Guid.Parse("bbbbbbbb-cccc-dddd-eeee-ffffffffffff"), Name = "Unpaired", ClientId = "" };
    Check(ProfileStore.FindConnection([wtFirst, wtSecond], wtFirst.Id.ToString("D")).Id == wtFirst.Id, "FindConnection by GUID failed");
    Check(ProfileStore.FindConnection([wtFirst, wtSecond], "studio linux").Id == wtFirst.Id, "FindConnection by case-insensitive name failed");
    await Reject<KeyNotFoundException>(() => { _ = ProfileStore.FindConnection([wtFirst], "missing"); return Task.CompletedTask; });
    await Reject<ArgumentException>(() => { _ = ProfileStore.FindConnection([wtFirst, wtSecond with { Name = "Studio Linux" }], "Studio Linux"); return Task.CompletedTask; });

    Guid fragGuidA = WindowsTerminalFragments.GenerateProfileGuid(wtFirst.Id);
    Guid fragGuidB = WindowsTerminalFragments.GenerateProfileGuid(wtFirst.Id);
    Check(fragGuidA == fragGuidB && fragGuidA != wtFirst.Id, "fragment profile GUID must be deterministic UUIDv5");
    Check(((fragGuidA.ToByteArray()[7] >> 4) & 0x0F) == 5, "fragment profile GUID must carry UUID version 5");

    string fragDir = Path.Combine(directory, "wt-fragments", "Waybridge");
    WindowsTerminalFragments.Sync([wtFirst, wtSecond, wtUnpaired], @"C:\Apps\Waybridge\waybridge.exe", @"C:\Apps\Waybridge\Assets\waybridge.png", fragDir);
    string fragPath = Path.Combine(fragDir, "profiles.json");
    Check(File.Exists(fragPath), "Windows Terminal fragment file was not created");
    byte[] fragBytes = await File.ReadAllBytesAsync(fragPath);
    Check(!(fragBytes.Length >= 3 && fragBytes[0] == 0xEF && fragBytes[1] == 0xBB && fragBytes[2] == 0xBF), "Windows Terminal fragment must be UTF-8 without BOM");
    using (var fragDoc = JsonDocument.Parse(fragBytes))
    {
        var list = fragDoc.RootElement.GetProperty("profiles");
        Check(list.ValueKind == JsonValueKind.Array && list.GetArrayLength() == 1, "fragment must only include paired profiles with sync enabled");
        var entry = list[0];
        Check(entry.GetProperty("guid").GetString() == "{" + fragGuidA.ToString("D") + "}", "fragment guid mismatch");
        Check(entry.GetProperty("name").GetString() == "Waybridge · Studio Linux", "fragment name mismatch");
        Check(entry.GetProperty("commandline").GetString() == $"\"C:\\Apps\\Waybridge\\waybridge.exe\" shell --connection {wtFirst.Id:D}", "fragment commandline mismatch");
        Check(entry.GetProperty("icon").GetString() == @"C:\Apps\Waybridge\Assets\waybridge.png", "fragment icon mismatch");
    }
    WindowsTerminalFragments.Sync([wtFirst with { Settings = wtFirst.Settings with { WindowsTerminalProfile = false } }],
        @"C:\Apps\Waybridge\waybridge.exe", null, fragDir);
    Check(!File.Exists(fragPath) && !Directory.Exists(fragDir), "disabling all fragment toggles must clean up profiles.json");
    Console.WriteLine("PASS: connection lookup and Windows Terminal JSON fragment generation/cleanup");

    using (var frameStream = new MemoryStream())
    {
        await ShellProtocol.WriteFrameAsync(frameStream, ShellProtocol.KindData, Encoding.UTF8.GetBytes("hello-pty"), CancellationToken.None);
        await ShellProtocol.WriteResizeAsync(frameStream, 140, 42, CancellationToken.None);
        await ShellProtocol.WriteFrameAsync(frameStream, ShellProtocol.KindPing, ReadOnlyMemory<byte>.Empty, CancellationToken.None);
        await ShellProtocol.WriteFrameAsync(frameStream, ShellProtocol.KindExit, new byte[] { 0, 0, 0, 9, ShellProtocol.ReasonSessionEnded }, CancellationToken.None);
        frameStream.Position = 0;
        var f1 = await ShellProtocol.ReadFrameAsync(frameStream, CancellationToken.None);
        var f2 = await ShellProtocol.ReadFrameAsync(frameStream, CancellationToken.None);
        var f3 = await ShellProtocol.ReadFrameAsync(frameStream, CancellationToken.None);
        var f4 = await ShellProtocol.ReadFrameAsync(frameStream, CancellationToken.None);
        var f5 = await ShellProtocol.ReadFrameAsync(frameStream, CancellationToken.None);
        Check(f1?.Kind == ShellProtocol.KindData && Encoding.UTF8.GetString(f1.Value.Payload) == "hello-pty", "DATA frame round-trip failed");
        Check(f2?.Kind == ShellProtocol.KindResize && f2.Value.Payload.SequenceEqual(new byte[] { 0, 140, 0, 42 }), "RESIZE frame round-trip failed");
        Check(f3?.Kind == ShellProtocol.KindPing && f3.Value.Payload.Length == 0, "PING frame round-trip failed");
        Check(f4?.Kind == ShellProtocol.KindExit && ShellProtocol.ParseExit(f4.Value.Payload) == (9, ShellProtocol.ReasonSessionEnded), "EXIT frame round-trip failed");
        Check(f5 is null, "expected EOF after final frame");
    }
    using (var combined = new MemoryStream())
    {
        await combined.WriteAsync(Encoding.UTF8.GetBytes("{\"id\":1,\"ok\":true}\n"));
        await ShellProtocol.WriteFrameAsync(combined, ShellProtocol.KindData, Encoding.UTF8.GetBytes("pipelined"), CancellationToken.None);
        combined.Position = 0;
        var lineReader = new JsonLines(combined, 4096);
        var header = await lineReader.ReadAsync(CancellationToken.None);
        Check(header?.GetProperty("ok").GetBoolean() == true, "JSON line handshake failed");
        byte[] leftover = lineReader.TakeBufferedBytes();
        Check(leftover.Length > 0, "JsonLines did not preserve pipelined binary prefix");
        using var tail = new MemoryStream(leftover);
        var pipelined = await ShellProtocol.ReadFrameAsync(tail, CancellationToken.None);
        Check(pipelined?.Kind == ShellProtocol.KindData && Encoding.UTF8.GetString(pipelined.Value.Payload) == "pipelined", "pipelined frame lost");
    }
    Console.WriteLine("PASS: shell binary framing and pipelined handshake buffer handoff");

    string ipcPipe = ControlIpc.PipeName(Path.Combine(directory, "ipc-state"));
    Check(ipcPipe == ControlIpc.PipeName(Path.Combine(directory, "ipc-state") + Path.DirectorySeparatorChar), "IPC pipe name must normalize trailing separators");
    using (var ipcCts = new CancellationTokenSource(TimeSpan.FromSeconds(5)))
    {
        var serverTask = Task.Run(async () =>
        {
            await using var server = new NamedPipeServerStream(ipcPipe, PipeDirection.InOut, 1, PipeTransmissionMode.Byte,
                PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
            await server.WaitForConnectionAsync(ipcCts.Token);
            var req = await new JsonLines(server, 4096).ReadAsync(ipcCts.Token);
            Check(req?.GetProperty("op").GetString() == "ensure_connected" &&
                req?.GetProperty("profile_id").GetString() == wtFirst.Id.ToString("D"), "IPC request mismatch");
            await server.WriteAsync(Wire.Encode(new { ok = true, session = "waybridge-7" }), ipcCts.Token);
            await server.FlushAsync(ipcCts.Token);
            await Task.Delay(30, ipcCts.Token);
            await server.WriteAsync(Wire.Encode(new { @event = "disconnected", reason = "Disconnected by user" }), ipcCts.Token);
            await server.FlushAsync(ipcCts.Token);
        }, ipcCts.Token);
        await using var ipcClient = await ControlIpcClient.ConnectAndEnsureAsync(ipcPipe, wtFirst.Id, TimeSpan.FromSeconds(3), ipcCts.Token);
        Check(ipcClient.Session == "waybridge-7", "IPC session mismatch");
        string disconnectReason = await ipcClient.WaitForDisconnectAsync(ipcCts.Token);
        Check(disconnectReason == "Disconnected by user", "IPC disconnect notification mismatch: " + disconnectReason);
        await serverTask;
    }
    Console.WriteLine("PASS: Control Center local IPC ensure_connected and disconnect broadcast");

    var defaultMediaProfile = new ConnectionProfile { Name = "Media Box", Host = "10.0.0.5" };
    Check(defaultMediaProfile.Settings.MediaControls, "media controls must default to enabled");
    var disabledMediaJson = JsonSerializer.Serialize(defaultMediaProfile with { Settings = defaultMediaProfile.Settings with { MediaControls = false } }, ProfileStore.Json);
    Check(disabledMediaJson.Contains("\"media_controls\": false", StringComparison.Ordinal), "media_controls must serialize in snake_case");
    var reloadedMedia = JsonSerializer.Deserialize<ConnectionProfile>(disabledMediaJson, ProfileStore.Json)!;
    Check(!reloadedMedia.Settings.MediaControls, "media_controls false must round-trip");

    using (var stateDoc = JsonDocument.Parse("""
        {
          "type": "media_state",
          "epoch": 3,
          "player": "org.mpris.MediaPlayer2.chromium.instance42",
          "generation": 7,
          "identity": "Chromium",
          "desktop_entry": "chromium",
          "status": "Playing",
          "title": "Test Song",
          "artists": ["Artist One", "Artist Two"],
          "album": "Test Album",
          "album_artists": [],
          "track_id": "/org/mpris/MediaPlayer2/Track/1",
          "length_us": 180000000,
          "position_us": 30000000,
          "rate": 1.0,
          "can_control": true,
          "can_play": true,
          "can_pause": true,
          "can_go_next": true,
          "can_go_previous": false,
          "can_seek": true,
          "art_revision": 4,
          "read_only": false
        }
        """))
    {
        Check(MediaControlsModel.TryParseState(stateDoc.RootElement, out var state) && state is not null, "valid media_state must parse");
        Check(state!.DisplayTitle == "Test Song" && state.DisplayArtist == "Artist One, Artist Two" && state.DisplayAlbum == "Test Album", "metadata display mapping failed");
        Check(state.EffectiveCanPlay && state.EffectiveCanPause && state.EffectiveCanNext && !state.EffectiveCanPrevious && state.EffectiveCanSeek, "capability flags mismatch");
        var pauseCmd = MediaControlsModel.BuildActionCommand(state, "pause");
        Check(pauseCmd is not null && (string?)pauseCmd["action"] == "pause" && (ulong?)pauseCmd["epoch"] == 3 && (ulong?)pauseCmd["generation"] == 7, "pause command invalid");
        Check(MediaControlsModel.BuildActionCommand(state, "previous") is null, "disabled previous action must be blocked");
        var seekCmd = MediaControlsModel.BuildSeekCommand(state, 999_000_000);
        Check(seekCmd is not null && (long?)seekCmd["position_us"] == 180_000_000 && (string?)seekCmd["track_id"] == "/org/mpris/MediaPlayer2/Track/1", "seek command must clamp to length");
        var readOnlyState = state with { ReadOnly = true };
        Check(!readOnlyState.EffectiveCanPlay && !readOnlyState.EffectiveCanSeek &&
            MediaControlsModel.BuildActionCommand(readOnlyState, "pause") is null &&
            MediaControlsModel.BuildSeekCommand(readOnlyState, 10_000_000) is null, "read_only must disable all media controls");

        byte[] pngHeader = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13];
        using var artDoc = JsonDocument.Parse(JsonSerializer.Serialize(new
        {
            type = "media_art", epoch = 3, player = state.Player, generation = 7, revision = 4,
            mime = "image/png", data = Convert.ToBase64String(pngHeader)
        }));
        Check(MediaControlsModel.TryParseArt(artDoc.RootElement, state, out var artBytes, out var artMime, out var artRev) &&
            artMime == "image/png" && artRev == 4 && artBytes.SequenceEqual(pngHeader), "valid PNG media_art must parse");

        using var wrongRevArt = JsonDocument.Parse(JsonSerializer.Serialize(new
        {
            type = "media_art", epoch = 3, player = state.Player, generation = 7, revision = 5,
            mime = "image/png", data = Convert.ToBase64String(pngHeader)
        }));
        Check(!MediaControlsModel.TryParseArt(wrongRevArt.RootElement, state, out _, out _, out _), "stale revision media_art must be rejected");

        using var wrongMimeArt = JsonDocument.Parse(JsonSerializer.Serialize(new
        {
            type = "media_art", epoch = 3, player = state.Player, generation = 7, revision = 4,
            mime = "image/jpeg", data = Convert.ToBase64String(pngHeader)
        }));
        Check(!MediaControlsModel.TryParseArt(wrongMimeArt.RootElement, state, out _, out _, out _), "mismatched magic bytes must be rejected");
    }
    Console.WriteLine("PASS: remote media controls model, settings, artwork validation, and read-only gating");

    using (var sessionsDoc = JsonDocument.Parse("""
        [
          {
            "name": "waybridge-0",
            "pid": 4321,
            "started": "998877",
            "port": 41234,
            "uptime_seconds": 3725,
            "state_available": true,
            "viewer_connected": false,
            "windows": [
              { "id": 1, "title": "Firefox", "app_id": "firefox", "x11": false }
            ],
            "background_apps": [
              { "id": "org.telegram.desktop/StatusNotifierItem", "app_id": "org.telegram.desktop", "title": "Telegram", "status": "Active" }
            ],
            "processes": [
              { "pid": 5500, "name": "chrome", "app_id": "google-chrome.desktop", "count": 12 }
            ]
          },
          {
            "name": "waybridge-legacy",
            "pid": 9999,
            "started": "112233",
            "port": 41235
          }
        ]
        """))
    {
        var parsedSessions = RemoteSessionModel.ParseList(sessionsDoc.RootElement);
        Check(parsedSessions.Count == 2, "expected two parsed sessions");
        var detailed = parsedSessions[0];
        Check(detailed.Name == "waybridge-0" && detailed.Pid == 4321 && detailed.Started == "998877" &&
            detailed.DetailsAvailable && detailed.ViewerConnected == false && detailed.UptimeSeconds == 3725, "detailed session fields mismatch");
        Check(detailed.Windows.Count == 1 && detailed.Windows[0].Title == "Firefox" && !detailed.Windows[0].X11, "session window parse failed");
        Check(detailed.BackgroundApps.Count == 1 && detailed.BackgroundApps[0].Title == "Telegram", "session background app parse failed");
        Check(detailed.Processes.Count == 1 && detailed.Processes[0].Name == "chrome" && detailed.Processes[0].Count == 12, "session process parse failed");
        var legacy = parsedSessions[1];
        Check(legacy.Name == "waybridge-legacy" && !legacy.DetailsAvailable && legacy.ViewerConnected is null && legacy.Windows.Count == 0, "legacy session parse failed");
        Localization.Initialize("en");
        Check(RemoteSessionModel.FormatUptime(30) == "less than 1 min" &&
            RemoteSessionModel.FormatUptime(600) == "10 min" &&
            RemoteSessionModel.FormatUptime(3725) == "1 h 2 min" &&
            RemoteSessionModel.FormatUptime(90000) == "1 d 1 h", "uptime formatting failed");
        Localization.Initialize("system");
    }
    Console.WriteLine("PASS: remote session overview parsing, legacy fallback, and uptime formatting");

    {
        var parsedEnv = ApplicationEditModel.ParseEnvironment("# comment\nHTTP_PROXY=http://127.0.0.1:17890\nMSG=a=b c\n");
        Check(parsedEnv.Count == 2 && parsedEnv["HTTP_PROXY"] == "http://127.0.0.1:17890" && parsedEnv["MSG"] == "a=b c",
            "environment parsing failed");
        Check(ApplicationEditModel.FormatEnvironment(parsedEnv).Contains("HTTP_PROXY=http://127.0.0.1:17890", StringComparison.Ordinal),
            "environment formatting failed");
        var parsedUnset = ApplicationEditModel.ParseUnsetEnvironment("NO_PROXY, ALL_PROXY\nNO_PROXY");
        Check(parsedUnset.Count == 2 && parsedUnset[0] == "NO_PROXY" && parsedUnset[1] == "ALL_PROXY",
            "unset_env parsing failed");
        bool badEnvRejected = false;
        try { ApplicationEditModel.ParseEnvironment("1INVALID=val"); }
        catch (ArgumentException) { badEnvRejected = true; }
        Check(badEnvRejected, "invalid environment variable name should be rejected");
        bool missingEqRejected = false;
        try { ApplicationEditModel.ParseEnvironment("NO_EQUALS_SIGN"); }
        catch (ArgumentException) { missingEqRejected = true; }
        Check(missingEqRejected, "missing equals sign should be rejected");
    }
    Console.WriteLine("PASS: application edit environment parsing and validation");

}
finally { Directory.Delete(directory, true); }
