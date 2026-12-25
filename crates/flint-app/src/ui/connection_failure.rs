//! A failed connection as the app says it: a title and a badge by its kind, and the screen with
//! what to do next. The kind comes from the core's typed error ([`FailureKind`]), never from the
//! text, so a missing local program does not read like a cluster that is down.

use std::cell::RefCell;

use flint_core::kubeconfig::ContextInfo;
use flint_core::{
    ClusterId, ClusterSummary, ConnectionProgress, FailureKind, ProxySource, SafeErrorText, display,
};
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::clusters::{ClustersModel, Coverage};
use super::confirm;
use super::connection_progress;
use super::connection_route::route_text;
use super::focus::tab_stops_within;
use super::registry::{self, CopyConnectionError, RetryConnection};
use super::settings_view::{Section, ShowSettingsSection};
use super::theme;
use super::workspace::server_text;

/// The height a sign-in command and its variables take before they scroll, so Connect stays in view.
const COMMAND_HEIGHT: f32 = 120.;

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

/// The slot and definition a cluster is shown on, which a click on it is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ShownDefinition {
    pub(super) cluster: ClusterId,
    pub(super) generation: u64,
    pub(super) fingerprint: Option<u64>,
}

impl ShownDefinition {
    pub(super) fn of(cluster: &ClusterSummary) -> Self {
        ShownDefinition {
            cluster: cluster.info.name.clone(),
            generation: cluster.generation,
            fingerprint: cluster.fingerprint,
        }
    }
}

/// The question of the selected cluster, which waits for a person to connect it, as the main area
/// last drew it: what Connect answers, by click or by key, and where its command is scrolled to.
pub(super) struct ConnectQuestion {
    on_screen: RefCell<Option<ShownDefinition>>,
    /// The last one drawn: another one is read from its start.
    read: RefCell<Option<ShownDefinition>>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    /// Holds its Tab stops: Connect, and the command while there is more of it to scroll to.
    scope: FocusHandle,
}

impl ConnectQuestion {
    pub(super) fn new(cx: &App) -> Self {
        ConnectQuestion {
            on_screen: RefCell::default(),
            read: RefCell::default(),
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            scope: cx.focus_handle(),
        }
    }

    /// A new frame begins: nothing is on screen until it is drawn.
    pub(super) fn begin_frame(&self) {
        self.on_screen.take();
    }

    /// The question on screen, if it is `cluster`'s.
    pub(super) fn on_screen(&self, cluster: &str) -> Option<ShownDefinition> {
        self.on_screen
            .borrow()
            .clone()
            .filter(|shown| shown.cluster == cluster)
    }

    /// Its Tab stops, in the order they are drawn, while it is on screen.
    pub(super) fn tab_stops(&self, window: &mut Window, cx: &mut App) -> Vec<FocusHandle> {
        if self.on_screen.borrow().is_none() {
            return Vec::new();
        }
        tab_stops_within(&self.scope, window, cx)
    }

    /// Whether one of its controls has focus, which goes with them once it is answered.
    pub(super) fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.scope.contains_focused(window, cx)
    }

    /// Notes that `cluster`'s question is drawn in this frame.
    fn drawn(&self, cluster: &ClusterSummary, window: &Window) {
        let shown = Some(ShownDefinition::of(cluster));
        if *self.read.borrow() != shown {
            self.scroll.set_offset(Point::default());
            self.read.borrow_mut().clone_from(&shown);
            // Whether its command overflows, and so is a Tab stop, is known once it is laid out.
            window.on_next_frame(|window, _| window.refresh());
        }
        *self.on_screen.borrow_mut() = shown;
    }

    /// What connecting runs, all of it: the command and the variables its entry sets. It scrolls
    /// by the wheel, and by the keys once Tab reached it.
    fn command(
        &self,
        error: &SafeErrorText,
        window: &Window,
        cx: &App,
    ) -> Option<impl IntoElement> {
        let command = error.command()?.to_owned();
        let theme = cx.theme();
        let variables = (!error.variables().is_empty())
            .then(|| format!("Sets {}", error.variables().join(", ")));
        let area = confirm::scroll_area(
            "connection-command-area",
            &self.scroll,
            &self.focus,
            px(COMMAND_HEIGHT),
            window,
            cx,
        );
        Some(
            area.w_full()
                // The area's own idle border is the page's colour, which shows on the strip.
                .when(!self.focus.is_focused(window), |area| {
                    area.border_color(theme.border.opacity(0.))
                })
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(
                    v_flex()
                        // Its last line ends above the area's border.
                        .pb_0p5()
                        .child(
                            div()
                                .id("connection-command")
                                .aria_label(command.clone())
                                .font_family(theme.mono_font_family.clone())
                                .child(command)
                                .test_support(),
                        )
                        .children(variables.map(|variables| {
                            div()
                                .id("connection-variables")
                                .aria_label(variables.clone())
                                .child(variables)
                                .test_support()
                        })),
                ),
        )
    }

    /// The question as a strip over what the main area shows instead of the cluster's own screen:
    /// an open set, or a YAML edit that is not applied yet. `shown` is the cluster's name.
    pub(super) fn strip(
        &self,
        cluster: &ClusterSummary,
        shown: &str,
        error: &SafeErrorText,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        self.drawn(cluster, window);
        let theme = cx.theme();
        let heading = format!("{shown}: {}", title(error.kind()));
        v_flex()
            .id("connection-question")
            .track_focus(&self.scope)
            .flex_none()
            .w_full()
            .px_3()
            .py_2()
            .gap_1()
            .text_sm()
            .bg(theme.warning.opacity(0.08))
            .border_b_1()
            .border_color(theme.warning.opacity(0.3))
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .id("connection-failed")
                                    .aria_label(heading.clone())
                                    .child(heading)
                                    .test_support(),
                            )
                            .child(
                                div()
                                    .id("connection-error")
                                    .aria_label(error.to_string())
                                    .text_color(theme.muted_foreground)
                                    .child(error.to_string())
                                    .test_support(),
                            ),
                    )
                    .child(connect_button()),
            )
            .children(self.command(error, window, cx))
            .test_support()
            .into_any_element()
    }
}

fn connect_button() -> Button {
    theme::retry_button("connection-retry", RetryConnection).label("Connect")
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
    question: &ConnectQuestion,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let kind = error.kind();
    let waits = error.waits_for_connect();
    if waits {
        question.drawn(cluster, window);
    }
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
        .when(waits, |el| el.track_focus(&question.scope))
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
        .children(question.command(error, window, cx))
        .children(route_text(&cluster.info).map(|route| muted("connection-route", route)))
        .children(connection_progress::retry_notice(progress, theme))
        .child(
            h_flex()
                .pt_2()
                .gap_2()
                .items_center()
                .child(match waits {
                    true => connect_button(),
                    false => theme::retry_button("connection-retry", RetryConnection),
                })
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
