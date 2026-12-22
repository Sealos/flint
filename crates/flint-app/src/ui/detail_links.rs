//! The detail pane's links to the other objects its object names ([`super::super::object_links`]).
//! A link opens exactly the object meant, on the cluster and connection this one was read on, or
//! says why it can't: see `workspace_related`. Each is a Tab stop of its own, after the pane's.

// module-tests: detail_related_tests.rs

use gpui_kit::accesskit::Role;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::super::focus::{RevealBlocks, Reveals};
use super::super::object_links::{self, ObjectLink};
use super::super::registry::{self, ShowHelmReleases};
use super::{DetailView, Fetch};

/// The links one draw of the pane shows.
pub(super) struct Links<'a> {
    reveals: Reveals<'a>,
    /// Their focus, in the order they are drawn.
    pub stops: Vec<FocusHandle>,
}

impl<'a> Links<'a> {
    pub(super) fn new(blocks: &'a RevealBlocks, scroll: &'a ScrollHandle) -> Self {
        Links {
            reveals: Reveals::new(blocks, scroll),
            stops: Vec::new(),
        }
    }

    /// The link `id` in the scrolled Overview, as wide as its text up to the room there is.
    pub(super) fn link(
        &mut self,
        id: &str,
        link: &ObjectLink,
        theme: &Theme,
        cx: &App,
    ) -> AnyElement {
        let label = link.label();
        let text = div()
            .min_w_0()
            .truncate()
            .font_family(theme.mono_font_family.clone())
            .child(label.clone());
        let block = self.reveals.block(id.to_owned(), text, cx);
        self.stop(id, cx);
        let says = format!("Open {} {label}", object_links::shown(&link.kind));
        styled(block, says, theme)
            .flex_initial()
            .min_w_0()
            .on_click(registry::on_click(link.action()))
            .test_support()
            .into_any_element()
    }

    /// A link in the header, which does not scroll: a whole line that opens `action`.
    fn line(
        &mut self,
        id: &'static str,
        text: String,
        says: String,
        action: impl Action,
        theme: &Theme,
        cx: &App,
    ) -> AnyElement {
        let focus = self.stop(id, cx);
        let line = div()
            .id(id)
            .track_focus(&focus)
            .min_w_0()
            .truncate()
            .child(text);
        styled(line, says, theme)
            .on_click(registry::on_click(action))
            .test_support()
            .into_any_element()
    }

    /// Notes the focus of the link `id`, kept from one draw to the next.
    fn stop(&mut self, id: &str, cx: &App) -> FocusHandle {
        let focus = self
            .reveals
            .drawn_handle(id)
            .unwrap_or_else(|| self.reveals.handle(id.to_owned(), cx));
        self.stops.push(focus.clone());
        focus
    }
}

/// What every link looks like and says it does.
fn styled(link: Stateful<Div>, says: String, theme: &Theme) -> Stateful<Div> {
    let tip: SharedString = says.clone().into();
    let ring = theme.ring;
    link.role(Role::Link)
        .aria_label(says)
        .text_color(theme.link)
        .cursor_pointer()
        .hover(|el| el.underline())
        .focus(move |el| el.underline().bg(ring.opacity(0.2)))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
}

impl DetailView {
    /// The focus of every link the pane shows, in the order they are drawn.
    pub(in crate::ui) fn link_stops(&self) -> &[FocusHandle] {
        &self.link_stops
    }

    /// Scrolls the link with focus, if any, into the Overview's view.
    pub(in crate::ui) fn reveal_focused_link(&self, window: &mut Window, cx: &App) {
        self.link_blocks
            .reveal_focused(&self.overview_scroll, window, cx);
    }

    /// Who manages a loaded object, on lines of their own so they never crowd the header's
    /// buttons: "managed by Argo CD: shop", or "Synced by ExternalSecret db-creds", which opens
    /// it. Plain Helm reads "managed by Helm release: shop/web"; when a Helm release is known,
    /// clicking the line opens it in the Helm releases tab. A synced Secret that carries a
    /// release's annotations names that release on a second line: the operator may have copied
    /// them from its `ExternalSecret`, so the line says no more than that.
    pub(super) fn render_managed_by(
        &self,
        links: &mut Links,
        theme: &Theme,
        cx: &App,
    ) -> Vec<AnyElement> {
        let Fetch::Loaded { overview, .. } = &self.fetch else {
            return Vec::new();
        };
        let Some(managed) = overview.managed_by.as_ref() else {
            return Vec::new();
        };
        let releases = overview.helm_release.as_ref().map(|release| {
            let action = ShowHelmReleases {
                cluster: self.object.cluster.clone(),
                namespace: Some(release.namespace.clone()),
                name: Some(release.name.clone()),
            };
            (format!("{}/{}", release.namespace, release.name), action)
        });
        let mut lines = Vec::new();
        if managed.manager == flint_core::gitops::Manager::ExternalSecrets {
            lines.push(match &overview.synced_by {
                Some(link) => {
                    let text = format!("Synced by ExternalSecret {}", link.label());
                    let says = format!("{text}. Click to open it");
                    links.line("detail-synced-by", text, says, link.action(), theme, cx)
                }
                None => plain_line("detail-synced-by", format!("Synced by {managed}"), theme),
            });
            if let Some((release, action)) = releases {
                let text = format!("Annotated with Helm release: {release}");
                let says = format!("{text}. Click to open it in Helm releases");
                lines.push(links.line("detail-helm-release", text, says, action, theme, cx));
            }
        } else {
            let text = format!("managed by {managed}");
            lines.push(match releases {
                Some((release, action)) => {
                    let says = if managed.manager == flint_core::gitops::Manager::Helm {
                        format!("{text}. Click to open it in Helm releases")
                    } else {
                        format!("{text}. Click to open Helm release {release}")
                    };
                    links.line("detail-managed-by", text, says, action, theme, cx)
                }
                None => plain_line("detail-managed-by", text, theme),
            });
        }
        lines
            .into_iter()
            .map(|line| h_line().child(line).into_any_element())
            .collect()
    }
}

/// The room of one of the header's lines.
fn h_line() -> Div {
    div().flex().px_3().pb_1().min_w_0().text_xs()
}

/// A line that opens nothing. Long names are cut; the tooltip has the whole text.
fn plain_line(id: &'static str, text: String, theme: &Theme) -> AnyElement {
    let full: SharedString = text.clone().into();
    div()
        .id(id)
        .min_w_0()
        .truncate()
        .text_color(theme.muted_foreground)
        .aria_label(text.clone())
        .child(text)
        .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
        .test_support()
        .into_any_element()
}
