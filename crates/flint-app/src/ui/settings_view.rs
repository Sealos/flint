//! The Settings view (#739, #740, #854): Flint's preferences in a modal over the main window,
//! with a section list on the left. Edits form a [`SettingsDraft`] that waits for Save; Revert
//! drops it. Closing the modal with edits asks Discard / Keep editing, so the draft never
//! outlives it.
//!
//! Opened from Flint > Settings…, `secondary-,`, the sidebar's Settings entry and the command
//! palette. Every control is a registered action, so the palette, keys and automation reach the
//! same handlers ([`super::workspace`]'s `workspace_settings.rs`). From the keyboard, Tab and
//! Shift-Tab (or the arrows) go round the view's own controls ([`stops`]), Enter or Space works
//! the one under the cursor, and Esc closes.
//!
//! Sections so far: Appearance, Alerts (desktop notifications), Watching (the default watch
//! mode), Thresholds and Cluster overrides ([`super::settings_thresholds`]), and Logs, Paths and
//! Write safety ([`super::settings_logs_paths`]), and Network ([`super::settings_network`]), whose
//! proxy is applied on its own rather than saved with the draft. A slice that adds settings adds a [`Section`]
//! (or a block to one), its
//! [`super::settings_draft::Change`]s and its [`Stop`]s.

// module-tests: settings_view_tests.rs

use std::collections::HashMap;
use std::rc::Rc;

use flint_core::{Appearance, Keymap, Settings, WatchMode};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{
    Disableable as _, IconName, Selectable as _, Sizable as _, StyledExt as _, Theme, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::{Deserialize, Serialize};

use super::alert_center::{self, SendTestNotification};
use super::alert_reach::Reach;
use super::registry;
use super::settings_draft::{Field, SettingsDraft};
use super::settings_keep_watching::KeepWatchingColumn;
use super::settings_logs_paths::{self as logs_paths, LogsPathsFields, TextField};
use super::settings_network::{self as network, NetworkFields, NetworkStop};
use super::settings_thresholds::{
    self, KnownCluster, OverridesLayout, ThresholdStop, ThresholdsPage,
};
use super::settings_webhook::{self as webhook, WebhookFields, WebhookStop, WebhookView};
#[cfg(any(test, feature = "automation"))]
use super::view_state::SettingsState;
use super::watch_gaps::{SettingsProblem, UNTIL_RESTART};
use super::workspace::without_settings_path;

/// The key context of the Settings view, outside any text field.
pub const SETTINGS_KEYS: &str = "SettingsView && !Input";

/// The key context of a background sign-in switch's focus. Enter and Space are not Settings
/// actions there: a bound key would take Enter before the switch's own handler, which alone
/// gives or withdraws consent.
pub const SIGN_IN_SWITCH_KEYS: &str = "SignInSwitch";

/// Where Enter and Space work the control under the Settings cursor: not on a focused switch.
pub const SETTINGS_ACTIVATE_KEYS: &str = "SettingsView && !Input && !SignInSwitch";

/// The key context of the open threshold field in the Settings view. Only that field has one, so
/// the other fields keep the text field's own Escape, which leaves them for the view.
pub const SETTINGS_INPUT_KEYS: &str = "ThresholdEntry > Input";

/// The element key context [`SETTINGS_INPUT_KEYS`] matches.
pub const THRESHOLD_ENTRY: &str = "ThresholdEntry";

actions!(
    flint,
    [
        /// Open Settings over the main window.
        OpenSettings
    ]
);
actions!(
    settings,
    [
        /// Close Settings, asking first whether to discard unsaved edits.
        CloseSettings,
        /// Write the edited settings to `settings.toml`, and only those.
        SaveSettings,
        /// Drop the unsaved edits and show `settings.toml` as it is.
        RevertSettings,
        /// Move the keyboard cursor to the next control in Settings, round the view.
        NextSettingsControl,
        /// Move the keyboard cursor to the previous control in Settings, round the view.
        PreviousSettingsControl,
        /// Show `settings.toml` in the file manager.
        RevealSettingsFile,
        /// Copy the path of `settings.toml` to the clipboard.
        CopySettingsPath,
        /// Work the control under the keyboard cursor, as a click does.
        ActivateSettingsControl
    ]
);

/// Show one of the Settings sections, opening Settings if it is closed.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowSettingsSection {
    pub section: Section,
}

/// Set the appearance in the Settings draft.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditAppearance {
    pub appearance: Appearance,
}

/// Set the keymap in the Settings draft.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditKeymap {
    pub keymap: Keymap,
}

/// Go to where a watched cluster that will not alert can be made to: its alert setting, or its
/// sign-in and connection on Home.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct FixClusterAlerts {
    pub cluster: String,
}

