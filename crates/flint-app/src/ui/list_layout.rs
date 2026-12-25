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
    USAGE_GROUP_GAP, column_width, fit_beside_detail,
};

/// The least the Cluster column of a set's list keeps, in characters, its colour tag included,
/// where its names stay different that short.
const CLUSTER_MIN_CHARS: usize = 14;

/// How narrow a usage bar gets before the names beside it are cut.
pub(super) const USAGE_BAR_MIN_WIDTH: f32 = 20.;

/// The room a colour tag and its gap take before a cluster's name, in characters.
pub(super) const TAG_CHARS: usize = 2;

/// The Cluster column of a set's list. Like the name, it is never left out.
#[derive(Debug, Clone, Copy)]
pub(super) struct ClusterColumn {
    /// Its index in the list's columns.
    pub at: usize,
    /// The least width at which its names, shortened, stay different ([`cluster_min`]).
    pub min: f32,
}

/// What a list's columns have to fit.
pub(super) struct Fit<'a> {
    pub columns: &'a [Column],
    pub cluster: Option<ClusterColumn>,
    /// The pane's width.
    pub room: f32,
    /// A row's detail is open beside the list, which then never scrolls sideways.
    pub beside_detail: bool,
    pub rules: ShedRules,
    pub usage: UsageWidths,
    /// The most a row's markers take beside its name, in characters: the name keeps its own
    /// least width.
    pub marker_chars: usize,
}

/// The room markers of `chars` characters take in a name cell.
fn markers_width(chars: usize) -> f32 {
    chars as f32 * CHAR_WIDTH
}

/// The Name column's drawn width at `chars` measured characters, the `marked` ones of its markers
/// included: the cap is on the name.
pub(super) fn name_width(column: &Column, chars: usize, marked: usize) -> f32 {
    column_width(column, chars.saturating_sub(marked)) + markers_width(marked)
}

fn width(chars: usize) -> f32 {
    chars as f32 * CHAR_WIDTH + CELL_PADDING
}

impl Fit<'_> {
    /// Fits `drawn`, the columns at their measured widths. `sorted` holds for the column the
    /// rows are sorted by, which stays.
    pub(super) fn apply(&self, drawn: &mut Vec<(usize, f32)>, sorted: impl Fn(usize) -> bool) {
        let columns = self.columns;
        let name_min = width(list_model::NAME_MIN_CHARS) + markers_width(self.marker_chars);
        let namespace_min = width(SQUEEZED_NAMESPACE_CHARS);
        let room = self.room - SCROLLBAR_TRACK;
        let cluster = self.cluster.map(|cluster| cluster.at);
        let stays = |i: usize| cluster == Some(i) || sorted(i);

        // What is left out is judged with the Cluster column at its least, as with the name.
        let natural = self.set_cluster(drawn, |width, min| width.min(min));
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
            fit_beside_detail(drawn, columns, room, mins, cluster, stays);
            let spare = (room - total(drawn)).max(0.);
            self.set_cluster(drawn, |width, _| natural.min(width + spare).max(width));
            return;
        }
        self.set_cluster(drawn, |_, _| natural);
        let gives = [
            self.cluster.map_or_else(Give::none, |cluster| Give {
                columns: vec![cluster.at],
                by: (natural - cluster.min).max(0.),
            }),
            self.narrows_to(drawn, ColumnRole::Namespace, namespace_min),
            // Namespaces repeat down the list and a bar is a hint beside its number, so both
            // give way before the names that tell rows apart.
            self.of_usage(drawn, |role| self.usage.has_bars(role), BAR_GIVE),
            self.of_usage(
                drawn,
                |role| role == ColumnRole::MemoryUsage,
                USAGE_GROUP_GAP,
            ),
            self.narrows_to(drawn, ColumnRole::Name, name_min),
        ];
        squeeze_identity(drawn, columns, room, &gives);
        if total(drawn) > room {
            self.leave_room_beside_pins(drawn, name_min);
        }
    }

    /// Sets the Cluster column's width from its width and its least one. Returns what it was.
    fn set_cluster(&self, drawn: &mut [(usize, f32)], set: impl Fn(f32, f32) -> f32) -> f32 {
        let Some(cluster) = self.cluster else {
            return 0.;
        };
        drawn
            .iter_mut()
            .find(|(i, _)| *i == cluster.at)
            .map_or(0., |(_, width)| {
                let before = *width;
                *width = set(before, cluster.min);
                before
            })
    }

    fn narrows_to(&self, drawn: &[(usize, f32)], role: ColumnRole, min: f32) -> Give {
        drawn
            .iter()
            .find(|&&(i, _)| self.columns[i].role == role)
            .map_or_else(Give::none, |&(i, width)| Give {
                columns: vec![i],
                by: (width - min).max(0.),
            })
    }

    fn of_usage(&self, drawn: &[(usize, f32)], of: impl Fn(ColumnRole) -> bool, by: f32) -> Give {
        let columns = drawn.iter().map(|&(i, _)| i).filter(|&i| {
            let role = self.columns[i].role;
            list_usage::is_usage(role) && of(role)
        });
        Give {
            columns: columns.collect(),
            by,
        }
    }

    /// In a table that scrolls sideways, narrows the Cluster and then the Name column so that
    /// the widest other column fits beside them, if their least widths allow it. Failing that,
    /// the Name alone ([`pins`]).
    fn leave_room_beside_pins(&self, drawn: &mut [(usize, f32)], name_min: f32) {
        let limit = pin_limit(drawn, self.columns, self.at(), self.room);
        let name = |i: usize| self.columns[i].role == ColumnRole::Name;
        let Some(name_width) = drawn.iter().find(|&&(i, _)| name(i)).map(|&(_, w)| w) else {
            return;
        };
        let cluster_min = self.cluster.map_or(0., |cluster| cluster.min);
        let cluster_width = self
            .at()
            .and_then(|at| drawn.iter().find(|&&(i, _)| i == at))
            .map_or(0., |&(_, width)| width);
        let least = |width: f32, min: f32| width.min(min);
        let both = least(cluster_width, cluster_min) + least(name_width, name_min) <= limit;
        let (cluster, name_room) = if both {
            let cluster = (limit - name_width)
                .min(cluster_width)
                .max(least(cluster_width, cluster_min));
            (cluster, limit - cluster)
        } else if least(name_width, name_min) <= limit {
            (cluster_width, limit)
        } else {
            return;
        };
        self.set_cluster(drawn, |_, _| cluster);
        if let Some((_, width)) = drawn.iter_mut().find(|(i, _)| name(*i)) {
            *width = width.min(name_room);
        }
    }

    fn at(&self) -> Option<usize> {
        self.cluster.map(|cluster| cluster.at)
    }
}

