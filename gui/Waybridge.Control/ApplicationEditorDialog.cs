using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Waybridge.Control.Core;

namespace Waybridge.Control;

internal sealed partial class MainWindow
{
    private async Task EditApplicationAsync(RemoteApplication app)
    {
        if (activeDialog is not null)
            throw new InvalidOperationException(Tr("Close the current dialog first"));
        var profile = selected;
        string? credential = secrets.Read(profile.Id);
        if (credential is null)
            throw new InvalidOperationException(Tr("Pair with this Linux service or restore the saved device credentials"));

        var agent = new DirectAgent(profile, credential);
        string? activeSession = controller.Connected && controller.ActiveProfileId == profile.Id ? profile.Session : null;

        ApplicationDetails details;
        using (var loadCts = new CancellationTokenSource(TimeSpan.FromSeconds(15)))
            details = await ApplicationEditModel.GetDetailsAsync(agent, app.Id, activeSession, loadCts.Token);

        var scopeBox = new ComboBox { HorizontalAlignment = HorizontalAlignment.Stretch };
        scopeBox.Items.Add(new ComboBoxItem { Tag = ApplicationEditModel.ScopeWaybridge, Content = Tr("Waybridge only (~/.config/waybridge/desktop-overrides)") });
        scopeBox.Items.Add(new ComboBoxItem { Tag = ApplicationEditModel.ScopeUserDesktop, Content = Tr("Linux desktop (~/.local/share/applications)") });

        var actionBox = new ComboBox { HorizontalAlignment = HorizontalAlignment.Stretch };
        var actionField = Field(L("Target entry"), actionBox);

        var nameBox = new TextBox();
        var commentBox = new TextBox();
        var commentField = Field(L("Comment"), commentBox);
        var iconBox = new TextBox();
        var execBox = new TextBox();
        var extraArgvBox = new TextBox { PlaceholderText = Tr("For example, --ozone-platform=wayland") };
        var extraArgvField = Field(L("Additional arguments"), extraArgvBox);
        var cwdBox = new TextBox { PlaceholderText = Tr("Absolute Linux directory (optional)") };
        var envBox = new TextBox
        {
            AcceptsReturn = true,
            TextWrapping = TextWrapping.NoWrap,
            MinHeight = 84,
            MaxHeight = 160,
            PlaceholderText = "HTTP_PROXY=http://127.0.0.1:17890"
        };
        var unsetEnvBox = new TextBox
        {
            AcceptsReturn = true,
            TextWrapping = TextWrapping.Wrap,
            MinHeight = 48,
            MaxHeight = 100,
            PlaceholderText = "NO_PROXY"
        };
        var unsetEnvField = Field(L("Unset environment variables"), unsetEnvBox);
        var terminalBox = new CheckBox { Content = Tr("Run in terminal") };
        var forceExecBox = new CheckBox { Content = Tr("Force Exec launch (bypass D-Bus activation)") };

        var summaryText = Muted("");
        summaryText.IsTextSelectionEnabled = true;
        var layeringNotice = new InfoBar
        {
            Severity = InfoBarSeverity.Informational,
            IsClosable = false,
            IsOpen = false
        };
        var previewText = Muted("");
        previewText.IsTextSelectionEnabled = true;
        var issueBar = new InfoBar { Severity = InfoBarSeverity.Error, IsClosable = false };

        var previewButton = Button(L("Preview"));
        var resetButton = Button(L("Reset this scope"));
        bool dialogBusy = false;

        string SelectedScope() =>
            (scopeBox.SelectedItem as ComboBoxItem)?.Tag as string ?? ApplicationEditModel.ScopeWaybridge;

        string? SelectedAction() =>
            SelectedScope() == ApplicationEditModel.ScopeWaybridge
                ? (actionBox.SelectedItem as ComboBoxItem)?.Tag as string
                : null;

        void RebuildActionItems()
        {
            string? previous = (actionBox.SelectedItem as ComboBoxItem)?.Tag as string;
            actionBox.Items.Clear();
            actionBox.Items.Add(new ComboBoxItem { Tag = null, Content = Tr("Default launch ([default])") });
            foreach (var action in details.App.Actions)
                actionBox.Items.Add(new ComboBoxItem { Tag = action.Id, Content = $"{action.Name} ({action.Id})" });
            actionBox.SelectedIndex = 0;
            if (!string.IsNullOrEmpty(previous))
            {
                for (int i = 1; i < actionBox.Items.Count; i++)
                {
                    if (actionBox.Items[i] is ComboBoxItem item && string.Equals(item.Tag as string, previous, StringComparison.Ordinal))
                    {
                        actionBox.SelectedIndex = i;
                        break;
                    }
                }
            }
            actionField.Visibility = SelectedScope() == ApplicationEditModel.ScopeWaybridge && details.App.Actions.Count > 0
                ? Visibility.Visible
                : Visibility.Collapsed;
        }

        void RenderSummary()
        {
            var lines = new List<string>
            {
                Tr("Desktop ID · {0}", details.DesktopId),
                Tr("Active file · {0}", details.ActivePath)
            };
            if (!string.IsNullOrWhiteSpace(details.App.GenericName))
                lines.Add(Tr("Generic name · {0}", details.App.GenericName));
            if (!string.IsNullOrWhiteSpace(details.App.Comment))
                lines.Add(Tr("Comment · {0}", details.App.Comment));
            if (details.App.Categories.Count > 0)
                lines.Add(Tr("Categories · {0}", string.Join(", ", details.App.Categories)));
            if (!string.IsNullOrWhiteSpace(details.App.StartupWmClass))
                lines.Add(Tr("WM class · {0}", details.App.StartupWmClass));
            lines.Add(Tr("User desktop file · {0}", details.HasUserDesktop ? details.UserDesktopPath : Tr("Not created")));
            lines.Add(Tr("Waybridge override · {0}", details.HasOverride ? details.OverridePath : Tr("None")));
            summaryText.Text = string.Join("\n", lines);

            if (details.HasUserDesktop && details.HasOverride)
            {
                layeringNotice.Message = Tr("Both a user .desktop file and a Waybridge TOML override exist. Waybridge applies the TOML override on top of the .desktop file.");
                layeringNotice.IsOpen = true;
            }
            else
            {
                layeringNotice.IsOpen = false;
            }
        }

        void RenderEffectivePreview(EffectiveLaunchSummary effective, string? targetPath = null, bool willDelete = false)
        {
            var lines = new List<string>();
            if (!string.IsNullOrWhiteSpace(targetPath))
                lines.Add(willDelete ? Tr("Target file (will be removed) · {0}", targetPath) : Tr("Target file · {0}", targetPath));
            lines.Add(Tr("Effective command · {0}", string.IsNullOrWhiteSpace(effective.Exec) ? Tr("D-Bus activation") : effective.Exec));
            lines.Add(Tr("Working directory · {0}", effective.Cwd));
            lines.Add(Tr("Activation · {0}", effective.Activation));
            if (effective.EnvKeys.Count > 0)
                lines.Add(Tr("Override env keys · {0}", string.Join(", ", effective.EnvKeys)));
            if (effective.UnsetEnv.Count > 0)
                lines.Add(Tr("Unset env keys · {0}", string.Join(", ", effective.UnsetEnv)));
            previewText.Text = string.Join("\n", lines);
        }

        void PopulateForm()
        {
            string scope = SelectedScope();
            bool isWaybridge = scope == ApplicationEditModel.ScopeWaybridge;
            actionField.Visibility = isWaybridge && details.App.Actions.Count > 0 ? Visibility.Visible : Visibility.Collapsed;
            commentField.Visibility = isWaybridge ? Visibility.Collapsed : Visibility.Visible;
            extraArgvField.Visibility = isWaybridge ? Visibility.Visible : Visibility.Collapsed;
            unsetEnvField.Visibility = isWaybridge ? Visibility.Visible : Visibility.Collapsed;

            if (isWaybridge)
            {
                string? action = SelectedAction();
                WaybridgeOverrideSection? section = action is null
                    ? details.WaybridgeOverride.Default
                    : details.WaybridgeOverride.Actions.GetValueOrDefault(action);
                nameBox.PlaceholderText = details.DesktopEntry.Name;
                nameBox.Text = section?.Name ?? "";
                iconBox.PlaceholderText = details.DesktopEntry.Icon;
                iconBox.Text = section?.Icon ?? "";
                execBox.PlaceholderText = details.DesktopEntry.RawExec;
                execBox.Text = section?.Exec ?? "";
                extraArgvBox.Text = section?.ExtraArgv is { Count: > 0 }
                    ? string.Join(" ", section.ExtraArgv.Select(arg => arg.Any(char.IsWhiteSpace) ? $"\"{arg.Replace("\"", "\\\"")}\"" : arg))
                    : "";
                cwdBox.Text = section?.Cwd ?? "";
                envBox.Text = ApplicationEditModel.FormatEnvironment(section?.Env);
                unsetEnvBox.Text = ApplicationEditModel.FormatUnsetEnvironment(section?.UnsetEnv);
                terminalBox.IsChecked = section?.Terminal ?? details.DesktopEntry.Terminal;
                forceExecBox.IsChecked = string.Equals(section?.LaunchMode, "exec", StringComparison.Ordinal);
                resetButton.IsEnabled = !dialogBusy && details.HasOverride;
            }
            else
            {
                nameBox.PlaceholderText = "";
                nameBox.Text = details.DesktopEntry.Name;
                commentBox.Text = details.DesktopEntry.Comment;
                iconBox.PlaceholderText = "";
                iconBox.Text = details.DesktopEntry.Icon;
                execBox.PlaceholderText = "";
                execBox.Text = details.DesktopEntry.Exec;
                cwdBox.Text = details.DesktopEntry.Cwd;
                envBox.Text = ApplicationEditModel.FormatEnvironment(details.DesktopEntry.Env);
                terminalBox.IsChecked = details.DesktopEntry.Terminal;
                forceExecBox.IsChecked = !details.DesktopEntry.DbusActivatable;
                resetButton.IsEnabled = !dialogBusy && details.CanResetUserDesktop;
            }
            issueBar.IsOpen = false;
        }

        ApplicationEditFields CollectFields()
        {
            string scope = SelectedScope();
            var env = ApplicationEditModel.ParseEnvironment(envBox.Text);
            string? cwd = OptionalDirectory(cwdBox.Text);

            if (scope == ApplicationEditModel.ScopeWaybridge)
            {
                var unset = ApplicationEditModel.ParseUnsetEnvironment(unsetEnvBox.Text);
                string[]? extra = string.IsNullOrWhiteSpace(extraArgvBox.Text) ? null : ParseLaunchArguments(extraArgvBox.Text);
                bool terminalChanged = terminalBox.IsChecked == true != details.DesktopEntry.Terminal;
                return new ApplicationEditFields(
                    Name: string.IsNullOrWhiteSpace(nameBox.Text) ? null : nameBox.Text.Trim(),
                    Icon: string.IsNullOrWhiteSpace(iconBox.Text) ? null : iconBox.Text.Trim(),
                    Exec: string.IsNullOrWhiteSpace(execBox.Text) ? null : execBox.Text.Trim(),
                    ExtraArgv: extra,
                    Cwd: cwd,
                    Env: env.Count > 0 ? env : null,
                    UnsetEnv: unset.Count > 0 ? unset : null,
                    Terminal: terminalChanged ? terminalBox.IsChecked == true : null,
                    LaunchMode: forceExecBox.IsChecked == true ? "exec" : null);
            }

            if (string.IsNullOrWhiteSpace(nameBox.Text))
                throw new ArgumentException(Tr("Application name cannot be empty"));
            if (string.IsNullOrWhiteSpace(execBox.Text))
                throw new ArgumentException(Tr("Exec command cannot be empty"));
            return new ApplicationEditFields(
                Name: nameBox.Text.Trim(),
                Comment: commentBox.Text.Trim(),
                Icon: iconBox.Text.Trim(),
                Exec: execBox.Text.Trim(),
                Cwd: cwd ?? "",
                Env: env,
                Terminal: terminalBox.IsChecked == true,
                LaunchMode: forceExecBox.IsChecked == true ? "exec" : "desktop");
        }

        scopeBox.SelectedIndex = details.DefaultScope == ApplicationEditModel.ScopeUserDesktop ? 1 : 0;
        RebuildActionItems();
        RenderSummary();
        RenderEffectivePreview(details.Effective);
        PopulateForm();

        scopeBox.SelectionChanged += (_, _) => PopulateForm();
        actionBox.SelectionChanged += (_, _) => PopulateForm();

        void SetBusy(bool value)
        {
            dialogBusy = value;
            scopeBox.IsEnabled = !value;
            actionBox.IsEnabled = !value;
            previewButton.IsEnabled = !value;
            resetButton.IsEnabled = !value && (SelectedScope() == ApplicationEditModel.ScopeWaybridge
                ? details.HasOverride
                : details.CanResetUserDesktop);
        }

        previewButton.Click += async (_, _) =>
        {
            if (dialogBusy) return;
            issueBar.IsOpen = false;
            SetBusy(true);
            try
            {
                var fields = CollectFields();
                using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(15));
                var preview = await ApplicationEditModel.PreviewEditAsync(
                    agent, details.DesktopId, SelectedScope(), SelectedAction(), reset: false, fields, activeSession, cts.Token);
                RenderEffectivePreview(preview.Effective, preview.TargetPath, preview.WillDelete);
            }
            catch (Exception error)
            {
                issueBar.Message = error.Message;
                issueBar.IsOpen = true;
            }
            finally { SetBusy(false); }
        };

        bool savedAnyChange = false;

        resetButton.Click += async (_, _) =>
        {
            if (dialogBusy) return;
            issueBar.IsOpen = false;
            SetBusy(true);
            try
            {
                using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(15));
                details = await ApplicationEditModel.SaveEditAsync(
                    agent, details.DesktopId, SelectedScope(), SelectedAction(), reset: true, fields: null, activeSession, cts.Token);
                savedAnyChange = true;
                RebuildActionItems();
                RenderSummary();
                RenderEffectivePreview(details.Effective);
                PopulateForm();
            }
            catch (Exception error)
            {
                issueBar.Message = error.Message;
                issueBar.IsOpen = true;
            }
            finally { SetBusy(false); }
        };

        var body = Column(
            Card(Column(Heading(L("Application details"), 15), summaryText, layeringNotice), new Thickness(12)),
            Field(L("Edit scope"), scopeBox),
            actionField,
            Field(L("Name"), nameBox),
            commentField,
            Field(L("Icon"), iconBox),
            Field(L("Exec command"), execBox),
            extraArgvField,
            Field(L("Working directory"), cwdBox),
            Field(L("Environment variables (KEY=VALUE per line)"), envBox),
            unsetEnvField,
            terminalBox,
            forceExecBox,
            Actions(previewButton, resetButton),
            Card(Column(Heading(L("Effective launch preview"), 15), previewText), new Thickness(12)),
            issueBar);

        var scroll = new ScrollViewer
        {
            Content = body,
            MaxHeight = 560,
            VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
            HorizontalScrollBarVisibility = ScrollBarVisibility.Disabled
        };

        var dialog = new ContentDialog
        {
            XamlRoot = root.XamlRoot,
            RequestedTheme = root.RequestedTheme,
            Title = Tr("Edit application · {0}", app.Name),
            Content = scroll,
            DefaultButton = ContentDialogButton.Primary,
            PrimaryButtonText = Tr("Save"),
            CloseButtonText = Tr("Close")
        };

        dialog.PrimaryButtonClick += async (_, args) =>
        {
            var deferral = args.GetDeferral();
            issueBar.IsOpen = false;
            SetBusy(true);
            try
            {
                var fields = CollectFields();
                using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(15));
                details = await ApplicationEditModel.SaveEditAsync(
                    agent, details.DesktopId, SelectedScope(), SelectedAction(), reset: false, fields, activeSession, cts.Token);
                savedAnyChange = true;
            }
            catch (Exception error)
            {
                issueBar.Message = error.Message;
                issueBar.IsOpen = true;
                args.Cancel = true;
            }
            finally
            {
                SetBusy(false);
                deferral.Complete();
            }
        };

        activeDialog = dialog;
        try { await dialog.ShowAsync(); }
        finally { activeDialog = null; }

        if (savedAnyChange)
        {
            Inform(Tr("Saved application settings for {0}.", details.App.Name));
            await RefreshApplicationsAsync();
        }
    }
}