/// Turn desktop notifications on or off in the Settings draft.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditDesktopNotifications {
    pub enabled: bool,
}

/// Set the default watch mode in the Settings draft.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditWatchMode {
    pub mode: WatchMode,
}

/// A section of the Settings view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    #[default]
    Appearance,
    Keyboard,
    Alerts,
    Watching,
    Thresholds,
    ClusterOverrides,
    Logs,
    Paths,
    Safety,
    Network,
    Webhook,
}

impl Section {
    pub const ALL: [Section; 11] = [
        Section::Appearance,
        Section::Keyboard,
        Section::Alerts,
        Section::Watching,
        Section::Thresholds,
        Section::ClusterOverrides,
        Section::Logs,
        Section::Paths,
        Section::Safety,
        Section::Network,
        Section::Webhook,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Section::Appearance => "Appearance",
            Section::Keyboard => "Keyboard",
            Section::Alerts => "Alerts",
            Section::Watching => "Watching",
            Section::Thresholds => "Thresholds",
            Section::ClusterOverrides => "Cluster overrides",
            Section::Logs => "Logs",
            Section::Paths => "Paths",
            Section::Safety => "Write safety",
            Section::Network => "Network",
            Section::Webhook => "Alert webhook",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Section::Appearance => "settings-section-appearance",
            Section::Keyboard => "settings-section-keyboard",
            Section::Alerts => "settings-section-alerts",
            Section::Watching => "settings-section-watching",
            Section::Thresholds => "settings-section-thresholds",
            Section::ClusterOverrides => "settings-section-cluster-overrides",
            Section::Logs => "settings-section-logs",
            Section::Paths => "settings-section-paths",
            Section::Safety => "settings-section-safety",
            Section::Network => "settings-section-network",
            Section::Webhook => "settings-section-webhook",
        }
    }

    /// Whether its controls edit `field`.
    pub fn holds(self, field: &Field) -> bool {
        match self {
            Section::Appearance => *field == Field::Appearance,
            Section::Keyboard => *field == Field::Keymap,
            Section::Alerts => *field == Field::DesktopNotifications,
            Section::Watching => *field == Field::WatchMode,
            Section::Thresholds => settings_thresholds::holds(field, false),
            Section::ClusterOverrides => settings_thresholds::holds(field, true),
            Section::Logs => matches!(
                field,
                Field::LogBufferLines | Field::LogBufferMib | Field::LogTotalMib
            ),
            Section::Paths => matches!(field, Field::KubeconfigPaths | Field::Path),
            Section::Safety => *field == Field::ProtectLocalClusters,
            // The proxy is applied on its own, never through the draft.
            Section::Network => false,
            // Webhooks are added and removed on their own, never through the draft.
            Section::Webhook => false,
        }
    }
}

/// A control the keyboard cursor can stand on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The header's close button.
    Close,
    /// The invalid-file banner's buttons.
    RevealFile,
    CopyPath,
    Reload,
    SaveAnyway,
    Section(Section),
    Appearance(Appearance),
    Keymap(Keymap),
    DesktopNotifications,
    SendTestNotification,
    /// What to do about the watched cluster at this position that will not alert.
    FixAlerts(usize),
    WatchMode(WatchMode),
    Threshold(ThresholdStop),
    /// A text field of the Logs or Paths section.
    Text(TextField),
    /// The Remove button of the kubeconfig file at this position.
    RemoveKubeconfig(usize),
    AddKubeconfig,
    ProtectLocalClusters,
    /// A control of the Network section.
    Network(NetworkStop),
    /// A control of the Alert webhook section.
    Webhook(WebhookStop),
    Revert,
    Save,
}

impl Stop {
    /// The element id of the control.
    pub fn id(self) -> SharedString {
        match self {
            Stop::Close => "settings-close".into(),
            Stop::RevealFile => "settings-reveal-file".into(),
            Stop::CopyPath => "settings-copy-path".into(),
            Stop::Reload => "settings-reload".into(),
            Stop::SaveAnyway => "settings-save-anyway".into(),
            Stop::Section(section) => section.id().into(),
            Stop::Appearance(Appearance::System) => "settings-appearance-system".into(),
            Stop::Appearance(Appearance::Light) => "settings-appearance-light".into(),
            Stop::Appearance(Appearance::Dark) => "settings-appearance-dark".into(),
            Stop::Keymap(Keymap::Default) => "settings-keymap-default".into(),
            Stop::Keymap(Keymap::Terminal) => "settings-keymap-terminal".into(),
            Stop::DesktopNotifications => "settings-desktop-notifications".into(),
            Stop::SendTestNotification => "settings-alerts-test".into(),
            Stop::FixAlerts(index) => format!("settings-alerts-fix-{index}").into(),
            Stop::WatchMode(WatchMode::All) => "settings-watch-all".into(),
            Stop::WatchMode(WatchMode::OnView) => "settings-watch-on-view".into(),
            Stop::Threshold(stop) => stop.id(),
            Stop::Text(field) => field.id().into(),
            Stop::RemoveKubeconfig(index) => logs_paths::remove_id(index).into(),
            Stop::AddKubeconfig => "settings-kubeconfig-add".into(),
            Stop::ProtectLocalClusters => "settings-protect-local-clusters".into(),
            Stop::Network(stop) => stop.id().into(),
            Stop::Webhook(stop) => stop.id(),
            Stop::Revert => "settings-revert".into(),
            Stop::Save => "settings-save".into(),
        }
    }
}

