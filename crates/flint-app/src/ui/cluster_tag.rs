//! A cluster's colour tag (ADR-0014): the dot in its sidebar row, the strip over the detail
//! pane, the mark on every write confirmation, and the row menu's submenu that sets or clears
//! it. A tag is cosmetic and always has a name for assistive technology, so colour is never the
//! only signal.

use flint_core::protection::Protection;
use flint_core::settings::{ClusterTag, server_identity};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Root, Sizable as _, Theme, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::clusters::ClustersModel;
use super::dock_model::TabCluster;
use super::icons::FlintIcon;
use super::menu_fit::wrapped_label;
use super::registry::{self, ClearClusterTag, SetClusterTag};
use super::theme::cluster_tag_color;
use super::workspace::Workspace;

/// How a tag is named on screen and for assistive technology.
pub fn tag_text(tag: ClusterTag) -> String {
    format!("Colour tag: {}", tag.label())
}

/// The colour swatch of a cluster's tag: a rounded square, never a round status dot.
fn tag_swatch(tag: ClusterTag, theme: &Theme) -> Div {
    div()
        .flex_none()
        .size_2()
        .rounded_sm()
        .bg(cluster_tag_color(tag, theme))
}

/// The colour tag swatch in a cluster's sidebar row, Home card, or combined list.
pub fn tag_dot(cluster: &str, tag: ClusterTag, theme: &Theme) -> impl IntoElement {
    let id = SharedString::from(format!("cluster-tag-{cluster}"));
    tag_mark(id, tag, theme)
}

/// A colour tag's swatch, named for assistive technology and on hover.
pub fn tag_mark<I: Into<ElementId>>(
    id: I,
    tag: ClusterTag,
    theme: &Theme,
) -> impl IntoElement + use<I> {
    let text = SharedString::from(tag_text(tag));
    let tip = text.clone();
    tag_swatch(tag, theme)
        .id(id)
        .role(Role::Image)
        .aria_label(text)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .test_support()
}

/// The strip along the top of the detail pane or a shell tab. Put it in a `relative()` pane: it
/// takes no room.
pub fn tag_strip(id: &'static str, tag: ClusterTag, theme: &Theme) -> impl IntoElement + use<> {
    div()
        .id(id)
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(px(3.))
        .bg(cluster_tag_color(tag, theme))
        .role(Role::Image)
        .aria_label(tag_text(tag))
        .test_support()
}

/// What a mark is about, when it is a session already open and not a write: whether Flint may
/// change the cluster now says nothing about it, so its mark shows no such thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    /// A shell on the context's cluster as it is now. It keeps taking input after Lock Again.
    Shell,
    /// Any other session, or one whose context points elsewhere now.
    Other,
}

/// What a write confirmation shows of a cluster it would change: its colour tag and whether
/// Flint may change it now. For display only: the core's gate decides, whatever this says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterMark {
    /// The context.
    pub cluster: String,
    /// The cluster as the plan and the sidebar name it ([`flint_core::display::ClusterNames::exact`]).
    pub shown: String,
    pub tag: Option<ClusterTag>,
    pub protection: Protection,
    /// The core refuses writes on the cluster's definition until it can confirm it.
    pub writes_paused: bool,
    /// The open session it is about; `None` for a write.
    pub session: Option<Session>,
}

impl ClusterMark {
    /// `cluster` as `model` shows it now; [`ClusterMark::unknown`] if it has no such context.
    pub fn of(model: &ClustersModel, cluster: &str) -> Self {
        match model.clusters.iter().find(|c| c.info.name == cluster) {
            Some(summary) => Self {
                cluster: cluster.to_owned(),
                shown: model.names().exact(cluster),
                tag: model.cluster_tag(summary),
                protection: model.protection(summary),
                writes_paused: model.writes_paused(summary),
                session: None,
            },
            None => Self::unknown(cluster),
        }
    }

