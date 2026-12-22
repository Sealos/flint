//! The workspace's side of what stopped being watched ([`watch_gaps`](crate::ui::watch_gaps)):
//! the notices above the main area, the collapsed sidebar's markers and the missing clusters'
//! rows on Home.

// module-tests: watch_gaps_tests.rs

use std::path::PathBuf;

use flint_core::display::{self, ClusterNames};
use flint_core::keep_watching::KeepWatching;
use flint_core::redact::safe_error_summary;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Sizable as _, Theme, h_flex};
use gpui_kit::*;
use jiff::Timestamp;

use super::{SettingsDir, Workspace};
use crate::ui::clusters::{ClustersModel, Coverage};
use crate::ui::home::WatchedCard;
use crate::ui::notice::notice_detail;
use crate::ui::registry::{
    self, ActionError, DismissKubeconfigNotice, DismissRemovedCluster, StopWatchingMissingCluster,
};
use crate::ui::settings_view::{InvalidFile, Section, ShowSettingsSection};
use crate::ui::watch_gaps::{
    MissingWatch, SettingsProblem, UNTIL_RESTART, UnreadFile, named, shown_file,
};

/// What the notice about `files` says: a headline naming them, then what it means and why.
/// `held`: how many clusters Keep Watching waits on them for. Only a sanitized summary of each
/// error, as the full one can quote the file, credentials included.
fn files_text(files: &[UnreadFile], held: usize) -> Option<(String, String)> {
    if files.is_empty() {
        return None;
    }
    let names: Vec<String> = files.iter().map(|file| shown_file(&file.path)).collect();
    let unreadable = files.iter().filter(|file| file.error.is_some()).count();
    let what = match unreadable {
        0 if files.len() == 1 => "was not found",
        0 => "were not found",
        n if n == files.len() => "can't be read",
        _ => "can't be read or were not found",
    };
    let headline = format!("{} {what}", named(&names));
    let from = if files.len() == 1 { "it" } else { "them" };
    let mut detail = if held == 0 {
        format!("Clusters from {from} are not listed.")
    } else {
        let clusters = match held {
            1 => "1 cluster".to_owned(),
            n => format!("{n} clusters"),
        };
        format!(
            "Clusters from {from} are not listed or stay paused, and Keep Watching is held back \
             for {clusters}."
        )
    };
    for file in files {
        let path = display::single_line(&file.path.display().to_string());
        match &file.error {
            Some(error) => detail.push_str(&format!(" {path}: {}.", safe_error_summary(error))),
            None => detail.push_str(&format!(" {path}: no such file.")),
        }
    }
    Some((headline, detail))
}

fn removed_text(shown: &str) -> (String, &'static str) {
    (
        format!("\"{shown}\" was removed from your kubeconfig files"),
        "It was the selected cluster. Flint no longer reads it.",
    )
}

/// How many clusters Keep Watching holds back until a kubeconfig file reads again.
fn held_back(model: &ClustersModel) -> usize {
    let paused = (model.keep_watching_views().values())
        .filter(|view| view.status == KeepWatching::Paused)
        .count();
    let unlisted = (model.missing_watches().iter())
        .filter(|missing| missing.unreadable())
        .count();
    paused + unlisted
}

/// The kubeconfig notice as it stands, unless dismissed.
pub(super) fn kubeconfig_notice(model: &ClustersModel) -> Option<(String, String)> {
    files_text(&model.unread_files_to_show(), held_back(model))
}

/// The removed cluster's notice, until dismissed or back.
pub(super) fn removed_notice(model: &ClustersModel) -> Option<(String, &'static str)> {
    // The names were built without it.
    model
        .removed_active()
        .map(|cluster| removed_text(&model.names().exact(cluster)))
}

/// What the sidebar says of `settings.toml`: its heading, then why, or what holds until a restart.
/// `still` names the clusters watched all the same ([`ClustersModel::still_watched_note`]).
pub(super) fn settings_text(
    problem: SettingsProblem,
    error: &str,
    still: Option<&str>,
) -> (String, String) {
    let heading = match (problem, still) {
        (SettingsProblem::Invalid, Some(still)) => format!("{} {still}", problem.heading()),
        _ => problem.heading().to_owned(),
    };
    let detail = match (problem, still) {
        (SettingsProblem::Invalid, _) => safe_error_summary(error),
        (SettingsProblem::RestartNeeded, Some(still)) => format!("{UNTIL_RESTART} {still}"),
        (SettingsProblem::RestartNeeded, None) => UNTIL_RESTART.to_owned(),
    };
    (heading, detail)
}