/// Which banners over the sections have buttons drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Banners {
    /// Over a file that is not in force, whose path is known.
    pub file: bool,
    /// Over a file changed under a pending draft.
    pub changed: bool,
}

/// The controls in the order Tab visits them, with `section` shown, the banners' buttons drawn as
/// `banners` says, Cluster overrides drawn as `overrides` says, `kubeconfigs` files in the Paths list and
/// `webhooks` saved, with `silent` watched clusters that will not alert.
pub fn stops(
    section: Section,
    banners: Banners,
    overrides: OverridesLayout,
    kubeconfigs: usize,
    webhooks: usize,
    silent: usize,
) -> Vec<Stop> {
    let mut stops = vec![Stop::Close];
    if banners.file {
        stops.extend([Stop::RevealFile, Stop::CopyPath]);
    }
    if banners.changed {
        stops.extend([Stop::Reload, Stop::SaveAnyway]);
    }
    stops.extend(Section::ALL.map(Stop::Section));
    match section {
        Section::Appearance => stops.extend(
            [Appearance::System, Appearance::Light, Appearance::Dark].map(Stop::Appearance),
        ),
        Section::Keyboard => stops.extend([Keymap::Default, Keymap::Terminal].map(Stop::Keymap)),
        Section::Alerts => {
            stops.push(Stop::DesktopNotifications);
            stops.push(Stop::SendTestNotification);
            stops.extend((0..silent).map(Stop::FixAlerts));
        }
        Section::Watching => stops.extend([WatchMode::All, WatchMode::OnView].map(Stop::WatchMode)),
        Section::Thresholds => stops.extend(
            settings_thresholds::global_stops()
                .into_iter()
                .map(Stop::Threshold),
        ),
        Section::ClusterOverrides => stops.extend(
            settings_thresholds::override_stops(&overrides)
                .into_iter()
                .map(Stop::Threshold),
        ),
        Section::Logs => stops.extend(logs_paths::logs_stops()),
        Section::Paths => stops.extend(logs_paths::paths_stops(kubeconfigs)),
        Section::Safety => stops.push(Stop::ProtectLocalClusters),
        Section::Network => stops.extend(network::stops()),
        Section::Webhook => stops.extend(webhook::stops(webhooks)),
    }
    stops.extend([Stop::Revert, Stop::Save]);
    stops
}

/// What closing or quitting does once the settings question is answered.
pub type Then = Rc<dyn Fn(&mut Window, &mut App)>;

/// A Save handed to the core, until it answers.
pub struct Saving {
    /// Closing or quitting that waits for it.
    pub after: Vec<Then>,
    pub _answer: Task<()>,
    pub _give_up: Task<()>,
}

/// What the Settings view holds while the window is open: whether the modal is open, the
/// section, and the draft, which is empty whenever the modal is closed.
pub struct SettingsPage {
    /// Whether the modal is open.
    pub open: bool,
    pub section: Section,
    pub draft: SettingsDraft,
    /// The view's own focus, for its keys.
    pub focus: FocusHandle,
    /// A Save the core has not answered yet. Its edits stay in the draft meanwhile.
    pub saving: Option<Saving>,
    /// Why the last Save did not go through, until the next edit, Save or Revert.
    pub save_note: Option<String>,
    /// The control the keyboard cursor stands on, once Tab moved it.
    pub cursor: Option<Stop>,
    /// Around each Cluster overrides row's background sign-in switch, by context: the cursor
    /// puts focus on the switch itself.
    pub sign_in_focus: HashMap<String, FocusHandle>,
    /// Thresholds and Cluster overrides: rows added, the cluster list, the field being typed.
    pub thresholds: ThresholdsPage,
    /// The Logs and Paths sections' text inputs and the kubeconfig list's note.
    pub logs_paths: LogsPathsFields,
    /// The Network section's proxy fields and the last Apply.
    pub network: NetworkFields,
    /// The Alert webhook section's preset, URL field and last note.
    pub webhook: WebhookFields,
    /// The scrolling content, so the keyboard cursor can bring a control into view.
    pub scroll: ScrollHandle,
}