    /// The cluster a session (`shell`: a shell) opened on `cluster` runs on. The tag is the one of that server: a
    /// context that points elsewhere now shows neither the tag nor the access of its new cluster.
    pub fn of_session(model: &ClustersModel, cluster: &TabCluster, shell: bool) -> Self {
        let now = model
            .clusters
            .iter()
            .find(|c| c.info.name == cluster.context);
        if now.is_some_and(|c| cluster.is_at(c.info.server.as_deref())) {
            let session = if shell {
                Session::Shell
            } else {
                Session::Other
            };
            return Self {
                session: Some(session),
                ..Self::of(model, &cluster.context)
            };
        }
        Self {
            tag: model
                .settings
                .cluster_tag(&cluster.context, cluster.server.as_deref()),
            session: Some(Session::Other),
            ..Self::unknown(&cluster.context)
        }
    }

    /// A cluster Flint no longer knows: protected, as the gate treats it.
    pub fn unknown(cluster: &str) -> Self {
        Self {
            cluster: cluster.to_owned(),
            shown: flint_core::display::single_line(cluster),
            tag: None,
            protection: Protection::Protected,
            writes_paused: false,
            session: None,
        }
    }

    /// This mark in a question about more than one tab, or about none's input.
    pub fn of_any_session(self) -> Self {
        Self {
            session: Some(Session::Other),
            ..self
        }
    }

    /// The access the mark shows, in words: as the cluster's header and lock say it. Of an open
    /// session, only that a lock did not stop it: never a lock alone, which would read as if the
    /// shell took no input.
    fn access_text(&self) -> Option<&'static str> {
        let locked = self.protection == Protection::Protected;
        Some(match self.session {
            Some(Session::Shell) if self.writes_paused => {
                "Writes paused, but this shell still takes input"
            }
            Some(Session::Shell) if locked => "Locked, but this shell still takes input",
            Some(_) => return None,
            None if self.writes_paused => "Writes paused",
            None => match self.protection {
                Protection::Protected => "Protected: read-only",
                Protection::Local => "On this machine",
                Protection::Unlocked => "Unlocked until Flint quits",
                Protection::Trusted => "Trusted",
            },
        })
    }

    /// The access mark's icon: the cluster lock's, a closed lock while nothing may be written.
    fn icon(&self) -> FlintIcon {
        match self.protection {
            _ if self.session.is_some() => FlintIcon::LockOpen,
            _ if self.writes_paused => FlintIcon::Lock,
            Protection::Protected => FlintIcon::Lock,
            Protection::Local | Protection::Unlocked => FlintIcon::LockOpen,
            Protection::Trusted => FlintIcon::ShieldCheck,
        }
    }

    /// The mark's name for assistive technology: the cluster, its tag and its access.
    pub fn label(&self) -> String {
        let tag = self.tag.map_or("no colour tag".to_owned(), |tag| {
            format!("colour tag {}", tag.label())
        });
        if self.session.is_some() {
            return match self.access_text() {
                Some(access) => format!("{}: {tag}, {}", self.shown, access.to_lowercase()),
                None => format!("{}: {tag}", self.shown),
            };
        }
        let access = match self.protection {
            _ if self.writes_paused => "writes paused",
            Protection::Protected => "protected: read-only",
            Protection::Local => "on this machine",
            Protection::Unlocked => "unlocked until Flint quits",
            Protection::Trusted => "trusted",
        };
        format!("{}: {tag}, {access}", self.shown)
    }

    /// The mark's tooltip: its label, and the whole context when the name on show is another.
    fn tooltip_text(&self) -> String {
        let context = flint_core::display::single_line(&self.cluster);
        if self.shown == context {
            self.label()
        } else {
            format!("{}. Context: {context}", self.label())
        }
    }
}

/// The most characters of a name a mark shows. Cut in the middle, so both ends stay: two
/// contexts that share a prefix still read apart.
const MARK_NAME_CHARS: usize = 32;

/// The marks of the clusters a write confirmation is about, one each, wrapping as they need.
/// Each names its cluster: a fleet dialog may name it nowhere else.
pub fn marks_row(marks: &[ClusterMark], theme: &Theme) -> impl IntoElement + use<> {
    h_flex()
        .id("confirm-cluster-marks")
        .w_full()
        .flex_wrap()
        .gap_x_3()
        .gap_y_1()
        .mb_1()
        .text_xs()
        .children(
            marks
                .iter()
                .enumerate()
                .map(|(i, mark)| mark_chip(("confirm-cluster-mark", i).into(), mark, true, theme)),
        )
        .test_support()
}