/// The collapsed sidebar's stand-in for a card: a marker with the same text in its tooltip and
/// for assistive technology.
fn marker(
    id: &'static str,
    message: String,
    detail: String,
    color: Hsla,
    theme: &Theme,
) -> AnyElement {
    let tip = format!("{message}\n{detail}");
    div()
        .id(id)
        .aria_label(message)
        .aria_description(detail)
        .w_full()
        .h_6()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(theme.radius)
        .border_1()
        .border_color(color)
        .bg(color.opacity(0.1))
        .text_color(color)
        .child("!")
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .test_support()
        .into_any_element()
}

/// The markers above the collapsed sidebar's clusters. A file that can't be read keeps its marker
/// when the notice about it is dismissed.
pub(super) fn collapsed_markers(model: &ClustersModel, theme: &Theme) -> Vec<AnyElement> {
    let mut markers = Vec::new();
    if let (Some(problem), Some(error)) = (model.settings_problem(), &model.settings_error) {
        let still = model.still_watched_note();
        let (message, detail) = settings_text(problem, error, still.as_deref());
        markers.push(marker(
            "settings-error",
            message,
            detail,
            theme.danger,
            theme,
        ));
    }
    if let Some((message, detail)) = files_text(&marked_files(model), held_back(model)) {
        markers.push(marker(
            "kubeconfig-marker",
            message,
            detail,
            theme.danger,
            theme,
        ));
    }
    if let Some((message, detail)) = removed_notice(model) {
        markers.push(marker(
            "cluster-removed-marker",
            message,
            detail.to_owned(),
            theme.warning,
            theme,
        ));
    }
    markers
}

/// The files the collapsed sidebar marks: any that can't be read, and missing ones until their
/// notice is dismissed.
fn marked_files(model: &ClustersModel) -> Vec<UnreadFile> {
    let shown = model.unread_files_to_show();
    if shown.is_empty() {
        let mut files = model.unread_files();
        files.retain(|file| file.error.is_some());
        files
    } else {
        shown
    }
}

/// How many blocks the sidebar's list draws above its first cluster.
pub(super) fn blocks_before_clusters(model: &ClustersModel, collapsed: bool) -> usize {
    let settings = usize::from(model.settings_error.is_some());
    if !collapsed {
        return settings;
    }
    settings
        + usize::from(!marked_files(model).is_empty())
        + usize::from(model.removed_active().is_some())
}

/// Where `settings.toml` is.
pub(super) fn settings_path(cx: &App) -> Option<PathBuf> {
    cx.try_global::<SettingsDir>()
        .map(|dir| dir.0.join(flint_core::settings::SETTINGS_FILE))
}

/// What Reveal File showed: tests open no file manager.
#[cfg(test)]
pub(in crate::ui) struct Revealed(pub PathBuf);

#[cfg(test)]
impl Global for Revealed {}

impl Workspace {
    /// The notices above the main area, whatever it shows: kubeconfig files whose clusters are
    /// not listed, and the selected cluster having left them.
    pub(super) fn kubeconfig_notices(&self, theme: &Theme, cx: &App) -> Vec<AnyElement> {
        let model = self.model.read(cx);
        let mut notices = Vec::new();
        if let Some((headline, detail)) = kubeconfig_notice(model) {
            let color = if model.kubeconfig_errors.is_empty() {
                theme.warning
            } else {
                theme.danger
            };
            let controls = h_flex()
                .gap_1()
                .child(
                    Button::new("kubeconfig-notice-settings")
                        .xsmall()
                        .label("Open Settings")
                        .tooltip("Add or change the kubeconfig files Flint reads")
                        .on_click(registry::on_click(ShowSettingsSection {
                            section: Section::Paths,
                        })),
                )
                .child(
                    Button::new("kubeconfig-notice-dismiss")
                        .xsmall()
                        .label("Dismiss")
                        .on_click(registry::on_click(DismissKubeconfigNotice)),
                );
            let label = headline.clone();
            notices.push(
                notice_detail(
                    "kubeconfig-notice",
                    headline,
                    detail.clone(),
                    color,
                    theme.muted_foreground,
                    controls,
                )
                .aria_label(label)
                .aria_description(detail)
                .test_support()
                .into_any_element(),
            );
        }
        if let Some((headline, detail)) = removed_notice(model) {
            let label = headline.clone();
            notices.push(
                notice_detail(
                    "cluster-removed-notice",
                    headline,
                    detail,
                    theme.warning,
                    theme.muted_foreground,
                    Button::new("cluster-removed-dismiss")
                        .xsmall()
                        .label("Dismiss")
                        .on_click(registry::on_click(DismissRemovedCluster)),
                )
                .aria_label(label)
                .test_support()
                .into_any_element(),
            );
        }
        notices
    }