impl SettingsPage {
    pub fn new(cx: &mut App) -> Self {
        Self {
            open: false,
            section: Section::default(),
            draft: SettingsDraft::default(),
            focus: cx.focus_handle(),
            saving: None,
            save_note: None,
            cursor: None,
            sign_in_focus: HashMap::new(),
            thresholds: ThresholdsPage::default(),
            logs_paths: LogsPathsFields::default(),
            network: NetworkFields::default(),
            webhook: WebhookFields::default(),
            scroll: ScrollHandle::new(),
        }
    }

    /// The view as automation reads it, over `file` (`invalid`: it could not be read), with
    /// the kubeconfig's `clusters` and their keep-watching `views`.
    #[cfg(any(test, feature = "automation"))]
    pub fn state(
        &self,
        file: &Settings,
        invalid: bool,
        clusters: &[KnownCluster],
        views: &std::collections::BTreeMap<
            flint_core::ClusterId,
            flint_core::keep_watching::KeepWatchView,
        >,
    ) -> SettingsState {
        let shown = self.draft.shown(file);
        SettingsState {
            open: self.open,
            section: self.section,
            dirty: self.draft.is_dirty(),
            edited: self.draft.edited().map(Field::key).collect(),
            appearance: appearance_name(shown.appearance),
            keymap: keymap_name(shown.keymap),
            desktop_notifications: shown.global_alerts().is_on(),
            alerts: shown.global_alerts().label(),
            alerts_refusal: None,
            alerts_delivery: None,
            alerts_test: None,
            alerts_reach: None,
            alerts_silent: Vec::new(),
            watch_mode: watch_mode_name(shown.watch_mode),
            log_buffer_lines: shown.log_buffer_lines,
            log_buffer_mib: shown.log_buffer_mib,
            log_total_mib: shown.log_total_mib,
            kubeconfig_paths: shown
                .kubeconfig_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            path: shown.path.clone(),
            protect_local_clusters: shown.protect_local_clusters,
            field_errors: TextField::ALL
                .into_iter()
                .filter_map(|field| {
                    let rejected = self.draft.rejected(&field.field())?;
                    Some((field.id(), rejected.why.clone()))
                })
                .collect(),
            kubeconfig_note: self.logs_paths.kubeconfig_note.clone(),
            thresholds: settings_thresholds::view_state(self, &shown, clusters, views),
            network: network::view_state(&self.network, &file.proxy, invalid),
            // Filled from the app by the workspace, which can read the saved webhooks.
            webhook: Default::default(),
            changed_on_disk: banner_shown(self, file),
            invalid,
            can_save: self.saving.is_none() && can_save(&self.draft, invalid),
            saving: self.saving.is_some(),
            note: self.save_note.clone(),
            cursor: self.cursor.map(|stop| stop.id().to_string()),
        }
    }
}

/// Save needs edits, none rejected, and a readable file.
pub fn can_save(draft: &SettingsDraft, invalid: bool) -> bool {
    draft.is_ready() && !invalid
}

/// Whether the "modified outside Settings" banner shows: not while a Save of ours is landing.
pub fn banner_shown(page: &SettingsPage, file: &Settings) -> bool {
    page.saving.is_none() && page.draft.changed_on_disk(file)
}

#[cfg(any(test, feature = "automation"))]
/// The name of a keymap, as `settings.toml` writes it.
#[cfg(any(test, feature = "automation"))]
pub fn keymap_name(keymap: Keymap) -> &'static str {
    match keymap {
        Keymap::Default => "default",
        Keymap::Terminal => "terminal",
    }
}

#[cfg(any(test, feature = "automation"))]
pub fn appearance_name(appearance: Appearance) -> &'static str {
    match appearance {
        Appearance::System => "system",
        Appearance::Light => "light",
        Appearance::Dark => "dark",
    }
}

#[cfg(any(test, feature = "automation"))]
pub fn watch_mode_name(mode: WatchMode) -> &'static str {
    match mode {
        WatchMode::All => "all",
        WatchMode::OnView => "on_view",
    }
}

/// The banner over a pending draft whose file changed meanwhile.
pub const CHANGED_ON_DISK: &str = "settings.toml was modified outside Settings. Reload shows the \
    file and drops your edits; Save anyway writes only the settings you edited.";

/// The footer while a value typed is not accepted.
pub const REJECTED: &str = "Some values are not accepted. Fix the fields marked in red to save.";

/// What the banner adds while the file cannot be read.
pub const FIX_TO_SAVE: &str = "Settings can't be saved until it is fixed.";

