//! A view of discovery that keeps unknown and open kinds visible (ADR-0019).

use flint_core::{KindId, KindUse, NavEntry, NavSection, SectionKind};

/// Minimum number of hidden entries needed to show a collapsed row: hiding one entry behind a
/// one-row toggle saves no space.
const MIN_FOLDED: usize = 2;

pub(super) struct Folded<'a> {
    pub sections: Vec<FoldedSection<'a>>,
    pub empty_groups: Vec<&'a NavSection>,
}

pub(super) struct FoldedSection<'a> {
    pub section: &'a NavSection,
    pub shown: Vec<&'a NavEntry>,
    pub hidden: Vec<&'a NavEntry>,
    pub in_use: usize,
    /// What a collapsed header counts: the kinds in use while folding, else every kind.
    pub count: usize,
}

impl<'a> FoldedSection<'a> {
    /// Every kind shown, with the count of the kinds in use (an empty group's kinds).
    pub fn plain(section: &'a NavSection, use_of: &dyn Fn(&KindId) -> KindUse) -> Self {
        let mut folded = Self::new(section, use_of, None, false);
        folded.count = folded.in_use;
        folded
    }

    /// The entries to display, always in discovery (`section.entries`) order: every entry when
    /// the section's collapsed row is expanded, otherwise only the shown entries.
    pub fn visible_entries(&self, expanded: bool) -> Vec<&'a NavEntry> {
        if expanded && !self.hidden.is_empty() {
            self.section.entries.iter().collect()
        } else {
            self.shown.clone()
        }
    }

    fn new(
        section: &'a NavSection,
        use_of: &dyn Fn(&KindId) -> KindUse,
        open: Option<&KindId>,
        folding: bool,
    ) -> Self {
        let mut result = Self {
            section,
            shown: Vec::new(),
            hidden: Vec::new(),
            in_use: 0,
            count: 0,
        };
        for entry in &section.entries {
            let usage = use_of(&entry.id);
            if usage == KindUse::InUse {
                result.in_use += 1;
            }
            if folding && usage == KindUse::NotInUse && open != Some(&entry.id) {
                result.hidden.push(entry);
            } else {
                result.shown.push(entry);
            }
        }
        result.count = if folding {
            result.in_use
        } else {
            section.entries.len()
        };
        result
    }
}

