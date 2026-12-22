//! The notice of a port forward that failed by itself (UP-70): a line over the dock, whatever
//! the main area shows and also with the dock hidden, naming its cluster with its colour, its
//! target and its local port. It never takes focus, and stays until it is dismissed, its row is
//! shown or its row goes (Restart, Dismiss). A stop somebody asked for has none.

// module-tests: workspace_forwards_tests.rs

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::cluster_chip::cluster_chip;
use super::super::port_forward_row::ForwardFailed;
use super::super::registry::{self, DismissForwardFailures, ShowForwardFailure, ShowPortForward};
use super::super::tooltip_text::{SHOW_DELAY, cap_width};
use super::Workspace;

/// The most failures shown in full; the rest are counted. A dropped cluster can end many.
const SHOWN: usize = 3;

/// What the notice of `failed` says, its cluster called `cluster`: as drawn beside the chip that
/// names it, which leaves room for the reason, and in full.
fn failure_text(failed: &ForwardFailed, cluster: &str) -> (String, String) {
    let ForwardFailed { line, why, .. } = failed;
    (
        format!("Port forward failed: {line}: {why}"),
        format!("Port forward failed on {cluster}: {line}: {why}"),
    )
}

impl Workspace {
    /// The forwards whose failure is still announced, latest first.
    pub(super) fn forward_failures(&self, cx: &App) -> Vec<ForwardFailed> {
        let failures = self.forwards(cx).map(|view| view.read(cx).failures());
        failures.unwrap_or_default()
    }

    /// A failure's Show: the panel, on that forward's row.
    pub(super) fn show_port_forward(
        &mut self,
        action: &ShowPortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_forward(action.id, cx) {
            return;
        }
        if let Some(view) = self.open_forwards(true, window, cx) {
            view.update(cx, |view, cx| view.show_row(action.id, window, cx));
        }
    }

    /// Show Failed Port Forward: [`Self::show_port_forward`] for the latest failure announced.
    pub(super) fn show_forward_failure(
        &mut self,
        _: &ShowForwardFailure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(latest) = self.forward_failures(cx).first() {
            self.show_port_forward(&ShowPortForward { id: latest.id }, window, cx);
        }
    }

    pub(super) fn dismiss_forward_failures(
        &mut self,
        _: &DismissForwardFailures,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.forwards(cx) {
            view.update(cx, |view, cx| view.dismiss_failures(cx));
        }
    }

    pub(super) fn render_forward_failures(&self, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let failures = self.forward_failures(cx);
        if failures.is_empty() {
            return None;
        }
        let view = self.forwards(cx)?;
        let names = self.cluster_names(cx);
        let hidden = failures.len().saturating_sub(SHOWN);
        let several = failures.len() > 1;
        let lines = failures.iter().take(SHOWN).enumerate().map(|(ix, failed)| {
            let chip = view.read(cx).chip(&failed.cluster);
            let (text, full) = failure_text(failed, &names.exact(&failed.cluster.context));
            let label = match chip.mark.tag() {
                Some(tag) => format!("{full}, colour tag {}", tag.label()),
                None => full.clone(),
            };
            let full = SharedString::from(full);
            h_flex()
                .id(("forward-failed", failed.id))
                .role(Role::Status)
                .aria_label(label)
                .w_full()
                .gap_2()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .xsmall()
                        .flex_none()
                        .text_color(theme.danger),
                )
                .child(cluster_chip(
                    ("forward-failed-cluster", failed.id),
                    &chip,
                    true,
                    theme,
                ))
                .child(
                    div()
                        .id(("forward-failed-text", failed.id))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(text)
                        .tooltip(move |window, cx| {
                            cap_width(Tooltip::new(full.clone())).build(window, cx)
                        })
                        .tooltip_show_delay(SHOW_DELAY),
                )
                .child(
                    Button::new(("forward-failed-show", failed.id))
                        .label("Show")
                        .xsmall()
                        .on_click(registry::on_click(ShowPortForward { id: failed.id })),
                )
                .when(ix == 0, |el| {
                    el.child(
                        Button::new("forward-failed-dismiss")
                            .label(if several { "Dismiss All" } else { "Dismiss" })
                            .ghost()
                            .xsmall()
                            .on_click(registry::on_click(DismissForwardFailures)),
                    )
                })
                .test_support()
        });
        Some(
            v_flex()
                .id("forward-failures")
                .track_focus(&self.forward_notice_focus)
                .flex_none()
                .w_full()
                .gap_1()
                .px_3()
                .py_1()
                .text_xs()
                .bg(theme.danger.opacity(0.1))
                .border_t_1()
                .border_color(theme.border)
                .text_color(theme.foreground)
                .children(lines)
                .when(hidden > 0, |el| {
                    let more = format!("{hidden} more failed: see Port Forwards.");
                    el.child(
                        div()
                            .id("forward-failed-more")
                            .aria_label(more.clone())
                            .text_color(theme.muted_foreground)
                            .child(more)
                            .test_support(),
                    )
                })
                .test_support()
                .into_any_element(),
        )
    }
}
