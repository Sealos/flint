//! A failed connection as the app says it: a title and a badge by its kind, and the screen with
//! what to do next. The kind comes from the core's typed error ([`FailureKind`]), never from the
//! text, so a missing local program does not read like a cluster that is down.

use flint_core::kubeconfig::ContextInfo;
use flint_core::{
    ClusterSummary, ConnectionProgress, FailureKind, ProxySource, SafeErrorText, display,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::*;

use super::clusters::{ClustersModel, Coverage};
use super::connection_progress;
use super::connection_route::route_text;
use super::registry::{self, CopyConnectionError, RetryConnection};
use super::settings_view::{Section, ShowSettingsSection};
use super::theme;
use super::view_state::connection_error_text;
use super::workspace::server_text;

/// The failed screen's title, which also leads the row's tooltip and a copied error.
pub(super) fn title(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::SignInProgramMissing | FailureKind::SignIn => "Sign-in failed",
        FailureKind::Unreachable => "Can't reach the cluster",
        FailureKind::Proxy => "Can't connect through the proxy",
        FailureKind::Tls => "Secure connection failed",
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
        FailureKind::Other => "Unavailable",
    }
}

/// The section of Settings that can fix the failure, if one can: `PATH` for a missing program, and
/// the proxy setting, unless the kubeconfig's own `proxy-url` wins over it.
fn settings_section(kind: FailureKind, info: &ContextInfo) -> Option<Section> {
    match kind {
        FailureKind::SignInProgramMissing => Some(Section::Paths),
        FailureKind::Proxy if info.proxy_source != Some(ProxySource::Kubeconfig) => {
            Some(Section::Network)
        }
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
    lines.push(connection_error_text(error));
    flint_core::redact::hide_server_credentials(&lines.join("\n"))
}

impl ClustersModel {
    /// [`copied_error`] of the active cluster, while its failed connection is what its screen says.
    pub(super) fn connection_error_to_copy(&self) -> Option<String> {
        let cluster = self.active_cluster()?;
        match self.coverage(cluster) {
            Coverage::Failed(error) => Some(copied_error(&cluster.info, &error)),
            _ => None,
        }
    }
}

/// The main area of a cluster whose connection failed with `error`.
pub(super) fn failed(
    cluster: &ClusterSummary,
    error: &SafeErrorText,
    progress: Option<&ConnectionProgress>,
    theme: &Theme,
) -> AnyElement {
    let kind = error.kind();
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
                .text_color(theme.danger)
                .child(title(kind))
                .test_support(),
        )
        .child(muted("connection-error", connection_error_text(error)))
        .children(route_text(&cluster.info).map(|route| muted("connection-route", route)))
        .children(connection_progress::retry_notice(progress, theme))
        .child(
            h_flex()
                .pt_2()
                .gap_2()
                .items_center()
                .child(theme::retry_button("connection-retry", RetryConnection))
                .child(
                    Button::new("connection-copy-error")
                        .label("Copy Error")
                        .xsmall()
                        .outline()
                        .tooltip("Copy the error with the context, its server and the proxy")
                        .on_click(registry::on_click(CopyConnectionError)),
                )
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