/// A `settings.toml` that is not in force, for the banner.
pub struct InvalidFile {
    pub problem: SettingsProblem,
    /// Why, as one line that quotes no value of the file.
    pub reason: String,
    /// Where it is, if known.
    pub path: Option<std::path::PathBuf>,
    /// Which clusters are watched all the same, if any.
    pub still: Option<String>,
    /// Its path was just copied.
    pub copied: bool,
}

impl InvalidFile {
    /// The reason with the whole path, which a long reason was cut before.
    fn reason_with_path(&self) -> String {
        let Some(path) = &self.path else {
            return self.reason.clone();
        };
        let path = flint_core::display::single_line(&path.display().to_string());
        if self.reason.contains(&path) {
            return self.reason.clone();
        }
        format!("{} in {path}", without_settings_path(&self.reason))
    }

    /// The banner's lines.
    fn lines(&self) -> [String; 2] {
        let still = (self.still.as_ref()).map_or_else(String::new, |still| format!(" {still}"));
        let heading = self.problem.heading();
        match self.problem {
            SettingsProblem::Invalid => [
                format!("{heading}{still} {FIX_TO_SAVE}"),
                self.reason_with_path(),
            ],
            SettingsProblem::RestartNeeded => {
                [heading.to_owned(), format!("{UNTIL_RESTART}{still}")]
            }
        }
    }
}

/// The sidebar's entry, which opens Settings. It needs no unsaved-edits dot: closing Settings
/// never leaves edits behind.
pub fn render_entry(page: &SettingsPage, theme: &Theme) -> impl IntoElement {
    h_flex()
        .id("settings-entry")
        .key_context(registry::SIDEBAR_BUTTON)
        .flex_none()
        .w_full()
        .px_2()
        .py_1()
        .border_t_1()
        .border_color(theme.sidebar_border)
        .aria_label("Settings")
        .child(
            Button::new("open-settings")
                .xsmall()
                .outline()
                .w_full()
                .icon(IconName::Settings)
                .label("Settings")
                .selected(page.open)
                .tooltip(format!(
                    "Settings ({})",
                    registry::key_hint(OPEN_SETTINGS_KEY)
                ))
                .on_click(registry::on_click(OpenSettings)),
        )
        .test_support()
}

/// The key that opens Settings: Cmd-, on macOS, Ctrl-, on Linux.
pub const OPEN_SETTINGS_KEY: &str = "secondary-,";

/// `control`, with the focus ring while the keyboard cursor stands on `stop`.
pub(super) fn ring(
    page: &SettingsPage,
    stop: Stop,
    theme: &Theme,
    control: impl IntoElement,
) -> Div {
    let on = page.cursor == Some(stop);
    div()
        .rounded_md()
        .border_2()
        .border_color(if on { theme.ring } else { theme.background })
        .child(control)
}

/// The delivery line under the alerts state: left out when it only repeats the refusal shown.
pub(super) fn delivery_note(refusal: Option<&String>, delivery: Option<String>) -> Option<String> {
    delivery.filter(|status| refusal != Some(status))
}

pub struct AlertsNotes {
    pub refusal: Option<String>,
    pub delivery: Option<String>,
    pub test: Option<String>,
    /// Which watched clusters will alert.
    pub reach: Option<Reach>,
    /// The saved alert webhooks.
    pub webhooks: WebhookView,
}

impl AlertsNotes {
    pub fn from_center(cx: &App) -> Self {
        Self {
            refusal: alert_center::refusal(cx),
            delivery: alert_center::delivery_status(cx),
            test: alert_center::test_status(cx),
            reach: Reach::from_app(cx),
            webhooks: WebhookView::from_app(cx),
        }
    }
}