/// One cluster's mark, `named` unless a row beside it names the cluster. A long name is cut in
/// the middle, never the tag or the access after it; the label and tooltip keep it whole.
pub(in crate::ui) fn mark_chip(
    id: ElementId,
    mark: &ClusterMark,
    named: bool,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let access_color = match mark.protection {
        _ if mark.session.is_some() => theme.warning,
        _ if mark.writes_paused => theme.foreground,
        Protection::Protected => theme.foreground,
        Protection::Unlocked => theme.warning,
        Protection::Local | Protection::Trusted => theme.muted_foreground,
    };
    h_flex()
        .id(id)
        .min_w_0()
        .max_w_full()
        .gap_1()
        .items_center()
        .role(Role::Label)
        .aria_label(mark.label())
        .tooltip({
            let tip = SharedString::from(mark.tooltip_text());
            move |window, cx| Tooltip::new(tip.clone()).build(window, cx)
        })
        .when(named, |el| {
            el.child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(flint_core::display::middle_truncate(
                        &mark.shown,
                        MARK_NAME_CHARS,
                    )),
            )
        })
        .when_some(mark.tag, |el, tag| {
            el.child(tag_swatch(tag, theme)).child(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_color(theme.muted_foreground)
                    .child(tag.label()),
            )
        })
        .when_some(mark.access_text(), |el, access| {
            el.child(
                Icon::new(mark.icon())
                    .xsmall()
                    .flex_none()
                    .text_color(access_color),
            )
            .child(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_color(access_color)
                    .child(access),
            )
        })
        .test_support()
}

/// Adds the Colour Tag submenu to a cluster row's menu. `endpoint` is the row's
/// [`flint_core::ClusterSummary::endpoint`]: a choice made after the context moved is refused,
/// so a colour picked for one server is never saved for another.
pub fn tag_submenu(
    menu: PopupMenu,
    cluster: String,
    endpoint: u64,
    current: Option<ClusterTag>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let server = shown_server(&cluster, window, cx);
    menu.submenu("Colour Tag", window, cx, move |sub, _, _| {
        let sub = ClusterTag::ALL.into_iter().fold(sub, |sub, tag| {
            sub.item(
                PopupMenuItem::element(move |_, cx| tag_choice(tag, cx.theme()))
                    .checked(current == Some(tag))
                    .on_click(while_showing(
                        cluster.clone(),
                        server.clone(),
                        registry::on_click(SetClusterTag {
                            cluster: cluster.clone(),
                            tag,
                            endpoint: Some(endpoint),
                        }),
                    )),
            )
        });
        sub.separator().item(
            PopupMenuItem::new("No Tag")
                .disabled(current.is_none())
                .on_click(while_showing(
                    cluster.clone(),
                    server.clone(),
                    registry::on_click(ClearClusterTag {
                        cluster: cluster.clone(),
                        endpoint: Some(endpoint),
                    }),
                )),
        )
    })
}

/// A colour choice's content. Its label's value names the menu item around it.
fn tag_choice(tag: ClusterTag, theme: &Theme) -> impl IntoElement + use<> {
    let label = SharedString::from(tag.label());
    h_flex()
        .id(SharedString::from(format!("menu-cluster-tag-{label}")))
        .gap_2()
        .items_center()
        .child(tag_swatch(tag, theme))
        .child(choice_label(tag))
        .test_support()
}

fn choice_label(tag: ClusterTag) -> impl IntoElement {
    wrapped_label(tag.label().into())
}

/// The server `window`'s sidebar shows for `cluster` now.
fn shown_server(cluster: &str, window: &Window, cx: &App) -> Option<String> {
    let root = window.root::<Root>().flatten()?;
    let workspace = root.read(cx).view().clone().downcast::<Workspace>().ok()?;
    workspace.read(cx).tag_menu_server(cluster, cx)
}

