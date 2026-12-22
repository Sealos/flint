//! How wide a list's columns are drawn in the room it has, the same for one cluster's list and a
//! cluster set's: which columns a narrow list leaves out, and which give way so that the rest
//! stay in view.

use flint_core::{Column, ColumnRole};

use super::super::list_model::{
    self, CELL_PADDING, CHAR_WIDTH, Give, ShedRules, shed_columns, squeeze_identity,
};
use super::super::list_usage::{self, UsageWidths};
use super::{
    SCROLLBAR_TRACK, SQUEEZED_NAMESPACE_CHARS, SQUEEZED_STATUS_CHARS, USAGE_BAR_GAP,
    USAGE_GROUP_GAP, fit_beside_detail,
};

/// The least the Cluster column of a set's list keeps, in characters, its colour tag included.
const CLUSTER_MIN_CHARS: usize = 14;

/// How narrow a usage bar gets before the names beside it are cut.
pub(super) const USAGE_BAR_MIN_WIDTH: f32 = 20.;

/// What a list's columns have to fit.
pub(super) struct Fit<'a> {
    pub columns: &'a [Column],
    /// The Cluster column, in a set's list: like the name, it is never left out.
    pub cluster: Option<usize>,
    /// The pane's width.
    pub room: f32,
    /// A row's detail is open beside the list, which then never scrolls sideways.
    pub beside_detail: bool,
    pub rules: ShedRules,
    pub usage: UsageWidths,
}

impl Fit<'_> {
    /// Fits `drawn`, the columns at their measured widths. `sorted` holds for the column the
    /// rows are sorted by, which stays.
    pub(super) fn apply(&self, drawn: &mut Vec<(usize, f32)>, sorted: impl Fn(usize) -> bool) {
        let columns = self.columns;
        let width = |chars: usize| chars as f32 * CHAR_WIDTH + CELL_PADDING;
        let name_min = width(list_model::NAME_MIN_CHARS);
        let namespace_min = width(SQUEEZED_NAMESPACE_CHARS);
        let room = self.room - SCROLLBAR_TRACK;
        let stays = |i: usize| self.cluster == Some(i) || sorted(i);

        self.narrow_cluster(drawn, room, width(CLUSTER_MIN_CHARS));
        shed_columns(
            drawn,
            columns,
            self.room,
            name_min,
            namespace_min,
            self.rules,
            stays,
        );
        if self.beside_detail {
            let mins = [name_min, namespace_min, width(SQUEEZED_STATUS_CHARS)];
            fit_beside_detail(drawn, columns, room, mins, stays);
            return;
        }
        let narrows_to = |role: ColumnRole, min: f32| Give {
            columns: drawn
                .iter()
                .map(|&(i, _)| i)
                .filter(|&i| columns[i].role == role)
                .take(1)
                .collect(),
            by: drawn
                .iter()
                .find(|&&(i, _)| columns[i].role == role)
                .map_or(0., |&(_, width)| (width - min).max(0.)),
        };
        let bars = Give {
            columns: drawn
                .iter()
                .map(|&(i, _)| i)
                .filter(|&i| {
                    list_usage::is_usage(columns[i].role) && self.usage.has_bars(columns[i].role)
                })
                .collect(),
            by: list_usage::BAR_CHARS as f32 * CHAR_WIDTH - USAGE_BAR_GAP - USAGE_BAR_MIN_WIDTH,
        };
        let group_gap = Give {
            columns: drawn
                .iter()
                .map(|&(i, _)| i)
                .filter(|&i| columns[i].role == ColumnRole::MemoryUsage)
                .collect(),
            by: USAGE_GROUP_GAP,
        };
        // Namespaces repeat down the list and a bar is a hint beside its number, so both give
        // way before the names that tell rows apart.
        let gives = [
            narrows_to(ColumnRole::Namespace, namespace_min),
            bars,
            group_gap,
            narrows_to(ColumnRole::Name, name_min),
        ];
        squeeze_identity(drawn, columns, room, &gives);
    }

    /// Narrows the Cluster column first, down to `min`: its colour tag and tooltip still name
    /// the cluster.
    fn narrow_cluster(&self, drawn: &mut [(usize, f32)], room: f32, min: f32) {
        let over = drawn
            .iter()
            .take_while(|&&(i, _)| self.columns[i].priority == 0)
            .map(|(_, width)| width)
            .sum::<f32>()
            - room;
        if let Some((_, width)) = drawn.iter_mut().find(|(i, _)| self.cluster == Some(*i))
            && over > 0.
            && *width > min
        {
            *width = (*width - over).max(min);
        }
    }
}

/// How many of the `drawn` columns, from the left, stay in view while the rest scroll sideways:
/// those up to the name (and in a set's list the cluster before it).
pub(super) fn pinned(drawn: &[(usize, f32)], columns: &[Column], cluster: Option<usize>) -> usize {
    drawn
        .iter()
        .take_while(|&&(i, _)| columns[i].role == ColumnRole::Name || cluster == Some(i))
        .count()
}

#[cfg(test)]
mod tests {
    use flint_core::ColumnType;

    use super::super::column_width;
    use super::*;

    fn column(name: &str, role: ColumnRole, ty: ColumnType) -> Column {
        Column::synthetic(name, ty, role)
    }