/// The Settings view, over `file` as the core last reported it, with the kubeconfig's
/// `clusters` and what the Keep watching column needs: the modal's content, filling it.
pub fn render(
    page: &SettingsPage,
    file: &Settings,
    invalid_file: Option<InvalidFile>,
    clusters: &[KnownCluster],
    keep: &KeepWatchingColumn,
    notes: AlertsNotes,
    theme: &Theme,
) -> AnyElement {
    let invalid = invalid_file.is_some();
    let draft = &page.draft;
    let shown = draft.shown(file);
    let changed = banner_shown(page, file);
    v_flex()
        .id("settings-view")
        .key_context("SettingsView")
        .track_focus(&page.focus)
        .size_full()
        .child(header(page, theme))
        .when_some(invalid_file, |el, file| {
            let [heading, detail] = file.lines();
            let buttons = file.path.is_some().then(|| {
                let copy = if file.copied { "Copied" } else { "Copy Path" };
                h_flex()
                    .flex_none()
                    .gap_1()
                    .child(ring(
                        page,
                        Stop::RevealFile,
                        theme,
                        Button::new("settings-reveal-file")
                            .xsmall()
                            .label("Reveal File")
                            .on_click(registry::on_click(RevealSettingsFile)),
                    ))
                    .child(ring(
                        page,
                        Stop::CopyPath,
                        theme,
                        Button::new("settings-copy-path")
                            .xsmall()
                            .label(copy)
                            .on_click(registry::on_click(CopySettingsPath)),
                    ))
                    .into_any_element()
            });
            el.child(banner(
                "settings-invalid",
                heading,
                Some(detail),
                theme.danger,
                buttons,
                theme,
            ))
        })
        .when(changed, |el| {
            let buttons = h_flex()
                .flex_none()
                .gap_1()
                .child(ring(
                    page,
                    Stop::Reload,
                    theme,
                    Button::new("settings-reload")
                        .xsmall()
                        .label("Reload")
                        .on_click(registry::on_click(RevertSettings)),
                ))
                .child(ring(
                    page,
                    Stop::SaveAnyway,
                    theme,
                    Button::new("settings-save-anyway")
                        .xsmall()
                        .label("Save Anyway")
                        .disabled(invalid || draft.has_rejected())
                        .on_click(registry::on_click(SaveSettings)),
                ));
            el.child(banner(
                "settings-changed-on-disk",
                CHANGED_ON_DISK,
                None,
                theme.warning,
                Some(buttons.into_any_element()),
                theme,
            ))
        })
        .child(
            h_flex()
                .flex_1()
                .min_h_0()
                .child(section_list(page, theme))
                .child(
                    v_flex()
                        .id("settings-content")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_y_scroll()
                        .track_scroll(&page.scroll)
                        .p_4()
                        .gap_3()
                        .children(section_body(
                            page, &shown, invalid, clusters, keep, notes, theme,
                        )),
                ),
        )
        .child(footer(page, invalid, theme))
        .test_support()
        .into_any_element()
}

fn header(page: &SettingsPage, theme: &Theme) -> impl IntoElement {
    h_flex()
        .id("settings-header")
        .flex_none()
        .h(px(super::workspace::HEADER_HEIGHT))
        .px_3()
        .gap_2()
        .border_b_1()
        .border_color(theme.border)
        .child(div().flex_1().text_sm().font_semibold().child("Settings"))
        .child(ring(
            page,
            Stop::Close,
            theme,
            Button::new("settings-close")
                .accessibility_label("Close")
                .icon(IconName::Close)
                .xsmall()
                .ghost()
                .tooltip("Close Settings (Esc)")
                .on_click(registry::on_click(CloseSettings)),
        ))
}

fn banner(
    id: &'static str,
    text: impl Into<SharedString>,
    detail: Option<String>,
    color: Hsla,
    buttons: Option<AnyElement>,
    theme: &Theme,
) -> impl IntoElement {
    let text = text.into();
    h_flex()
        .id(id)
        .aria_label(text.clone())
        .when_some(detail.clone(), |el, detail| el.aria_description(detail))
        .flex_none()
        .gap_3()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(theme.border)
        .bg(color.opacity(0.1))
        .text_xs()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(theme.foreground)
                .child(text)
                .when_some(detail, |el, detail| {
                    el.child(div().text_color(theme.muted_foreground).child(detail))
                }),
        )
        .children(buttons)
        .test_support()
}

fn section_list(page: &SettingsPage, theme: &Theme) -> impl IntoElement {
    v_flex()
        .id("settings-sections")
        .flex_none()
        .w(px(160.))
        .h_full()
        .gap_px()
        .p_2()
        .border_r_1()
        .border_color(theme.border)
        .children(Section::ALL.map(|section| {
            let edited = page.draft.touched().any(|f| section.holds(f));
            h_flex()
                .w_full()
                .gap_1()
                .child(
                    ring(
                        page,
                        Stop::Section(section),
                        theme,
                        Button::new(section.id())
                            .xsmall()
                            .ghost()
                            .w_full()
                            .label(section.label())
                            .selected(page.section == section)
                            .on_click(registry::on_click(ShowSettingsSection { section })),
                    )
                    .flex_1(),
                )
                .when(edited, |el| {
                    el.child(super::theme::status_dot(theme.foreground, true).flex_none())
                })
        }))
}

