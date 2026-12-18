//! The navigation's part of the visible view tree ([`crate::ui::view_state`]).

use flint_core::settings::EMPTY_GROUPS_KEY;

use super::super::view_state::{NavEntryState, NavSectionState, NavState, error_text};
use super::{
    CONFIG_AND_STORAGE, EXTERNAL_SECRETS_ID, EXTERNAL_SECRETS_LABEL, FoldedSection, Marker,
    NavPanel, NavRow,
};

impl NavPanel {
    /// The sections, and the entries of the open ones. `None` with no cluster active.
    pub fn view_state(&self) -> Option<NavState> {
        // An open set's kinds are still coming; the active cluster's state is not theirs.
        let own = self.set.is_none();
        let scroll_offset = -f32::from(self.scroll.offset().y);
        let error = self.error.as_deref().filter(|_| own).map(error_text);
        let Some((cluster, discovery)) = self.tree() else {
            if own {
                self.cluster.as_ref()?;
            }
            let status = if own && self.awaiting_confirmation {
                "waiting"
            } else if own && (self.connection_failed || self.error.is_some()) {
                "failed"
            } else {
                "discovering"
            };
            return Some(NavState {
                status,
                error,
                scroll_offset,
                sections: Vec::new(),
                empty_groups: 0,
                empty_groups_expanded: false,
            });
        };
        let collapsed = self.collapsed.get(cluster).cloned().unwrap_or_default();
        let cursor = self.cursor();
        let folded = self.folded(&discovery.navigation.sections);
        let empty_groups = folded.empty_groups.len();
        let empty_groups_expanded =
            empty_groups > 0 && self.more_expanded(cluster, EMPTY_GROUPS_KEY);
        let sections = folded
            .sections
            .into_iter()
            .chain(
                folded
                    .empty_groups
                    .into_iter()
                    .filter(|_| empty_groups_expanded)
                    .map(|section| FoldedSection::plain(section, &|kind| self.use_of(kind))),
            )
            .map(|folded| {
                let section = folded.section;
                let is_collapsed = collapsed.is_collapsed(section);
                let more = folded.hidden.len();
                let more_expanded = more > 0 && self.more_expanded(cluster, &section.title);
                NavSectionState {
                    title: section.title.clone(),
                    collapsed: is_collapsed,
                    count: folded.count
                        + usize::from(
                            section.title == CONFIG_AND_STORAGE && self.has_external_secrets(),
                        ),
                    more,
                    more_expanded,
                    cursor: cursor == Some(NavRow::Section(section.title.clone())),
                    entries: if is_collapsed {
                        Vec::new()
                    } else {
                        let external = (section.title == CONFIG_AND_STORAGE
                            && self.has_external_secrets())
                        .then(|| NavEntryState {
                            kind: EXTERNAL_SECRETS_ID.to_owned(),
                            label: EXTERNAL_SECRETS_LABEL.to_owned(),
                            selected: self.external_secrets_open,
                            cursor: cursor == Some(NavRow::ExternalSecrets),
                            marker: None,
                            badge: None,
                            problems: None,
                            empty: false,
                        });
                        let kind = |entry: &flint_core::NavEntry| NavEntryState {
                            kind: entry.id.to_string(),
                            label: entry.label.clone(),
                            selected: self.selected.as_ref() == Some(&entry.id),
                            cursor: cursor == Some(NavRow::Kind(entry.id.clone())),
                            marker: self.entry_marker(&entry.id).map(marker_name),
                            badge: self
                                .set
                                .as_ref()
                                .and_then(|set| set.coverage(&entry.id))
                                .and_then(|coverage| coverage.badge()),
                            problems: self.problems.get(&entry.id).map(|badge| badge.text.clone()),
                            empty: self.is_empty_kind(&entry.id),
                        };
                        // In the order the navigation draws them: the shown kinds, External
                        // Secrets when present, then the empty kinds under their expanded row.
                        let hidden = if more_expanded {
                            folded.hidden.as_slice()
                        } else {
                            &[]
                        };
                        folded
                            .shown
                            .iter()
                            .map(|entry| kind(entry))
                            .chain(external)
                            .chain(hidden.iter().map(|entry| kind(entry)))
                            .collect()
                    },
                }
            })
            .collect();
        Some(NavState {
            status: "ready",
            error,
            scroll_offset,
            sections,
            empty_groups,
            empty_groups_expanded,
        })
    }
}

fn marker_name(marker: Marker) -> &'static str {
    match marker {
        Marker::Loading => "loading",
        Marker::Reconnecting => "reconnecting",
        Marker::Failed => "failed",
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{Marker, NavPanel, marker_name};

    #[test]
    fn markers_have_names() {
        assert_eq!(marker_name(Marker::Loading), "loading");
        assert_eq!(marker_name(Marker::Failed), "failed");
    }

    #[gpui_kit::test]
    fn no_cluster_no_navigation(cx: &mut TestAppContext) {
        let nav = cx.new(NavPanel::new);
        assert_eq!(nav.read_with(cx, |nav, _| nav.view_state()), None);
        nav.update(cx, |nav, cx| {
            nav.set_cluster(Some("a".into()), None, None, cx)
        });
        let state = nav.read_with(cx, |nav, _| nav.view_state()).unwrap();
        assert_eq!(state.status, "discovering");
        assert!(state.sections.is_empty());
    }
}
