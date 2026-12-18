//! The navigation's registered actions ([`crate::ui::registry`]), their handlers, and the
//! checks the workspace's guards share with them. Opening a kind
//! ([`crate::ui::registry::OpenView`]) belongs to the workspace, which owns the open list: the
//! keyboard's Enter on a kind asks it to ([`NavEvent::Open`]).

use flint_core::{NavSection, settings::EMPTY_GROUPS_KEY};
use gpui_kit::*;

use super::super::registry::{
    ActionError, Bind, CollapseSection, ExpandSection, OnView, OpenClusterOverview,
    OpenExternalSecrets, OpenSelectedKind, SelectNextKind, SelectPreviousKind, ToggleNavSection,
};
use super::{CONFIG_AND_STORAGE, NavEvent, NavPanel, NavRow};

impl NavPanel {
    /// The navigation actions that work from anywhere in the window, and their handlers, for
    /// [`Bind`]: the workspace forwards these.
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ToggleNavSection>(Self::toggle_section)
            .bind::<OpenClusterOverview>(|_, _, _, cx| cx.emit(NavEvent::OpenOverview))
            .bind::<OpenExternalSecrets>(|_, _, _, cx| cx.emit(NavEvent::OpenExternalSecrets))
    }

    /// The keyboard cursor's actions: only while the navigation has focus, so they are bound
    /// on its own element and not forwarded.
    pub fn bind_cursor_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<SelectPreviousKind>(|this, _, _, cx| this.move_cursor(-1, cx))
            .bind::<SelectNextKind>(|this, _, _, cx| this.move_cursor(1, cx))
            .bind::<OpenSelectedKind>(|this, _, _, cx| this.open_cursor(cx))
            .bind::<ExpandSection>(|this, _, _, cx| this.expand_cursor(cx))
            .bind::<CollapseSection>(|this, _, _, cx| this.collapse_cursor(cx))
    }

    pub(super) fn register_actions<E: InteractiveElement>(element: E, cx: &Context<Self>) -> E {
        let element = Self::bind_actions(OnView::new(element, cx)).into_element();
        Self::bind_cursor_actions(OnView::new(element, cx)).into_element()
    }

    /// Moves the cursor `step` rows, stopping at the first and the last row, as trees do.
    fn move_cursor(&mut self, step: isize, cx: &mut Context<Self>) {
        let rows = self.rows();
        let Some(at) = self
            .cursor()
            .and_then(|c| rows.iter().position(|r| *r == c))
        else {
            return;
        };
        let next = (at as isize + step).clamp(0, rows.len() as isize - 1) as usize;
        self.cursor = Some(rows[next].clone());
        self.scroll_to_cursor = true;
        cx.notify();
    }

    /// Enter: opens the kind under the cursor, or toggles a section or more row.
    fn open_cursor(&mut self, cx: &mut Context<Self>) {
        match self.cursor() {
            Some(NavRow::Kind(kind)) => cx.emit(NavEvent::Open(kind)),
            Some(NavRow::Section(title)) => self.set_collapsed(&title, None, cx),
            Some(NavRow::ExternalSecrets) => cx.emit(NavEvent::OpenExternalSecrets),
            Some(NavRow::More(key)) => self.toggle_more(&key, cx),
            None => {}
        }
    }

    /// Right: opens the section or more row under the cursor.
    fn expand_cursor(&mut self, cx: &mut Context<Self>) {
        match self.cursor() {
            Some(NavRow::Section(title)) => self.set_collapsed(&title, Some(false), cx),
            Some(NavRow::More(key)) => self.set_more_expanded(&key, true, cx),
            _ => {}
        }
    }

    /// Left: closes the section or expanded more row under the cursor, or the section of the kind
    /// under it, which the cursor moves to.
    fn collapse_cursor(&mut self, cx: &mut Context<Self>) {
        let title = match self.cursor() {
            Some(NavRow::Section(title)) => title,
            Some(NavRow::Kind(kind)) => match self.section_of(&kind) {
                Some(section) => section.title.clone(),
                None => return,
            },
            Some(NavRow::ExternalSecrets) => CONFIG_AND_STORAGE.to_owned(),
            Some(NavRow::More(key)) => {
                if self
                    .tree()
                    .is_some_and(|(cluster, _)| self.more_expanded(cluster, &key))
                {
                    self.set_more_expanded(&key, false, cx);
                    return;
                }
                if key == EMPTY_GROUPS_KEY {
                    return;
                }
                key
            }
            None => return,
        };
        self.cursor = Some(NavRow::Section(title.clone()));
        self.scroll_to_cursor = true;
        self.set_collapsed(&title, Some(true), cx);
    }

    /// Opens (`Some(false)`), closes (`Some(true)`) or toggles (`None`) the section `title`.
    fn set_collapsed(&mut self, title: &str, collapsed: Option<bool>, cx: &mut Context<Self>) {
        let (Some((cluster, _)), Some(section)) = (self.tree(), self.section(title)) else {
            return;
        };
        let (cluster, section) = (cluster.clone(), section.clone());
        let sections = self.collapsed.entry(cluster).or_default();
        if collapsed.is_none_or(|c| c != sections.is_collapsed(&section)) {
            sections.toggle(&section);
            cx.notify();
        }
    }

    fn section_of(&self, kind: &flint_core::KindId) -> Option<&NavSection> {
        self.tree()?
            .1
            .navigation
            .sections
            .iter()
            .find(|s| s.entries.iter().any(|e| e.id == *kind))
    }

    /// Whether the navigation shows sections (a discovery arrived).
    pub(in crate::ui) fn has_sections(&self) -> bool {
        self.tree().is_some()
    }

    fn section(&self, title: &str) -> Option<&NavSection> {
        self.tree()?
            .1
            .navigation
            .sections
            .iter()
            .find(|s| s.title.eq_ignore_ascii_case(title))
    }

    fn more_key(&self, title: &str) -> Option<&str> {
        let (_, discovery) = self.tree()?;
        let folded = self.folded(&discovery.navigation.sections);
        if title.is_empty() || title == EMPTY_GROUPS_KEY {
            return (!folded.empty_groups.is_empty()).then_some(EMPTY_GROUPS_KEY);
        }
        folded
            .sections
            .into_iter()
            .find(|s| !s.hidden.is_empty() && s.section.title.eq_ignore_ascii_case(title))
            .map(|s| s.section.title.as_str())
    }

    /// Opens or closes a more row, kept under the tree's key: the active cluster, or an open
    /// set's first member while no cluster is active.
    fn toggle_more(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(cluster) = self.tree().map(|(cluster, _)| cluster.clone()) else {
            return;
        };
        let open = !self.more_expanded(&cluster, key);
        self.set_more_expanded(key, open, cx);
    }

    /// Sets a more row open (`true`) or closed (`false`), emitting [`NavEvent::MoreToggled`]
    /// only when its state changes.
    fn set_more_expanded(&mut self, key: &str, open: bool, cx: &mut Context<Self>) {
        let Some(cluster) = self.tree().map(|(cluster, _)| cluster.clone()) else {
            return;
        };
        let mut expanded = self
            .expanded_more
            .get(&cluster)
            .cloned()
            .unwrap_or_default();
        let changed = if open {
            expanded.insert(key.to_owned())
        } else {
            expanded.remove(key)
        };
        if !changed {
            return;
        }
        self.set_expanded_more(&cluster, expanded.clone(), cx);
        cx.emit(NavEvent::MoreToggled { cluster, expanded });
    }

    /// [`ToggleNavSection`] takes a section title as shown, or the key of a more row.
    pub(in crate::ui) fn check_section(
        &self,
        action: &ToggleNavSection,
    ) -> Result<(), ActionError> {
        if action.more {
            if self.more_key(&action.section).is_some() {
                return Ok(());
            }
            return Err(ActionError::rejected::<ToggleNavSection>(format!(
                "no more row for section {:?}",
                action.section,
            )));
        }
        if self.section(&action.section).is_some() {
            Ok(())
        } else {
            Err(ActionError::rejected::<ToggleNavSection>(format!(
                "no section {}",
                action.section
            )))
        }
    }

    /// Opens or closes a section or more row.
    fn toggle_section(
        &mut self,
        action: &ToggleNavSection,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.more {
            if let Some(key) = self.more_key(&action.section).map(str::to_owned) {
                self.toggle_more(&key, cx);
            }
            return;
        }
        self.set_collapsed(&action.section, None, cx);
    }

    /// Opens the section titled `title`, for tests outside this module.
    #[cfg(test)]
    pub(in crate::ui) fn open_section_for_tests(&mut self, title: &str, cx: &mut Context<Self>) {
        self.set_collapsed(title, Some(false), cx);
    }

    /// Puts the keyboard cursor on `row`, for tests outside this module.
    #[cfg(test)]
    pub(in crate::ui) fn put_cursor_on_for_tests(&mut self, row: NavRow) {
        self.cursor = Some(row);
    }

    /// Enter on the cursor's row, for tests outside this module.
    #[cfg(test)]
    pub(in crate::ui) fn press_enter_for_tests(&mut self, cx: &mut Context<Self>) {
        self.open_cursor(cx);
    }

    /// Whether the section titled `title` is collapsed, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn is_collapsed(&self, title: &str) -> Option<bool> {
        let (cluster, _) = self.tree()?;
        let section = self.section(title)?;
        Some(
            self.collapsed
                .get(cluster)
                .cloned()
                .unwrap_or_default()
                .is_collapsed(section),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use flint_core::{ClusterDiscovery, NavSection, Navigation, SectionKind};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::NavPanel;
    use crate::ui::registry::{Scope, ToggleNavSection, tests::assert_binds_scope};

    #[test]
    fn every_navigation_action_is_bound() {
        assert_binds_scope(Scope::Navigation, |names| {
            NavPanel::bind_cursor_actions(NavPanel::bind_actions(names))
        });
    }

    // ToggleNavSection opens and closes a section by title, as clicking its header does.
    #[gpui_kit::test]
    fn toggle_nav_section_opens_and_closes(cx: &mut TestAppContext) {
        let section = |title: &str, kind| NavSection {
            title: title.into(),
            kind,
            entries: Vec::new(),
        };
        let discovery = ClusterDiscovery {
            navigation: Navigation {
                sections: vec![
                    section("Workloads", SectionKind::BuiltIn),
                    section("Network", SectionKind::BuiltIn),
                ],
            },
            kinds: Vec::new(),
            incomplete_groups: Vec::new(),
        };
        let nav = cx.new(NavPanel::new);
        nav.update(cx, |nav, cx| {
            nav.set_cluster(Some("a".into()), Some(Arc::new(discovery)), None, cx)
        });
        let collapsed =
            |cx: &mut TestAppContext| nav.read_with(cx, |nav, _| nav.is_collapsed("Network"));
        assert_eq!(collapsed(cx), Some(true));
        let toggle = ToggleNavSection {
            section: "network".into(),
            ..Default::default()
        };
        assert!(
            nav.read_with(cx, |nav, _| nav.check_section(&toggle))
                .is_ok()
        );
        let window = cx.add_empty_window();
        window
            .update(|window, cx| nav.update(cx, |nav, cx| nav.toggle_section(&toggle, window, cx)));
        assert_eq!(collapsed(cx), Some(false));
        let missing = ToggleNavSection {
            section: "Nope".into(),
            ..Default::default()
        };
        assert!(
            nav.read_with(cx, |nav, _| nav.check_section(&missing))
                .is_err()
        );
    }

    // An open set with no active cluster keeps its open sections under its first member. That
    // member leaving the kubeconfig does not reset them on every update (#143).
    #[gpui_kit::test]
    fn a_set_keeps_its_open_sections_when_its_first_member_leaves(cx: &mut TestAppContext) {
        use crate::ui::set_kinds::MemberKinds;
        use crate::ui::support_tests::{discovery, entry, section};

        let found = discovery(vec![
            section(
                "Workloads",
                SectionKind::BuiltIn,
                vec![entry("", "pods", "Pod", "Pods", true)],
            ),
            section(
                "Network",
                SectionKind::BuiltIn,
                vec![entry("", "services", "Service", "Services", true)],
            ),
        ]);
        let found = Arc::new(ClusterDiscovery::new(found.kinds));
        let member = |name: &str| MemberKinds {
            cluster: name.into(),
            shown: name.into(),
            discovery: Some(found.clone()),
            complete: true,
            signed_out: false,
            invalid: false,
        };
        let nav = cx.new(NavPanel::new);
        nav.update(cx, |nav, cx| {
            nav.set_cluster_set(Some(vec![member("gone"), member("kept")]), None, cx)
        });
        let toggle = ToggleNavSection {
            section: "Network".into(),
            ..Default::default()
        };
        let window = cx.add_empty_window();
        window
            .update(|window, cx| nav.update(cx, |nav, cx| nav.toggle_section(&toggle, window, cx)));
        let collapsed =
            |cx: &mut TestAppContext| nav.read_with(cx, |nav, _| nav.is_collapsed("Network"));
        assert_eq!(collapsed(cx), Some(false));

        nav.update(cx, |nav, _| {
            nav.retain_clusters(|cluster| cluster == "kept")
        });
        assert_eq!(collapsed(cx), Some(false), "still open");
        nav.update(cx, |nav, cx| nav.set_cluster_set(None, None, cx));
        nav.update(cx, |nav, _| {
            nav.retain_clusters(|cluster| cluster == "kept")
        });
        assert_eq!(
            nav.read_with(cx, |nav, _| nav.remembered_clusters()),
            0,
            "gone with the set"
        );
    }

    // The first member of an open set keeps its open more rows as well as its sections when it
    // leaves the kubeconfig.
    #[gpui_kit::test]
    fn an_open_sets_first_member_keeps_its_open_more_rows(cx: &mut TestAppContext) {
        use crate::ui::set_kinds::MemberKinds;
        use crate::ui::support_tests::{discovery, entry, section};
        let found = discovery(vec![section(
            "Workloads",
            SectionKind::BuiltIn,
            vec![entry("", "pods", "Pod", "Pods", true)],
        )]);
        let found = Arc::new(ClusterDiscovery::new(found.kinds));
        let member = |name: &str| MemberKinds {
            cluster: name.into(),
            shown: name.into(),
            discovery: Some(found.clone()),
            complete: true,
            signed_out: false,
            invalid: false,
        };
        let nav = cx.new(NavPanel::new);
        nav.update(cx, |nav, cx| {
            nav.set_cluster_set(Some(vec![member("gone"), member("kept")]), None, cx);
            nav.set_expanded_more("gone", ["Workloads".to_owned()].into(), cx);
            nav.set_expanded_more("kept", ["Workloads".to_owned()].into(), cx);
            nav.set_expanded_more("other", ["Workloads".to_owned()].into(), cx);
            nav.retain_clusters(|cluster| cluster == "kept");
        });
        nav.read_with(cx, |nav, _| {
            assert!(nav.more_expanded("gone", "Workloads"));
            assert!(nav.more_expanded("kept", "Workloads"));
            assert!(!nav.more_expanded("other", "Workloads"));
        });
    }

    // An open set with no active cluster keeps its more rows under its first member, as it
    // shows them: they open and close like a cluster's.
    #[gpui_kit::test]
    fn a_set_with_no_active_cluster_opens_its_more_rows(cx: &mut TestAppContext) {
        use crate::ui::set_kinds::MemberKinds;
        use crate::ui::support_tests::{discovery, entry, section};
        use flint_core::settings::EMPTY_GROUPS_KEY;
        use flint_core::{KindId, ObjectCount, SyncState};

        let found = discovery(vec![
            section(
                "Workloads",
                SectionKind::BuiltIn,
                vec![entry("", "pods", "Pod", "Pods", true)],
            ),
            section(
                "Network",
                SectionKind::BuiltIn,
                vec![
                    entry("", "services", "Service", "Services", true),
                    entry("", "endpoints", "Endpoints", "Endpoints", true),
                    entry(
                        "networking.k8s.io",
                        "ingresses",
                        "Ingress",
                        "Ingresses",
                        true,
                    ),
                ],
            ),
            section(
                "example.com",
                SectionKind::ApiGroup,
                vec![entry("example.com", "widgets", "Widget", "Widgets", true)],
            ),
        ]);
        let found = Arc::new(ClusterDiscovery::new(found.kinds));
        let member = |name: &str| MemberKinds {
            cluster: name.into(),
            shown: name.into(),
            discovery: Some(found.clone()),
            complete: true,
            signed_out: false,
            invalid: false,
        };
        let ids: Vec<KindId> = found
            .navigation
            .sections
            .iter()
            .flat_map(|s| &s.entries)
            .map(|e| e.id.clone())
            .collect();
        let used: Vec<&KindId> = ids
            .iter()
            .filter(|id| matches!(id.plural(), "pods" | "services"))
            .collect();
        let states: Vec<_> = ids
            .iter()
            .map(|id| (id.clone(), SyncState::Synced))
            .collect();
        let counts: Vec<_> = ids
            .iter()
            .map(|id| {
                let objects = usize::from(used.contains(&id));
                let count = ObjectCount {
                    objects,
                    ..ObjectCount::default()
                };
                (id.clone(), count)
            })
            .collect();
        let nav = cx.new(NavPanel::new);
        nav.update(cx, |nav, cx| {
            nav.set_cluster_set(Some(vec![member("a"), member("b")]), None, cx);
            nav.set_folding(true, cx);
            nav.set_member_states("a", &states, &counts, cx);
            nav.set_member_states("b", &states, &counts, cx);
        });
        let window = cx.add_empty_window();
        for section in ["Network", ""] {
            let toggle = ToggleNavSection {
                section: section.into(),
                more: true,
            };
            window.update(|window, cx| {
                nav.update(cx, |nav, cx| {
                    assert!(nav.check_section(&toggle).is_ok());
                    nav.toggle_section(&toggle, window, cx);
                })
            });
        }
        nav.read_with(cx, |nav, _| {
            assert!(nav.more_expanded("a", "Network"));
            assert!(nav.more_expanded("a", EMPTY_GROUPS_KEY));
        });
    }

    fn entries(group: &str, plurals: &[&str]) -> Vec<flint_core::NavEntry> {
        plurals
            .iter()
            .map(|plural| flint_core::NavEntry {
                id: flint_core::KindId::new(group, plural),
                label: (*plural).into(),
                kind: (*plural).into(),
                singular: String::new(),
                short_names: Vec::new(),
                api_version: "v1".into(),
                namespaced: true,
                listable: true,
                watchable: true,
            })
            .collect()
    }

    /// A navigation panel in a window `height` tall, over `sections`.
    fn open_nav(
        cx: &mut TestAppContext,
        height: f32,
        sections: Vec<NavSection>,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<NavPanel>) {
        use gpui_kit::{Bounds, Point, WindowBounds, WindowOptions, px, size};
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::text_size::use_default_for_test(cx);
            crate::ui::registry::init(cx);
        });
        let discovery = Arc::new(ClusterDiscovery {
            navigation: Navigation { sections },
            kinds: Vec::new(),
            incomplete_groups: Vec::new(),
        });
        cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(220.), px(height)),
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        let mut nav = NavPanel::new(cx);
                        nav.set_cluster(Some("a".into()), Some(discovery), None, cx);
                        nav
                    })
                },
            )
            .unwrap()
        })
    }

    // covers UP-28: with sections open the rows overflow the column; they must keep their height
    // and scroll, not squeeze together and clip the last header ("OTHER").
    #[gpui_kit::test]
    fn rows_keep_their_height_and_scroll_when_sections_overflow(cx: &mut TestAppContext) {
        use gpui_kit::ScrollDelta;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{point, px};

        let workloads = [
            "pods",
            "deployments",
            "statefulsets",
            "daemonsets",
            "replicasets",
        ];
        let config = [
            "configmaps",
            "secrets",
            "persistentvolumeclaims",
            "storageclasses",
        ];
        let sections = vec![
            NavSection {
                title: "Workloads".into(),
                kind: SectionKind::BuiltIn,
                entries: entries("", &workloads),
            },
            NavSection {
                title: "Config & Storage".into(),
                kind: SectionKind::BuiltIn,
                entries: entries("", &config),
            },
            NavSection {
                title: "example.com".into(),
                kind: SectionKind::ApiGroup,
                entries: entries("example.com", &["widgets"]),
            },
            NavSection {
                title: "Other".into(),
                kind: SectionKind::Other,
                entries: entries("", &["bindings", "podtemplates"]),
            },
        ];
        // Room for about eight rows: Workloads and Config & Storage open need twelve.
        let (window, nav) = open_nav(cx, 200., sections);
        cx.update_window(window, |_, window, cx| {
            nav.update(cx, |nav, cx| {
                nav.toggle_section(
                    &ToggleNavSection {
                        section: "Config & Storage".into(),
                        ..Default::default()
                    },
                    window,
                    cx,
                )
            })
        })
        .unwrap();
        cx.run_until_parked();
        let other = ("nav-section", 3usize);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let mut ids: Vec<gpui_kit::ElementId> = workloads
                .iter()
                .chain(&config)
                .map(|plural| format!("nav-{plural}").into())
                .collect();
            ids.extend((0..4usize).map(|i| ("nav-section", i).into()));
            for id in ids {
                let row = window.find(id.clone());
                assert_eq!(
                    f32::from(row.bounds().size.height),
                    24.,
                    "{id:?} is {:?} tall",
                    row.bounds().size.height
                );
            }
            // The last header is below the fold, not squeezed into it.
            let other = window.find(other).bounds();
            assert!(
                f32::from(other.origin.y) >= 200.,
                "OTHER is at {:?}",
                other.origin.y
            );
            window.scroll("nav", ScrollDelta::Pixels(point(px(0.), px(-1000.))), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let header = window.find(other);
            let bounds = header.bounds();
            assert!(header.visible(), "OTHER is not in view after scrolling");
            assert_eq!(f32::from(bounds.size.height), 24.);
            assert!(
                f32::from(bounds.origin.y + bounds.size.height) <= 200.,
                "OTHER ends at {:?}, past the window",
                bounds.origin.y + bounds.size.height
            );
        })
        .unwrap();
    }

    // covers UP-04: a failed connection offers Retry once, in the main area, not again here.
    #[gpui_kit::test]
    fn retry_shows_here_only_for_a_failed_discovery(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let (window, nav) = open_nav(cx, 300., Vec::new());
        let retry_shown = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.try_find("nav-retry").is_some()
            })
            .unwrap()
        };
        nav.update(cx, |nav, cx| {
            nav.set_cluster(Some("b".into()), None, None, cx);
            nav.set_connection_failed(true, cx);
        });
        assert!(!retry_shown(cx));
        nav.update(cx, |nav, cx| {
            nav.set_connection_failed(false, cx);
            nav.set_cluster(Some("b".into()), None, Some("discovery: 503".into()), cx);
        });
        assert!(retry_shown(cx));
    }
}

#[cfg(test)]
#[path = "nav_tests.rs"]
mod view_tests;