/// How many watched clusters will alert by the settings saved, then a row for each other one with
/// its reason and what to do about it: [`logs_paths::content_row`] counts on that order.
fn reach_rows(page: &SettingsPage, reach: &Reach, theme: &Theme) -> Vec<AnyElement> {
    let text = reach.report();
    let line = div()
        .id("settings-alerts-reach")
        .aria_label(text.clone())
        .text_xs()
        .child(text)
        .test_support()
        .into_any_element();
    let silent = reach.silent().enumerate().map(|(index, silent)| {
        let stop = Stop::FixAlerts(index);
        let label = if silent.state.fixed_in_settings() {
            "Show Cluster Overrides"
        } else {
            "Show on Home"
        };
        let line = format!("{}: {}", silent.shown, silent.state.reason());
        h_flex()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "settings-alerts-silent-{index}"
                    )))
                    .aria_label(line.clone())
                    .flex_1()
                    .min_w_0()
                    .child(line)
                    .test_support(),
            )
            .child(ring(
                page,
                stop,
                theme,
                Button::new(stop.id())
                    .xsmall()
                    .label(label)
                    .accessibility_label(format!("{label} for {}", silent.shown))
                    .on_click(registry::on_click(FixClusterAlerts {
                        cluster: silent.cluster.clone(),
                    })),
            ))
            .into_any_element()
    });
    std::iter::once(line).chain(silent).collect()
}

fn section_body(
    page: &SettingsPage,
    shown: &Settings,
    invalid: bool,
    clusters: &[KnownCluster],
    keep: &KeepWatchingColumn,
    notes: AlertsNotes,
    theme: &Theme,
) -> Vec<AnyElement> {
    let draft = &page.draft;
    let one = |element: AnyElement| vec![element];
    match page.section {
        Section::Appearance => one(group(
            "Appearance",
            "Flint Light, Flint Dark, or whichever the system uses. View > Appearance changes it at \
             once; here it changes on Save.",
            draft.is_edited(&Field::Appearance),
            theme,
        )
        .child(
            h_flex().gap_1().children(
                [
                    (Appearance::System, "System"),
                    (Appearance::Light, "Light"),
                    (Appearance::Dark, "Dark"),
                ]
                .map(|(appearance, label)| {
                    let stop = Stop::Appearance(appearance);
                    ring(
                        page,
                        stop,
                        theme,
                        Button::new(stop.id())
                            .small()
                            .label(label)
                            .selected(shown.appearance == appearance)
                            .on_click(registry::on_click(EditAppearance { appearance })),
                    )
                }),
            ),
        )
        .into_any_element()),
        Section::Keyboard => one(group(
            "Keymap",
            "Flint's own keys, or Flint's keys plus a terminal-style set: j and k move, / filters, \
             l opens logs, s a shell, d the overview, y the YAML, 0 shows every namespace and Ctrl-D asks before deleting. \
             The extra keys work outside text fields and shell tabs. Docs: https://github.com/Sealos/flint/blob/master/docs/KEYMAP.md.",
            draft.is_edited(&Field::Keymap),
            theme,
        )
        .child(
            h_flex().gap_1().children(
                [
                    (Keymap::Default, "Flint"),
                    (Keymap::Terminal, "Flint and terminal-style"),
                ]
                .map(|(keymap, label)| {
                    let stop = Stop::Keymap(keymap);
                    ring(
                        page,
                        stop,
                        theme,
                        Button::new(stop.id())
                            .small()
                            .label(label)
                            .selected(shown.keymap == keymap)
                            .on_click(registry::on_click(EditKeymap { keymap })),
                    )
                }),
            ),
        )
        .into_any_element()),
        Section::Alerts => {
            let alerts = shown.global_alerts_while(keep.any_watching);
            let refusal = notes.refusal.clone().filter(|_| alerts.is_on() && !invalid);
            let controls = group(
                "Desktop notifications",
                "Post a notification when a watched cluster has a new problem. On by default once a \
                 cluster is kept watching, until you choose. Only clusters that watch all kinds are \
                 covered. A cluster's own choice (Cluster overrides, or the Alerts menu) overrides \
                 this.",
                draft.is_edited(&Field::DesktopNotifications),
                theme,
            )
            .child(
                h_flex().child(ring(
                    page,
                    Stop::DesktopNotifications,
                    theme,
                    Checkbox::new(Stop::DesktopNotifications.id())
                        .label("Desktop notifications")
                        .checked(alerts.is_on())
                        .on_click(registry::on_click(EditDesktopNotifications {
                            enabled: !alerts.is_on(),
                        })),
                )),
            )
            .child(
                div()
                    .id("settings-alerts-state")
                    .text_xs()
                    .child(match keep.settings {
                        Some(SettingsProblem::Invalid) => {
                            "Alerts: paused until settings.toml is readable".to_owned()
                        }
                        Some(SettingsProblem::RestartNeeded) => {
                            "Alerts: paused until Flint restarts".to_owned()
                        }
                        None => format!("Alerts: {}", alerts.label()),
                    }),
            )
            .children(refusal.clone().map(|why| {
                div()
                    .id("settings-alerts-refusal")
                    .text_xs()
                    .text_color(theme.danger)
                    .child(why)
            }))
            // The same refusal is not said twice.
            .children(
                delivery_note(refusal.as_ref(), notes.delivery)
                    .map(|status| div().id("settings-alerts-delivery").text_xs().child(status)),
            )
            .child(h_flex().child(ring(
                page,
                Stop::SendTestNotification,
                theme,
                Button::new(Stop::SendTestNotification.id())
                    .small()
                    .label("Send Test Notification")
                    .on_click(registry::on_click(SendTestNotification)),
            )))
            .children(notes.test.map(|status| {
                div().id("settings-alerts-test-status").text_xs().child(status)
            }));
            let mut rows = one(controls.into_any_element());
            rows.extend((notes.reach.iter()).flat_map(|reach| reach_rows(page, reach, theme)));
            rows
        }
        Section::Watching => one(group(
            "Default watch mode",
            "All kinds keeps the overview, problems and alerts live, and folds unused kinds in \
             the navigation. Open views only shows the full navigation and watches a kind while \
             a view shows it. A cluster's choice in its header or in Cluster overrides takes precedence.",
            draft.is_edited(&Field::WatchMode),
            theme,
        )
        .child(
            h_flex().gap_1().children(
                [
                    (WatchMode::All, "All kinds"),
                    (WatchMode::OnView, "Open views only"),
                ]
                .map(|(mode, label)| {
                    let stop = Stop::WatchMode(mode);
                    ring(
                        page,
                        stop,
                        theme,
                        Button::new(stop.id())
                            .small()
                            .label(label)
                            .selected(shown.watch_mode == mode)
                            .on_click(registry::on_click(EditWatchMode { mode })),
                    )
                }),
            ),
        )
        .into_any_element()),
        Section::Thresholds => settings_thresholds::render_global(page, shown, theme),
        Section::ClusterOverrides => {
            let rows = settings_thresholds::override_rows(shown, clusters, &page.thresholds.added);
            let candidates = settings_thresholds::add_candidates(clusters, &rows);
            settings_thresholds::render_overrides(page, shown, &rows, &candidates, keep, theme)
        }
        Section::Logs => logs_paths::logs_body(page, theme),
        Section::Paths => logs_paths::paths_body(page, shown, theme),
        Section::Safety => one(logs_paths::safety_body(page, shown, theme)),
        Section::Network => network::body(page, &shown.proxy, invalid, theme),
        Section::Webhook => webhook::body(page, &notes.webhooks, theme),
    }
}