/// What the bar of a usage column gives up at its narrowest.
const BAR_GIVE: f32 =
    list_usage::BAR_CHARS as f32 * CHAR_WIDTH - USAGE_BAR_GAP - USAGE_BAR_MIN_WIDTH;

fn total(drawn: &[(usize, f32)]) -> f32 {
    drawn.iter().map(|(_, width)| width).sum()
}

/// The columns kept in view in a table scrolled sideways.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Pins {
    /// How many columns before them scroll away first.
    pub before: usize,
    pub kept: usize,
    /// The width of the columns before them.
    pub offset: f32,
}

fn is_identity(columns: &[Column], cluster: Option<usize>, i: usize) -> bool {
    columns[i].role == ColumnRole::Name || cluster == Some(i)
}

/// The most the kept columns may take of a pane `room` wide, so that the widest other column can
/// be scrolled into view whole.
fn pin_limit(drawn: &[(usize, f32)], columns: &[Column], cluster: Option<usize>, room: f32) -> f32 {
    let widest = drawn
        .iter()
        .filter(|&&(i, _)| !is_identity(columns, cluster, i))
        .map(|&(_, width)| width)
        .fold(0., f32::max);
    room - SCROLLBAR_TRACK - widest
}

/// Which of the `drawn` columns stay in view while the rest scroll sideways: the first ones up
/// to the name, and the cluster before it in a set's list. In a pane where these leave no room
/// for the widest other column only the name stays, and where it alone does not, none does.
pub(super) fn pins(
    drawn: &[(usize, f32)],
    columns: &[Column],
    cluster: Option<usize>,
    room: Option<f32>,
) -> Pins {
    let first = drawn
        .iter()
        .take_while(|&&(i, _)| is_identity(columns, cluster, i))
        .count();
    let all = Pins {
        before: 0,
        kept: first,
        offset: 0.,
    };
    let Some(room) = room else {
        return all;
    };
    // Half a point, so that widths narrowed to just fit do.
    let limit = pin_limit(drawn, columns, cluster, room) + 0.5;
    if total(&drawn[..first]) <= limit {
        return all;
    }
    match first.checked_sub(1) {
        Some(before) if columns[drawn[before].0].role == ColumnRole::Name => {
            if drawn[before].1 > limit {
                return Pins::default();
            }
            Pins {
                before,
                kept: 1,
                offset: total(&drawn[..before]),
            }
        }
        _ => Pins::default(),
    }
}