    pub(super) fn dismiss_kubeconfig_notice(&mut self, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| {
            model.dismiss_unread_files();
            cx.notify();
        });
    }

    pub(super) fn dismiss_removed_cluster(&mut self, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| {
            model.dismiss_removed_active();
            cx.notify();
        });
    }

    /// `settings.toml` as Settings' banner says it, while it is not in force.
    pub(super) fn invalid_settings_file(&self, cx: &App) -> Option<InvalidFile> {
        let model = self.model.read(cx);
        let path = settings_path(cx);
        Some(InvalidFile {
            problem: model.settings_problem()?,
            reason: safe_error_summary(model.settings_error.as_ref()?),
            still: model.still_watched_note(),
            copied: path.is_some() && self.copied_path == path,
            path,
        })
    }

    pub(super) fn reveal_settings_file(&self, cx: &mut Context<Self>) {
        let Some(path) = settings_path(cx) else {
            return;
        };
        #[cfg(not(test))]
        cx.reveal_path(&path);
        #[cfg(test)]
        cx.set_global(Revealed(path));
    }

    pub(super) fn copy_settings_path(&mut self, cx: &mut Context<Self>) {
        // One that is not UTF-8 can't be put on the clipboard as it is.
        if let Some(path) = settings_path(cx).and_then(|path| path.to_str().map(str::to_owned)) {
            self.copy_kubeconfig_path(&path, cx);
        }
    }

    /// Whether `cluster` is a watch that is not listed and can be forgotten now.
    pub(super) fn check_missing_watch(&self, cluster: &str, cx: &App) -> Result<(), ActionError> {
        let model = self.model.read(cx);
        let missing = model.missing_watches();
        let Some(missing) = missing.iter().find(|missing| missing.cluster == cluster) else {
            return Err(ActionError::rejected::<StopWatchingMissingCluster>(
                "the cluster is in kubeconfig or not kept watching",
            ));
        };
        // One watched for this session is saved nowhere.
        match model.settings_problem().filter(|_| !missing.session) {
            Some(problem) => Err(ActionError::rejected::<StopWatchingMissingCluster>(
                problem.refusal(),
            )),
            None => Ok(()),
        }
    }

    /// Forgets the saved watch of a cluster kubeconfig does not list. One listed again meanwhile
    /// is left alone: its own toggle stops it.
    pub(super) fn stop_missing_watch(&mut self, cluster: &str, cx: &mut Context<Self>) {
        let missing = self.model.read(cx).missing_watches();
        let Some(missing) = missing.into_iter().find(|m| m.cluster == cluster) else {
            return;
        };
        self.model.update(cx, |model, cx| {
            model.forget_session_watch(cluster);
            if missing.session {
                // Nothing is saved, and the core ended it with the context.
                cx.notify();
            } else {
                model.set_keep_watching(missing.cluster, None);
            }
        });
    }

    /// Home's rows for `missing`, counted as unavailable.
    pub(super) fn missing_cards<'a>(
        &self,
        missing: &[MissingWatch],
        names: &ClusterNames,
    ) -> Vec<WatchedCard<'a>> {
        let (now, zone) = (Timestamp::now(), jiff::tz::TimeZone::system());
        (missing.iter())
            .map(|missing| {
                let note = missing.note(now, &zone);
                WatchedCard {
                    cluster: missing.cluster.clone(),
                    shown: names.exact(&missing.cluster),
                    coverage: Coverage::Failed(flint_core::SafeErrorText::reduced(&note)),
                    keep: None,
                    session: missing.session.then_some(true),
                    session_tip: None,
                    card: None,
                    sign_in: None,
                    waiting_for: None,
                    cancel: false,
                    unreachable: Some(note),
                    missing: Some(missing.word()),
                    alerts_off: false,
                    kept: true,
                    moved: None,
                }
            })
            .collect()
    }
}