    /// A pods list's columns at the widths `chars` measured, with the Cluster column first when
    /// `cluster` gives its width.
    fn pods(cluster: Option<usize>, chars: [usize; 8]) -> (Vec<Column>, Vec<(usize, f32)>) {
        let mut columns = vec![
            column("Name", ColumnRole::Name, ColumnType::String),
            column("Namespace", ColumnRole::Namespace, ColumnType::String),
            column("Ready", ColumnRole::Value, ColumnType::String),
            column("Status", ColumnRole::Value, ColumnType::String),
            // The server prints it as text: "5 (3m ago)".
            column("Restarts", ColumnRole::Value, ColumnType::String),
            column("Age", ColumnRole::Age, ColumnType::Date),
            column("CPU", ColumnRole::CpuUsage, ColumnType::Number),
            column("Memory", ColumnRole::MemoryUsage, ColumnType::Number),
        ];
        let mut chars = chars.to_vec();
        if let Some(cluster) = cluster {
            let name = column("Cluster", ColumnRole::Value, ColumnType::String);
            columns.insert(0, name);
            chars.insert(0, cluster);
        }
        let drawn = columns
            .iter()
            .zip(chars)
            .enumerate()
            .map(|(i, (column, chars))| (i, column_width(column, chars)))
            .collect();
        (columns, drawn)
    }

    const MANY_NAMESPACES: ShedRules = ShedRules {
        ready_repeats_status: true,
        one_namespace: false,
    };

    /// A 1280 px window less the default cluster sidebar and navigation.
    const LIST_AT_1280: f32 = 1280. - 200. - 220.;

    fn fitted(
        cluster: Option<usize>,
        chars: [usize; 8],
        beside_detail: bool,
        room: f32,
        usage: UsageWidths,
    ) -> Vec<(String, f32)> {
        let (columns, mut drawn) = pods(cluster, chars);
        Fit {
            columns: &columns,
            cluster: cluster.map(|_| 0),
            room,
            beside_detail,
            rules: MANY_NAMESPACES,
            usage,
        }
        .apply(&mut drawn, |_| false);
        drawn
            .into_iter()
            .map(|(i, width)| (columns[i].name.to_string(), width))
            .collect()
    }

    fn total(drawn: &[(String, f32)]) -> f32 {
        drawn.iter().map(|(_, width)| width).sum()
    }

    fn width_of(drawn: &[(String, f32)], name: &str) -> f32 {
        let found = drawn.iter().find(|(column, _)| column == name);
        found.unwrap_or_else(|| panic!("no {name} in {drawn:?}")).1
    }

    // #1422: every default column shows at 1280 px, usage bars included.
    #[test]
    fn a_pods_list_shows_every_default_column_at_1280() {
        let bars = UsageWidths::for_tests([4, 5], true);
        let chars = [48, 18, 7, 16, 10, 6, 4 + 8, 5 + 8];
        let drawn = fitted(None, chars, false, LIST_AT_1280, bars);
        assert_eq!(drawn.len(), 8, "{drawn:?}");
        assert!(total(&drawn) <= LIST_AT_1280 - SCROLLBAR_TRACK, "{drawn:?}");
        // The columns differ by the longer Memory value alone: their bars are equally narrow.
        assert_eq!(
            width_of(&drawn, "CPU") + CHAR_WIDTH,
            width_of(&drawn, "Memory")
        );

        // Without bars the names keep more of their text.
        let none = UsageWidths::for_tests([4, 5], false);
        let chars = [48, 18, 7, 16, 10, 6, 5, 8];
        let plain = fitted(None, chars, false, LIST_AT_1280, none);
        assert!(total(&plain) <= LIST_AT_1280 - SCROLLBAR_TRACK, "{plain:?}");
        assert!(width_of(&plain, "Name") > width_of(&drawn, "Name"));
    }

    // #1422: a 48-character pod name pushes neither Status nor Restarts out of a set's list.
    #[test]
    fn a_set_list_keeps_status_and_restarts_in_view_at_1280() {
        let bars = UsageWidths::for_tests([4, 5], true);
        let chars = [48, 18, 7, 16, 10, 6, 4 + 8, 5 + 8];
        let drawn = fitted(Some(40), chars, false, LIST_AT_1280, bars);
        let through: f32 = drawn
            .iter()
            .take_while(|(name, _)| name != "Age")
            .map(|(_, width)| width)
            .sum();
        assert!(through <= LIST_AT_1280 - SCROLLBAR_TRACK, "{drawn:?}");
        assert_eq!(
            width_of(&drawn, "Status"),
            16. * CHAR_WIDTH + CELL_PADDING,
            "CrashLoopBackOff in full"
        );
        assert_eq!(
            width_of(&drawn, "Cluster"),
            CLUSTER_MIN_CHARS as f32 * CHAR_WIDTH + CELL_PADDING
        );
    }

    #[test]
    fn beside_a_detail_a_set_list_keeps_cluster_name_and_status() {
        let bars = UsageWidths::for_tests([4, 5], true);
        let chars = [48, 18, 7, 16, 10, 6, 4 + 8, 5 + 8];
        for room in [360., 400., 520.] {
            let drawn = fitted(Some(12), chars, true, room, bars);
            for name in ["Cluster", "Name", "Status"] {
                assert!(width_of(&drawn, name) > 60., "{name} at {room}: {drawn:?}");
            }
            assert!(total(&drawn) <= room - SCROLLBAR_TRACK + 0.01, "{drawn:?}");
        }
    }

    #[test]
    fn the_columns_through_the_name_are_pinned() {
        let (columns, drawn) = pods(Some(10), [16; 8]);
        assert_eq!(pinned(&drawn, &columns, Some(0)), 2);
        let (columns, drawn) = pods(None, [16; 8]);
        assert_eq!(pinned(&drawn, &columns, None), 1);
        // A table whose first column is another keeps nothing in place.
        assert_eq!(pinned(&drawn[1..], &columns, None), 0);
    }
}