/// `perform`, unless `cluster` no longer shows `server`. A file that becomes unreadable can show
/// a later file's server without changing the endpoint revision the action compares. URLs
/// compare as tag lookup does, without a trailing slash.
fn while_showing<E: ?Sized>(
    cluster: String,
    server: Option<String>,
    perform: impl Fn(&E, &mut Window, &mut App) + 'static,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    move |event, window, cx| {
        let shown = shown_server(&cluster, window, cx);
        let same = matches!(
            (shown.as_deref(), server.as_deref()),
            (Some(a), Some(b)) if server_identity(a) == server_identity(b)
        );
        if same {
            perform(event, window, cx);
        } else {
            // Names no URL: a server URL may hold credentials.
            tracing::warn!("{cluster} now shows a different server; colour tag not changed");
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::accesskit::{Node, Role};
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
    use gpui_kit::{AppContext as _, Element as _, IntoElement, TestAppContext};
    use serde_json::json;

    use super::{
        ClusterTag, choice_label, shown_server, tag_choice, tag_dot, tag_strip, tag_swatch,
        tag_text, while_showing,
    };
    use crate::ui::palette::ArgInput;
    use crate::ui::registry::{self, ClearClusterTag, SetClusterTag, spec_of};
    use crate::ui::support_tests::{TestWorkspace, WAIT, alpha_and_beta, open_workspace_with};

    /// The node GPUI adds to the accessibility tree for `element`, if any. The test platform
    /// never activates the tree, so this reads what the element writes to it.
    fn node_of(element: impl IntoElement) -> Option<Node> {
        let element = element.into_element();
        let mut node = Node::new(element.a11y_role()?);
        element.write_a11y_info(&mut node);
        Some(node)
    }

    // covers UP-83: every colour has its own name, so the tag never relies on colour alone.
    #[test]
    fn every_tag_has_its_own_accessible_name() {
        let mut names: Vec<String> = ClusterTag::ALL.into_iter().map(tag_text).collect();
        assert_eq!(names[5], "Colour tag: Red");
        names.sort();
        names.dedup();
        assert_eq!(names.len(), ClusterTag::ALL.len());
    }

    // #1072: a confirmation's mark names the cluster, its tag and its access in words, so neither
    // the colour nor the lock icon is the only signal.
    #[test]
    fn a_cluster_mark_says_its_tag_and_protection() {
        use flint_core::protection::Protection;

        use super::{ClusterMark, Session};

        let mark = |tag, protection, writes_paused| ClusterMark {
            cluster: "prod".into(),
            shown: "prod".into(),
            tag,
            protection,
            writes_paused,
            session: None,
        };
        let cases = [
            (
                mark(Some(ClusterTag::Red), Protection::Protected, false),
                "prod: colour tag Red, protected: read-only",
            ),
            (
                mark(Some(ClusterTag::Green), Protection::Unlocked, false),
                "prod: colour tag Green, unlocked until Flint quits",
            ),
            (
                mark(None, Protection::Trusted, false),
                "prod: no colour tag, trusted",
            ),
            (
                mark(None, Protection::Local, false),
                "prod: no colour tag, on this machine",
            ),
            (
                mark(Some(ClusterTag::Blue), Protection::Trusted, true),
                "prod: colour tag Blue, writes paused",
            ),
        ];
        for (mark, label) in cases {
            assert_eq!(mark.label(), label);
        }
        // Of an open session it never says a lock that does not hold it back.
        let session = |session, protection, writes_paused| {
            let mark = ClusterMark {
                session: Some(session),
                ..mark(Some(ClusterTag::Red), protection, writes_paused)
            };
            mark.label()
        };
        for (protection, writes_paused, said) in [
            (Protection::Trusted, false, ""),
            (Protection::Unlocked, false, ""),
            (
                Protection::Protected,
                false,
                ", locked, but this shell still takes input",
            ),
            (
                Protection::Trusted,
                true,
                ", writes paused, but this shell still takes input",
            ),
        ] {
            assert_eq!(
                session(Session::Shell, protection, writes_paused),
                format!("prod: colour tag Red{said}")
            );
            assert_eq!(
                session(Session::Other, protection, writes_paused),
                "prod: colour tag Red"
            );
        }
        // A custom name is what the mark shows; its tooltip still says the context.
        let named = ClusterMark {
            shown: "Production".into(),
            ..mark(None, Protection::Trusted, false)
        };
        assert_eq!(named.label(), "Production: no colour tag, trusted");
        assert_eq!(
            named.tooltip_text(),
            "Production: no colour tag, trusted. Context: prod"
        );
        // A context Flint no longer knows is shown as the gate treats it: protected.
        assert_eq!(
            ClusterMark::unknown("gone").label(),
            "gone: no colour tag, protected: read-only"
        );
        // One name per line: a context cannot be written to read as two marks.
        assert_eq!(
            ClusterMark::unknown("a\nb").label(),
            ClusterMark::unknown("a\nb").label().replace('\n', " ")
        );
    }

    // #1072: a confirmation's mark is a named node, not only test metadata.
    #[gpui_kit::test]
    fn a_cluster_mark_is_an_accessibility_node(cx: &mut TestAppContext) {
        use flint_core::protection::Protection;

        use super::{ClusterMark, mark_chip};

        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme().clone();
            let mark = ClusterMark {
                cluster: "prod".into(),
                shown: "prod".into(),
                tag: Some(ClusterTag::Red),
                protection: Protection::Protected,
                writes_paused: false,
                session: None,
            };
            let node = node_of(mark_chip("mark".into(), &mark, true, &theme)).expect("a node");
            assert_eq!(node.role(), Role::Label);
            assert_eq!(
                node.label(),
                Some("prod: colour tag Red, protected: read-only")
            );
        });
    }

    // #1297: a colour tag draws as a rounded square, never a round status dot.
    #[gpui_kit::test]
    fn tag_swatch_is_a_rounded_square_not_a_status_dot(cx: &mut TestAppContext) {
        use gpui_kit::{Styled as _, div};

        use crate::ui::theme::{cluster_tag_color, status_dot};

        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme().clone();
            let color = cluster_tag_color(ClusterTag::Red, &theme);
            assert_eq!(
                tag_swatch(ClusterTag::Red, &theme).style(),
                div().flex_none().size_2().rounded_sm().bg(color).style(),
            );
            assert_ne!(
                tag_swatch(ClusterTag::Red, &theme).style(),
                status_dot(color, true).size_2().flex_none().style(),
            );
        });
    }

    // covers UP-83: the dot and the strip are named nodes, not only test metadata.
    #[gpui_kit::test]
    fn the_dot_and_the_strip_are_accessibility_nodes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme().clone();
            for node in [
                node_of(tag_dot("ctx", ClusterTag::Red, &theme)),
                node_of(tag_strip("strip", ClusterTag::Red, &theme)),
            ] {
                let node = node.expect("a node in the accessibility tree");
                assert_eq!(node.role(), Role::Image);
                assert_eq!(node.label(), Some("Colour tag: Red"));
            }
        });
    }

    // covers UP-83: a colour's text names the actionable menu item around it, which carries the
    // checked state. The content adds no second, inert menu item.
    #[gpui_kit::test]
    fn a_colour_choice_names_its_menu_item(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme().clone();
            assert!(node_of(tag_choice(ClusterTag::Teal, &theme)).is_none());
            let label = node_of(choice_label(ClusterTag::Teal)).expect("a label node");
            assert_eq!(label.role(), Role::Label);
            assert_eq!(label.value(), Some("Teal"));
        });
    }

    // covers UP-83: the action goes through the core to `settings.toml`, the sidebar shows the
    // named dot, and clearing removes it. A menu drawn for an older endpoint changes nothing.
    #[gpui_kit::test]
    async fn a_tag_is_set_shown_and_cleared(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        let tag_of = |model: &gpui_kit::Entity<crate::ui::clusters::ClustersModel>,
                      cx: &gpui_kit::App| {
            let model = model.read(cx);
            let cluster = model.clusters.iter().find(|c| c.info.name == "kind-alpha");
            cluster.and_then(|c| model.cluster_tag(c))
        };

        let stale = t.model.read_with(cx, |m, _| m.clusters[0].endpoint) + 1;
        let refused = t.dispatch(
            cx,
            "workspace::SetClusterTag",
            json!({"cluster": "kind-alpha", "tag": "red", "endpoint": stale}),
        );
        assert!(
            refused.is_err(),
            "the context moved since the menu was drawn"
        );

        t.dispatch(
            cx,
            "workspace::SetClusterTag",
            json!({"cluster": "kind-alpha", "tag": "red"}),
        )
        .unwrap();
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            tag_of(&model, cx) == Some(ClusterTag::Red)
        })
        .await;
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        // The sidebar's dot; the home screen's row draws one too.
        let label = cx
            .update_window(t.window, |_, window, _| {
                window
                    .within("cluster-list")
                    .find("cluster-tag-kind-alpha")
                    .label()
                    .map(str::to_owned)
            })
            .unwrap();
        assert_eq!(label.as_deref(), Some("Colour tag: Red"));
        let text = std::fs::read_to_string(dir.path().join("settings.toml")).unwrap();
        assert!(text.contains("cluster_tags"), "{text}");

        t.dispatch(
            cx,
            "workspace::ClearClusterTag",
            json!({"cluster": "kind-alpha"}),
        )
        .unwrap();
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| tag_of(&model, cx).is_none())
            .await;
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        assert!(t.find(cx, "cluster-tag-kind-alpha").is_none());
    }

    // covers UP-83: a menu left open while the sidebar falls back to another file's server, with
    // the endpoint revision unchanged, saves nothing there. A trailing slash is the same server.
    #[gpui_kit::test]
    async fn a_menu_left_open_across_a_fallback_changes_nothing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        let index = t.model.read_with(cx, |m, _| {
            m.clusters
                .iter()
                .position(|c| c.info.name == "kind-alpha")
                .unwrap()
        });
        let endpoint = t.model.read_with(cx, |m, _| m.clusters[index].endpoint);
        let set = || {
            registry::on_click::<(), _>(SetClusterTag {
                cluster: "kind-alpha".into(),
                tag: ClusterTag::Red,
                endpoint: Some(endpoint),
            })
        };
        let captured = cx
            .update_window(t.window, |_, window, cx| {
                shown_server("kind-alpha", window, cx)
            })
            .unwrap();
        assert_eq!(captured.as_deref(), Some(t.server.as_str()));
        let stale = while_showing("kind-alpha".into(), captured, set());

        let fallback = t.refused_server.clone();
        t.model.update(cx, |m, _| {
            m.clusters[index].info.server = Some(fallback.clone());
        });
        cx.update_window(t.window, |_, window, cx| stale(&(), window, cx))
            .unwrap();
        // The core takes commands in order: once this one is back, the click's would be too.
        t.dispatch(
            cx,
            "workspace::SetClusterTag",
            json!({"cluster": "kind-beta", "tag": "blue"}),
        )
        .unwrap();
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            let model = model.read(cx);
            model
                .clusters
                .iter()
                .find(|c| c.info.name == "kind-beta")
                .is_some_and(|c| model.cluster_tag(c).is_some())
        })
        .await;
        let text = std::fs::read_to_string(dir.path().join("settings.toml")).unwrap();
        assert!(!text.contains("kind-alpha"), "{text}");

        let shown = t.server.clone();
        t.model.update(cx, |m, _| {
            m.clusters[index].info.server = Some(shown.clone());
        });
        let slashed = while_showing("kind-alpha".into(), Some(format!("{shown}/")), set());
        cx.update_window(t.window, |_, window, cx| slashed(&(), window, cx))
            .unwrap();
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            let model = model.read(cx);
            model.cluster_tag(&model.clusters[index]) == Some(ClusterTag::Red)
        })
        .await;
    }

    // covers UP-83: the palette offers to clear only a cluster that has a tag.
    #[gpui_kit::test]
    async fn the_palette_clears_only_tagged_clusters(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        let spec = spec_of(&ClearClusterTag::default()).unwrap();
        let offered = |t: &TestWorkspace, cx: &mut TestAppContext| {
            t.workspace.read_with(cx, |ws, cx| {
                match ws.palette_choices(spec, &spec.args[0], cx) {
                    ArgInput::Choices { items, .. } => {
                        items.into_iter().map(|c| c.value).collect::<Vec<_>>()
                    }
                    ArgInput::Text => panic!("a cluster is picked from a list"),
                }
            })
        };
        assert!(offered(&t, cx).is_empty());

        t.dispatch(
            cx,
            "workspace::SetClusterTag",
            json!({"cluster": "kind-alpha", "tag": "red"}),
        )
        .unwrap();
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            let model = model.read(cx);
            model
                .clusters
                .iter()
                .any(|c| model.cluster_tag(c).is_some())
        })
        .await;
        assert_eq!(offered(&t, cx), ["kind-alpha"]);
    }
}