pub(super) fn fold<'a>(
    sections: &'a [NavSection],
    use_of: &dyn Fn(&KindId) -> KindUse,
    open: Option<&KindId>,
    folding: bool,
) -> Folded<'a> {
    let mut result = Folded {
        sections: Vec::new(),
        empty_groups: Vec::new(),
    };
    for section in sections {
        let mut folded = FoldedSection::new(section, use_of, open, folding);
        if folding && section.kind == SectionKind::ApiGroup && folded.shown.is_empty() {
            result.empty_groups.push(section);
        } else {
            if folded.hidden.len() < MIN_FOLDED {
                folded.hidden.clear();
                folded.shown = section.entries.iter().collect();
            }
            result.sections.push(folded);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_core::{ObjectCount, SyncState, UseTracker};

    fn section(title: &str, kind: SectionKind, plurals: &[&str]) -> NavSection {
        NavSection {
            title: title.into(),
            kind,
            entries: plurals
                .iter()
                .map(|plural| NavEntry {
                    id: KindId::new(
                        if kind == SectionKind::ApiGroup {
                            title
                        } else {
                            ""
                        },
                        plural,
                    ),
                    label: (*plural).into(),
                    kind: (*plural).into(),
                    singular: String::new(),
                    short_names: Vec::new(),
                    api_version: "v1".into(),
                    namespaced: true,
                    listable: true,
                    watchable: true,
                })
                .collect(),
        }
    }

    fn count(objects: usize) -> ObjectCount {
        ObjectCount {
            objects,
            ..ObjectCount::default()
        }
    }

    fn tracker(sections: &[NavSection], used: &[&NavEntry], unused: &[&NavEntry]) -> UseTracker {
        let mut tracker = UseTracker::default();
        let states: Vec<_> = used
            .iter()
            .chain(unused)
            .map(|entry| (entry.id.clone(), SyncState::Synced))
            .collect();
        let counts: Vec<_> = used
            .iter()
            .map(|entry| (entry.id.clone(), count(1)))
            .chain(unused.iter().map(|entry| (entry.id.clone(), count(0))))
            .collect();
        tracker.update(sections.iter().flat_map(|s| &s.entries), &states, &counts);
        tracker
    }

    #[test]
    fn counts_used_kinds_and_shows_unknown_and_open_kinds_in_order() {
        let sections = [section(
            "Workloads",
            SectionKind::BuiltIn,
            &["pods", "jobs", "deployments", "daemonsets", "cronjobs"],
        )];
        let entries = &sections[0].entries;
        let kinds = tracker(
            &sections,
            &[&entries[2]],
            &[&entries[0], &entries[3], &entries[4]],
        );
        let result = fold(&sections, &|id| kinds.get(id), Some(&entries[3].id), true);
        let workloads = &result.sections[0];
        assert_eq!(workloads.shown, [&entries[1], &entries[2], &entries[3]]);
        assert_eq!(workloads.hidden, [&entries[0], &entries[4]]);
        assert_eq!(workloads.in_use, 1);
        assert!(result.empty_groups.is_empty());
    }

    #[test]
    fn single_hidden_entry_stays_inline_in_discovery_order() {
        let sections = [section(
            "Workloads",
            SectionKind::BuiltIn,
            &["deployments", "pods", "jobs"],
        )];
        let entries = &sections[0].entries;
        let kinds = tracker(&sections, &[&entries[1], &entries[2]], &[&entries[0]]);
        let result = fold(&sections, &|id| kinds.get(id), None, true);
        let workloads = &result.sections[0];
        assert_eq!(workloads.shown, [&entries[0], &entries[1], &entries[2]]);
        assert!(workloads.hidden.is_empty());
        assert_eq!(workloads.in_use, 2);
        assert_eq!(workloads.count, 2);

        // Selecting one of two empty kinds leaves only one hidden, so all three show inline.
        let kinds = tracker(&sections, &[&entries[1]], &[&entries[0], &entries[2]]);
        let result = fold(&sections, &|id| kinds.get(id), Some(&entries[0].id), true);
        let workloads = &result.sections[0];
        assert_eq!(workloads.shown, [&entries[0], &entries[1], &entries[2]]);
        assert!(workloads.hidden.is_empty());
        assert_eq!(workloads.in_use, 1);
    }

    #[test]
    fn visible_entries_keep_discovery_order_when_collapsed_expanded_or_selected() {
        let sections = [section(
            "Workloads",
            SectionKind::BuiltIn,
            &[
                "pods",
                "deployments",
                "replicationcontrollers",
                "jobs",
                "cronjobs",
            ],
        )];
        let entries = &sections[0].entries;
        let kinds = tracker(
            &sections,
            &[&entries[0], &entries[4]],
            &[&entries[1], &entries[2], &entries[3]],
        );

        let result = fold(&sections, &|id| kinds.get(id), None, true);
        let workloads = &result.sections[0];
        assert_eq!(workloads.visible_entries(false), [&entries[0], &entries[4]]);
        assert_eq!(
            workloads.visible_entries(true),
            [
                &entries[0],
                &entries[1],
                &entries[2],
                &entries[3],
                &entries[4],
            ]
        );

        let result = fold(&sections, &|id| kinds.get(id), Some(&entries[2].id), true);
        let workloads = &result.sections[0];
        assert_eq!(
            workloads.visible_entries(false),
            [&entries[0], &entries[2], &entries[4]]
        );
        assert_eq!(
            workloads.visible_entries(true),
            [
                &entries[0],
                &entries[1],
                &entries[2],
                &entries[3],
                &entries[4],
            ]
        );
    }

    #[test]
    fn keeps_built_in_and_other_headers_and_collects_empty_api_groups() {
        let sections = [
            section("Workloads", SectionKind::BuiltIn, &["pods", "jobs"]),
            section("empty.com", SectionKind::ApiGroup, &["widgets"]),
            section("new.com", SectionKind::ApiGroup, &["gadgets"]),
            section("Other", SectionKind::Other, &["bindings", "events"]),
        ];
        let kinds = tracker(
            &sections,
            &[],
            &[
                &sections[0].entries[0],
                &sections[0].entries[1],
                &sections[1].entries[0],
                &sections[3].entries[0],
                &sections[3].entries[1],
            ],
        );
        let result = fold(&sections, &|id| kinds.get(id), None, true);
        assert_eq!(result.empty_groups, [&sections[1]]);
        assert_eq!(result.sections.len(), 3);
        for (folded, section) in
            result
                .sections
                .iter()
                .zip([&sections[0], &sections[2], &sections[3]])
        {
            assert_eq!(folded.section, section);
            assert_eq!(folded.in_use, 0);
            assert_eq!(
                folded.shown.len(),
                usize::from(section.kind == SectionKind::ApiGroup)
            );
            assert_eq!(
                folded.hidden.len(),
                if section.kind == SectionKind::ApiGroup {
                    0
                } else {
                    2
                }
            );
        }
        let result = fold(
            &sections,
            &|id| kinds.get(id),
            Some(&sections[1].entries[0].id),
            true,
        );
        assert!(result.empty_groups.is_empty());
        assert_eq!(result.sections[1].shown, [&sections[1].entries[0]]);
    }

    #[test]
    fn without_folding_all_sections_and_entries_stay_visible() {
        let sections = [section("empty.com", SectionKind::ApiGroup, &["widgets"])];
        let entry = &sections[0].entries[0];
        let kinds = tracker(&sections, &[], &[entry]);
        let result = fold(&sections, &|id| kinds.get(id), None, false);
        assert_eq!(result.sections[0].shown, [entry]);
        assert!(result.sections[0].hidden.is_empty());
        assert!(result.empty_groups.is_empty());
    }
}
