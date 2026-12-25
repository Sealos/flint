//! A failed connection as the app says it: a title and a badge by its kind, and the screen with
//! what to do next. The kind comes from the core's typed error ([`FailureKind`]), never from the
//! text, so a missing local program does not read like a cluster that is down.

use flint_core::kubeconfig::ContextInfo;
use flint_core::{
    ClusterId, ClusterSummary, ConnectionProgress, FailureKind, ProxySource, SafeErrorText, display,
};
use gpui_kit::component::button::Button;
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::clusters::{ClustersModel, Coverage};
use super::connection_progress;
use super::connection_route::route_text;
use super::registry::{self, CopyConnectionError, RetryConnection};
use super::settings_view::{Section, ShowSettingsSection};
use super::theme;
use super::workspace::server_text;

/// The most lines of a sign-in command the screen shows, so Connect stays in view below it.
const COMMAND_LINES: usize = 6;

/// The failed screen's title, which also leads the row's tooltip and a copied error.
pub(super) fn title(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::SignInProgramMissing | FailureKind::SignIn => "Sign-in failed",
        FailureKind::Unreachable => "Can't reach the cluster",
        FailureKind::Proxy => "Can't connect through the proxy",
        FailureKind::Tls => "Secure connection failed",
        FailureKind::WaitsForConnect => "Not connected",
        FailureKind::Other => "Connection failed",
    }
}

/// The badge of a failed cluster, in a sentence's case.
pub(super) fn word(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::SignInProgramMissing | FailureKind::SignIn => "sign-in failed",
        FailureKind::Unreachable => "can't reach",
        FailureKind::Proxy => "proxy failed",
        FailureKind::Tls => "TLS failed",
        FailureKind::WaitsForConnect => "not connected",
        FailureKind::Other => "unavailable",
    }
}

/// [`word`] as a line of its own.
pub(super) fn label(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::SignInProgramMissing | FailureKind::SignIn => "Sign-in failed",
        FailureKind::Unreachable => "Can't reach",
        FailureKind::Proxy => "Proxy failed",
        FailureKind::Tls => "TLS failed",
        FailureKind::WaitsForConnect => "Not connected",
        FailureKind::Other => "Unavailable",
    }
}

/// Why a cluster is not connected, in one text for its row. One that waits for a person has not
/// failed, so its reason is a sentence of its own.
pub(super) fn line(why: &SafeErrorText) -> String {
    let title = title(why.kind());
    if why.waits_for_connect() {
        format!("{title}. {why}")
    } else {
        format!("{title}: {why}")
    }
}

/// The section of Settings that can fix the failure, if one can: `PATH` for a program not found on
/// it, and the proxy setting, unless the kubeconfig's own `proxy-url` wins over it or a change is
/// refused until `settings.toml` is fixed and Flint restarts.
fn settings_section(kind: FailureKind, info: &ContextInfo) -> Option<Section> {
    match kind {
        FailureKind::SignInProgramMissing => Some(Section::Paths),
        FailureKind::Proxy => match info.proxy_source {
            Some(ProxySource::Kubeconfig | ProxySource::UnreadableSettings) => None,
            Some(ProxySource::Settings | ProxySource::Environment) | None => Some(Section::Network),
        },
        _ => None,
    }
}

/// What Copy Error puts on the clipboard: what failed for which context, its server, the way there
/// and the error, each as the screen shows it, with credentials hidden once more over the whole.
pub(super) fn copied_error(info: &ContextInfo, error: &SafeErrorText) -> String {
    let mut lines = vec![
        format!(
            "{}: {}",
            title(error.kind()),
            display::single_line(&info.name)
        ),
        format!(
            "Server: {}",
            display::single_line(&server_text(info.server.as_deref()))
        ),
    ];
    lines.extend(route_text(info));
    lines.push(error.to_string());
    flint_core::redact::hide_server_credentials(&lines.join("\n"))
}