/// How many characters' room `c` takes: two for the wide glyphs of East Asian scripts and for
/// emoji, one for the rest.
fn glyph_cells(c: char) -> usize {
    let wide = matches!(
        u32::from(c),
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    );
    if wide { 2 } else { 1 }
}

/// The room `text` takes, in characters ([`glyph_cells`]).
pub(in crate::ui) fn text_cells(text: &str) -> usize {
    text.chars().map(glyph_cells).sum()
}

fn cells_of(text: &[char]) -> usize {
    text.iter().copied().map(glyph_cells).sum()
}

/// How many of `glyphs`, from the first on, fit in the room of `cells` characters.
fn fitting<'a>(glyphs: impl Iterator<Item = &'a char>, cells: usize) -> usize {
    let mut taken = 0;
    glyphs
        .take_while(|&&c| {
            taken += glyph_cells(c);
            taken <= cells
        })
        .count()
}

/// `names`, each cut to the room of `chars` characters, such that different names stay
/// different. Names that all fit are not cut. `None` when no cut keeps them apart. The cut leaves
/// the part where they differ.
pub(super) fn distinct_names(names: &[&str], chars: usize) -> Option<Vec<String>> {
    if names.iter().all(|name| text_cells(name) <= chars) {
        return Some(names.iter().map(|name| (*name).to_owned()).collect());
    }
    let names: Vec<Vec<char>> = names.iter().map(|name| name.chars().collect()).collect();
    let shared = |ends: &dyn Fn(&[char], usize) -> Option<char>, most: usize| {
        (0..most)
            .take_while(|&at| {
                let first = ends(&names[0], at);
                names.iter().all(|name| ends(name, at) == first)
            })
            .count()
    };
    let shortest = names.iter().map(Vec::len).min()?;
    let start = shared(&|name, at| name.get(at).copied(), shortest);
    let end = shared(
        &|name, at| name.len().checked_sub(at + 1).map(|i| name[i]),
        shortest - start,
    );
    let keep = chars.checked_sub(1).filter(|keep| *keep >= 2)?;
    // Both ends of a text, in the room of `head` and `tail` characters.
    let ends = |text: &[char], head: usize, tail: usize| -> String {
        let head = fitting(text.iter(), head);
        let tail = fitting(text[head..].iter().rev(), tail);
        let (head, tail) = (&text[..head], &text[text.len() - tail..]);
        head.iter().chain(['…'].iter()).chain(tail).collect()
    };
    let whole = |name: &[char]| cells_of(name) <= chars;
    let apart = |cut: &dyn Fn(&[char]) -> String| {
        let cut: Vec<String> = names
            .iter()
            .map(|name| {
                if whole(name) {
                    name.iter().collect()
                } else {
                    cut(name)
                }
            })
            .collect();
        let clash =
            (0..cut.len()).any(|a| (0..a).any(|b| cut[a] == cut[b] && names[a] != names[b]));
        (!clash).then_some(cut)
    };
    // Both ends, as names are cut elsewhere, when that is enough. Else what lies between the
    // start and the end they share, from its first character on.
    let differing = |name: &[char]| -> String {
        let core = &name[start..name.len() - end];
        let lead = usize::from(start > 0);
        let trail = usize::from(end > 0);
        let room = chars - lead - trail;
        let core: String = if cells_of(core) > room {
            let head = (room - 1) / 2;
            ends(core, head, room - 1 - head)
        } else {
            // Some of what follows, while there is room.
            let more = start + fitting(name[start..].iter(), room);
            let shown: String = name[start..more].iter().collect();
            if more == name.len() {
                return "…".repeat(lead) + &shown;
            }
            shown
        };
        "…".repeat(lead) + &core + &"…".repeat(trail)
    };
    let (head, tail) = (keep / 2, keep - keep / 2);
    let shows_difference = names.iter().all(|name| {
        whole(name)
            || fitting(name.iter(), head) >= name.len() - end
            || fitting(name.iter().rev(), tail) >= name.len() - start
    });
    let middle = || apart(&|name| ends(name, head, tail));
    shows_difference
        .then(middle)
        .flatten()
        .or_else(|| (chars >= 6).then(|| apart(&differing)).flatten())
        .or_else(|| {
            (1..keep)
                .rev()
                .find_map(|head| apart(&|name| ends(name, head, keep - head)))
        })
}

/// The Cluster column's least width for `names`: [`CLUSTER_MIN_CHARS`], or as much more as they
/// need to stay different when cut. `tagged` when some has a colour tag before it.
pub(super) fn cluster_min(names: &[&str], tagged: bool) -> f32 {
    let tag = if tagged { TAG_CHARS } else { 0 };
    let longest = names.iter().map(|name| text_cells(name)).max();
    let longest = longest.unwrap_or(0);
    let chars = (CLUSTER_MIN_CHARS - tag..longest)
        .find(|&chars| distinct_names(names, chars).is_some())
        .unwrap_or(longest);
    width(chars + tag)
}