/// A titled block of controls, saying when it holds an unsaved edit.
pub(super) fn group(title: &'static str, text: &'static str, edited: bool, theme: &Theme) -> Div {
    v_flex()
        .gap_2()
        .max_w(px(560.))
        .child(
            h_flex()
                .gap_2()
                .child(div().text_sm().font_semibold().child(title))
                .when(edited, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Edited"),
                    )
                }),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text),
        )
}

fn footer(page: &SettingsPage, invalid: bool, theme: &Theme) -> impl IntoElement {
    let draft = &page.draft;
    let dirty = draft.is_dirty();
    // A threshold still being typed is entered by Save and dropped by Revert.
    let typing = page.thresholds.entry.is_some();
    // Revert also drops what is typed in the proxy fields.
    let proxy_typed = page.network.is_unapplied();
    let saving = page.saving.is_some();
    let (note, color): (SharedString, Hsla) = match &page.save_note {
        _ if saving => ("Saving…".into(), theme.muted_foreground),
        Some(why) => (why.clone().into(), theme.danger),
        None if draft.has_rejected() => (REJECTED.into(), theme.danger),
        None if dirty => ("Unsaved changes".into(), theme.muted_foreground),
        None => ("No unsaved changes".into(), theme.muted_foreground),
    };
    h_flex()
        .id("settings-footer")
        .flex_none()
        .gap_2()
        .px_3()
        .py_2()
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .id("settings-draft-note")
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(color)
                .aria_label(note.clone())
                .child(note)
                .test_support(),
        )
        .child(ring(
            page,
            Stop::Revert,
            theme,
            Button::new("settings-revert")
                .small()
                .label("Revert")
                .disabled(saving || !(dirty || typing || proxy_typed))
                .on_click(registry::on_click(RevertSettings)),
        ))
        .child(ring(
            page,
            Stop::Save,
            theme,
            Button::new("settings-save")
                .small()
                .primary()
                .label("Save")
                // With a value rejected, Save shows its field rather than writing.
                .disabled(
                    saving
                        || invalid
                        || !(can_save(draft, invalid) || typing || draft.has_rejected()),
                )
                .on_click(registry::on_click(SaveSettings)),
        ))
}