/// The question a cluster asks while it waits for a person to connect it on a changed definition:
/// the slot and definition it is about, which an answer is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConnectQuestion {
    pub(super) cluster: ClusterId,
    pub(super) generation: u64,
    pub(super) fingerprint: Option<u64>,
}

impl ConnectQuestion {
    /// The question `cluster`'s screen shows with `error`, if that is one.
    pub(super) fn of(cluster: &ClusterSummary, error: &SafeErrorText) -> Option<Self> {
        error.waits_for_connect().then(|| ConnectQuestion {
            cluster: cluster.info.name.clone(),
            generation: cluster.generation,
            fingerprint: cluster.fingerprint,
        })
    }
}

impl ClustersModel {
    /// [`copied_error`] of the active cluster, while its failed connection is what its screen says.
    /// None for one that waits for a person: there is no error.
    /// The error is the store's and the context the list's: after a reload the store can be ahead,
    /// and an error is never copied beside another definition's server.
    pub(super) fn connection_error_to_copy(&self) -> Option<String> {
        let cluster = self.active_cluster()?;
        match self.coverage(cluster) {
            // Asked after the error was read: a newer slot never goes back to an older one.
            Coverage::Failed(error)
                if !error.waits_for_connect() && self.is_stores_slot(cluster) =>
            {
                Some(copied_error(&cluster.info, &error))
            }
            _ => None,
        }
    }

    /// Whether the store's state of `cluster` is of the slot this list shows.
    fn is_stores_slot(&self, cluster: &ClusterSummary) -> bool {
        self.core()
            .cluster_presence(&cluster.info.name)
            .is_some_and(|(generation, _)| generation == cluster.generation)
    }
}

/// The main area of a cluster whose connection failed with `error`, or that waits for a person to
/// connect it: Retry then reads Connect, and there is no error to copy.
pub(super) fn failed(
    cluster: &ClusterSummary,
    error: &SafeErrorText,
    progress: Option<&ConnectionProgress>,
    theme: &Theme,
) -> AnyElement {
    let kind = error.kind();
    let waits = error.waits_for_connect();
    let muted = |id: &'static str, text: String| {
        div()
            .id(id)
            .aria_label(text.clone())
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(text)
            .test_support()
    };
    v_flex()
        .gap_1()
        .max_w(px(640.))
        .child(
            div()
                .id("connection-failed")
                .aria_label(title(kind))
                .when(!waits, |el| el.text_color(theme.danger))
                .child(title(kind))
                .test_support(),
        )
        .child(muted("connection-error", error.to_string()))
        .children(error.command().map(|command| {
            div()
                .id("connection-command")
                .aria_label(command.to_owned())
                .text_xs()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.muted_foreground)
                .line_clamp(COMMAND_LINES)
                .text_ellipsis()
                .child(command.to_owned())
                .test_support()
        }))
        .children(route_text(&cluster.info).map(|route| muted("connection-route", route)))
        .children(connection_progress::retry_notice(progress, theme))
        .child(
            h_flex()
                .pt_2()
                .gap_2()
                .items_center()
                .child(
                    theme::retry_button("connection-retry", RetryConnection)
                        .when(waits, |button| button.label("Connect")),
                )
                .children((!waits).then(|| {
                    Button::new("connection-copy-error")
                        .label("Copy Error")
                        .xsmall()
                        .outline()
                        .tooltip("Copy the error with the context, its server and the proxy")
                        .on_click(registry::on_click(CopyConnectionError))
                }))
                .children(settings_section(kind, &cluster.info).map(|section| {
                    Button::new("connection-open-settings")
                        .label("Open Settings")
                        .xsmall()
                        .outline()
                        .on_click(registry::on_click(ShowSettingsSection { section }))
                })),
        )
        .into_any_element()
}

#[cfg(test)]
#[path = "connection_failure_tests.rs"]
mod tests;