/// What the Cluster cells of `names` say in a column `drawn` wide. Where no cut can keep them
/// apart, those that do not fit are numbered, so two clusters never read the same.
pub(super) fn cluster_labels(names: &[&str], tagged: bool, drawn: f32) -> Vec<String> {
    let tag = if tagged { TAG_CHARS } else { 0 };
    // A hair more, as a width narrowed to `n` characters may come out just under it.
    let chars = ((drawn - CELL_PADDING) / CHAR_WIDTH + 0.01).max(0.) as usize;
    let chars = chars.saturating_sub(tag);
    distinct_names(names, chars).unwrap_or_else(|| {
        let numbered = names.iter().enumerate();
        numbered
            .map(|(i, name)| {
                if text_cells(name) <= chars {
                    (*name).to_owned()
                } else {
                    format!("{}·{name}", i + 1)
                }
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use flint_core::ColumnType;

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
            cluster: cluster.map(|_| ClusterColumn {
                at: 0,
                min: width(CLUSTER_MIN_CHARS),
            }),
            room,
            beside_detail,
            rules: MANY_NAMESPACES,
            usage,
            marker_chars: 0,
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

    // Two markers take 85 points: they come on top of what the name keeps.
    #[test]
    fn markers_do_not_eat_into_the_name() {
        const MARKED: usize = 2 * list_model::MARKER_CHARS;
        let (columns, mut drawn) = pods(None, [48, 18, 7, 16, 10, 6, 5, 8]);
        drawn[0].1 = name_width(&columns[0], 48, MARKED);
        assert_eq!(drawn[0].1, width(36) + markers_width(MARKED));
        Fit {
            columns: &columns,
            cluster: None,
            room: 700.,
            beside_detail: false,
            rules: MANY_NAMESPACES,
            usage: UsageWidths::for_tests([4, 5], false),
            marker_chars: MARKED,
        }
        .apply(&mut drawn, |_| false);
        assert!(drawn[0].1 - markers_width(MARKED) >= width(list_model::NAME_MIN_CHARS));
    }

    #[test]
    fn the_columns_through_the_name_are_pinned() {
        let (columns, drawn) = pods(Some(10), [16; 8]);
        let kept = |drawn: &[(usize, f32)], cluster, room| {
            let pins = pins(drawn, &columns, cluster, Some(room));
            (pins.before, pins.kept)
        };
        assert_eq!(kept(&drawn, Some(0), 860.), (0, 2));
        // The widest other column, 152 points, no longer fits beside both: the name stays.
        assert_eq!(kept(&drawn, Some(0), 400.), (1, 1));
        // Nor beside the name alone.
        assert_eq!(kept(&drawn, Some(0), 300.), (0, 0));
        let (columns, drawn) = pods(None, [16; 8]);
        assert_eq!(pins(&drawn, &columns, None, Some(860.)).kept, 1);
        // A table whose first column is another keeps nothing in place.
        assert_eq!(pins(&drawn[1..], &columns, None, Some(860.)).kept, 0);
    }

    // A scrolled table leaves room beside its pinned columns for any other, whole.
    #[test]
    fn pinned_columns_leave_room_for_the_widest_other() {
        let bars = UsageWidths::for_tests([4, 5], true);
        let chars = [48, 18, 7, 16, 10, 6, 4 + 8, 5 + 8];
        for (cluster, room) in [
            (None, 360.),
            (Some(40), 480.),
            (Some(12), 460.),
            (None, 245.),
        ] {
            let (columns, mut drawn) = pods(cluster, chars);
            let at = cluster.map(|_| 0);
            Fit {
                columns: &columns,
                cluster: at.map(|at| ClusterColumn {
                    at,
                    min: width(CLUSTER_MIN_CHARS),
                }),
                room,
                beside_detail: false,
                rules: MANY_NAMESPACES,
                usage: bars,
                marker_chars: 0,
            }
            .apply(&mut drawn, |_| false);
            let pins = pins(&drawn, &columns, at, Some(room));
            let kept = total_of(&drawn[pins.before..pins.before + pins.kept]);
            for &(i, width) in &drawn[pins.before + pins.kept..] {
                if is_identity(&columns, at, i) {
                    continue;
                }
                let name = &columns[i].name;
                assert!(
                    kept + width <= room - SCROLLBAR_TRACK + 0.51,
                    "{name} is covered at {room}: {kept} kept"
                );
            }
            if room > 300. {
                assert!(pins.kept > 0, "at {room}");
            }
        }
    }

    fn total_of(drawn: &[(usize, f32)]) -> f32 {
        super::total(drawn)
    }

    // The Cluster column narrows only for a column that then comes into view.
    #[test]
    fn the_cluster_column_keeps_its_width_when_narrowing_gains_nothing() {
        let none = UsageWidths::for_tests([4, 5], false);
        let chars = [16, 11, 7, 16, 10, 6, 5, 8];
        let natural = width(20);
        // Through Status everything fits with room to spare, and Restarts cannot.
        let (_, drawn) = pods(Some(20), chars);
        let through: f32 = drawn[..5].iter().map(|(_, width)| width).sum();
        let fitted = fitted(
            Some(20),
            chars,
            false,
            through + SCROLLBAR_TRACK + 10.,
            none,
        );
        assert_eq!(width_of(&fitted, "Cluster"), natural);
    }

    #[test]
    fn cut_cluster_names_stay_different() {
        let all: &[&[&str]] = &[
            &["platform-prod-us-east", "platform-test-us-east"],
            &[
                "production-europe-west-blue",
                "production-europe-west-green",
            ],
            &["eu-prod-payments-main", "us-prod-payments-main"],
            &[
                "prod",
                "prod-platform-payments-2",
                "prod-platform-payments-3",
            ],
            &[
                "team-a-prod-frontend-east",
                "team-a-prod-frontend-west",
                "team-a-test-frontend-east",
            ],
            &[
                "平台生产环境集群美国东部区域",
                "平台测试环境集群美国东部区域",
            ],
            &[
                "東京リージョン本番クラスター一号",
                "東京リージョン本番クラスター二号",
            ],
        ];
        for names in all {
            for tagged in [false, true] {
                let min = cluster_min(names, tagged);
                for extra in 0..8 {
                    let drawn = min + extra as f32 * CHAR_WIDTH;
                    let labels = cluster_labels(names, tagged, drawn);
                    let tag = if tagged { TAG_CHARS } else { 0 };
                    let room = (drawn - CELL_PADDING) / CHAR_WIDTH - tag as f32 + 0.01;
                    for (i, label) in labels.iter().enumerate() {
                        assert!(text_cells(label) as f32 <= room, "{label} in {room}");
                        assert!(!labels[..i].contains(label), "{labels:?}");
                    }
                }
            }
        }
        let labels = cluster_labels(all[0], false, width(CLUSTER_MIN_CHARS));
        assert!(labels[0].contains("prod") && labels[1].contains("test"));
        // Too narrow for any cut: numbered, never alike.
        let labels = cluster_labels(all[0], false, width(2));
        assert_ne!(labels[0].chars().next(), labels[1].chars().next());
    }

    // A wide glyph takes two characters' room. Counted as one, a name would be drawn twice as wide
    // as its cell, with the part that differs outside it.
    #[test]
    fn wide_cluster_names_are_cut_to_the_room_they_take() {
        // Counted here on its own: every glyph of these names is wide, and the cut's mark is not.
        let drawn = |label: &str| -> usize {
            let marks = label.matches('…').count();
            2 * (label.chars().count() - marks) + marks
        };
        let names = [
            "平台生产环境集群美国东部区域",
            "平台测试环境集群美国东部区域",
        ];
        assert_eq!(cluster_min(&names, false), width(CLUSTER_MIN_CHARS));
        let labels = cluster_labels(&names, false, width(CLUSTER_MIN_CHARS));
        for (label, differs) in labels.iter().zip(["生产", "测试"]) {
            assert!(drawn(label) <= CLUSTER_MIN_CHARS, "{label} is too wide");
            assert!(label.contains(differs), "{label}");
        }
        // As wide as they are, they show whole.
        let labels = cluster_labels(&names, false, width(28));
        assert_eq!(labels, names);
    }

    // The column of short names is as narrow as they are: they fit, so nothing cuts them.
    #[test]
    fn short_cluster_names_are_shown_whole() {
        for names in [&["eu", "us"][..], &["a", "b"], &["a", "eu", "东"]] {
            for tagged in [false, true] {
                let labels = cluster_labels(names, tagged, cluster_min(names, tagged));
                assert_eq!(labels, names);
            }
        }
        // Beside one that fits nowhere, a name that fits is not numbered.
        let labels = cluster_labels(&["eu", "platform-prod"], false, width(2));
        assert_eq!(labels[0], "eu");
        assert_ne!(labels[1].chars().next(), Some('e'));
    }
}
