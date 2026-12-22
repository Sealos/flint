//! The resource list's view-model logic, kept free of GPUI so it can be unit tested: which
//! columns show, how a sort survives column changes, how wide each column is, and which cells
//! are colored as a status.

use std::sync::Arc;

use flint_core::redact::{is_masked_column, is_secret_list};
use flint_core::replicas::ReplicaFacts;
use flint_core::settings::SavedColumnWidths;
use flint_core::{Cell, Column, ColumnRole, ColumnType, KindSnapshot, NamespaceLimit, Row, SortBy};

/// The user's sort choice, by column key ([`Column::key`]), as `state.toml` keeps it per cluster
/// and kind. Columns can change between snapshots (an edited CRD's printer columns), so the
/// index is looked up again for every snapshot.
pub type SortSpec = flint_core::settings::ListSort;

pub const OLD_REVISION_KIND: &str = "replicasets.apps";

/// Positions of the replica counts in a ReplicaSet server Table.
#[derive(Debug, Clone, Copy)]
pub struct OldRevisionColumns {
    desired: usize,
    current: usize,
}

impl OldRevisionColumns {
    pub fn for_list(kind: &str, columns: &[Column]) -> Option<Self> {
        if kind != OLD_REVISION_KIND {
            return None;
        }
        Some(Self {
            desired: columns.iter().position(|c| &*c.name == "Desired")?,
            current: columns.iter().position(|c| &*c.name == "Current")?,
        })
    }

    pub fn is_old(self, row: &Row) -> bool {
        row.controller_owner
            .as_ref()
            .is_some_and(|owner| &*owner.kind == "Deployment" && &*owner.group == "apps")
            && matches!(row.cells.get(self.desired), Some(Cell::Int(0)))
            && matches!(row.cells.get(self.current), Some(Cell::Int(0)))
    }

    /// Applies the revision preference to the rows already matched by the list's filters.
    pub fn filter(
        self,
        snapshot: &KindSnapshot,
        rows: Arc<[u32]>,
        namespaces: &[String],
        show: bool,
        searching: bool,
        reveal: Option<u32>,
    ) -> (Arc<[u32]>, OldRevisions) {
        let total = snapshot.rows.iter().filter(|row| self.is_old(row)).count();
        let in_scope = if namespaces.is_empty() || !snapshot.namespaced {
            total
        } else {
            snapshot
                .in_namespaces(namespaces)
                .filter(|row| self.is_old(row))
                .count()
        };
        let is_old = |index: u32| self.is_old(&snapshot.rows[index as usize]);
        let rows = if !show && !searching && in_scope > 0 {
            rows.iter()
                .copied()
                .filter(|&i| reveal == Some(i) || !is_old(i))
                .collect()
        } else {
            rows
        };
        let revealed = if show {
            0
        } else if searching {
            rows.iter().filter(|&&i| is_old(i)).count()
        } else {
            usize::from(reveal.is_some_and(|i| rows.contains(&i)))
        };
        (
            rows,
            OldRevisions {
                in_scope,
                hidden_in_scope: if show { 0 } else { in_scope - revealed },
                hidden_total: if show { 0 } else { total - revealed },
                dimmed: (!show).then_some(self),
            },
        )
    }
}

/// Old revisions in the drawn snapshot, with search matches counted among the visible rows.
#[derive(Default)]
pub struct OldRevisions {
    pub in_scope: usize,
    pub hidden_in_scope: usize,
    pub hidden_total: usize,
    dimmed: Option<OldRevisionColumns>,
}

impl OldRevisions {
    pub fn dims(&self, row: &Row) -> bool {
        self.dimmed.is_some_and(|columns| columns.is_old(row))
    }

    pub fn hidden_text(&self) -> Option<String> {
        old_revisions_text(self.hidden_in_scope)
    }
}

/// "3 old revisions hidden", or `None` with none hidden.
pub fn old_revisions_text(hidden: usize) -> Option<String> {
    match hidden {
        0 => None,
        1 => Some("1 old revision hidden".to_owned()),
        n => Some(format!("{n} old revisions hidden")),
    }
}

/// Indexes of the columns to show: every default column, plus the `-o wide` ones (priority 1
/// and up) when `show_wide` is set.
pub fn visible_columns(columns: &[Column], show_wide: bool) -> Vec<usize> {
    columns
        .iter()
        .enumerate()
        .filter(|(_, c)| show_wide || c.priority == 0)
        .map(|(i, _)| i)
        .collect()
}

/// [`visible_columns`] less a NodePool column when no row has a NodePool (`node_pools`): on a
/// cluster without Karpenter it would be empty on every row.
pub fn drawn_columns(columns: &[Column], show_wide: bool, node_pools: bool) -> Vec<usize> {
    let mut drawn = visible_columns(columns, show_wide);
    if !node_pools {
        drawn.retain(|&i| columns[i].role != ColumnRole::NodePool);
    }
    drawn
}

/// Whether some row of `columns` fills its NodePool column, so [`drawn_columns`] draws it.
/// Only node lists have one, so other lists read no row.
pub fn fills_node_pools<'a>(
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a flint_core::Row>,
) -> bool {
    let Some(at) = columns.iter().position(|c| c.role == ColumnRole::NodePool) else {
        return false;
    };
    rows.into_iter()
        .any(|row| !matches!(row.cells.get(at), None | Some(Cell::Null)))
}

/// Whether the kind has any `-o wide` columns, so the toggle is worth showing.
pub fn has_wide_columns(columns: &[Column]) -> bool {
    columns.iter().any(|c| c.priority > 0)
}

pub fn ready_column(columns: &[Column]) -> Option<usize> {
    columns.iter().position(|c| c.role == ColumnRole::Ready)
}

pub fn ready_facts(row: &Row, column: usize) -> Option<&ReplicaFacts> {
    match row.cells.get(column)? {
        Cell::Replicas(facts) => Some(facts),
        _ => None,
    }
}

/// The index in `columns` of the column `spec` sorts by, looked up by key among the columns
/// drawn (`drawn`, indexes into `columns`): a remembered sort on a column that is not drawn (a
/// wide column with Wide off, or one a narrow pane leaves out) is suspended until it shows
/// again, rather than sorting by a column nobody sees.
pub fn sort_column(columns: &[Column], spec: Option<&SortSpec>, drawn: &[usize]) -> Option<usize> {
    let spec = spec?;
    let drawn_as = |key: &str| drawn.iter().copied().find(|&i| columns[i].key() == key);
    // a sort saved on the server's Ready, while only Flint's Ready is drawn, follows Flint's
    drawn_as(&spec.column).or_else(|| {
        (spec.column == "server:Ready")
            .then(|| {
                drawn
                    .iter()
                    .copied()
                    .find(|&i| columns[i].role == ColumnRole::Ready)
            })
            .flatten()
    })
}

/// The indexes in `new` of the columns `drawn` (indexes into `old`): the same indexes when the
/// definitions did not change, else each drawn column's match by key, the k-th column with a
/// key matching the k-th one in `old`, so one drawn column never stands for several (two
/// columns can share a header, and so a key, one of them wide and hidden).
pub fn map_drawn(old: &[Column], drawn: &[usize], new: &[Column]) -> Vec<usize> {
    if old == new {
        return drawn.to_vec();
    }
    drawn
        .iter()
        .filter_map(|&col| {
            let key = old[col].key();
            let rank = old[..col].iter().filter(|c| c.key() == key).count();
            new.iter()
                .enumerate()
                .filter(|(_, c)| c.key() == key)
                .nth(rank)
                .map(|(i, _)| i)
        })
        .collect()
}

/// The sort for `compute_view`: `spec`'s column looked up by key among the `drawn` columns.
/// `None` when nothing is sorted, or the column no longer exists (a remembered sort on a CRD
/// column since removed) or is not drawn, which keeps the snapshot order: namespace, then name.
pub fn resolve_sort(
    columns: &[Column],
    spec: Option<&SortSpec>,
    drawn: &[usize],
) -> Option<SortBy> {
    let column = sort_column(columns, spec, drawn)?;
    let spec = spec?;
    Some(SortBy {
        column,
        descending: descending_for_cells(&columns[column], spec.descending),
    })
}

fn next_sort_direction(current: Option<bool>, numeric: bool) -> Option<bool> {
    match current {
        None => Some(numeric),
        Some(descending) if descending == numeric => Some(!descending),
        Some(_) => None,
    }
}

/// The sort after clicking the header: numeric columns start descending and others ascending.
/// The next click reverses the direction, and the third restores the default order.
pub fn next_sort(current: Option<&SortSpec>, clicked: &str, numeric: bool) -> Option<SortSpec> {
    let current = current
        .filter(|s| s.column == clicked)
        .map(|s| s.descending);
    next_sort_direction(current, numeric).map(|descending| SortSpec {
        column: clicked.to_owned(),
        descending,
    })
}

/// Numbers, ages and times: drawn right-aligned with tabular figures.
pub fn is_numeric(column: &Column) -> bool {
    column.role == ColumnRole::Age
        || matches!(
            column.ty,
            ColumnType::Integer | ColumnType::Number | ColumnType::Date
        )
}

/// The core compares dates by elapsed time, so newest-first uses its ascending order.
pub fn descending_for_cells(column: &Column, descending: bool) -> bool {
    descending ^ (column.role == ColumnRole::Age || column.ty == ColumnType::Date)
}

/// Width limits in characters. The name column is as wide as its longest name, at least
/// `NAME_MIN_CHARS` and at most `MAX_CHARS` while other columns need the room; spare width goes
/// to the name column first ([`widen_name`]), so long names show in full when the list is wide.
/// What is left goes to a filler after the last column, so the other columns stay next to the
/// names.
const MIN_CHARS: usize = 4;
const MAX_CHARS: usize = 48;
pub const NAME_MIN_CHARS: usize = 16;
/// The longest object name Kubernetes allows (a DNS subdomain), so the name column can grow
/// into spare width as far as any name needs.
const NAME_MAX_CHARS: usize = 253;
const AGE_CHARS: usize = 6;
/// What a row's marker takes from its name cell at least, in characters ([`word_chars`]).
pub const MARKER_CHARS: usize = 5;
/// Rows sampled per column when measuring. Enough to see the widths that matter without
/// walking 10,000 rows on every update.
const SAMPLE_ROWS: usize = 2_000;

/// Each column's width in characters: the longest of its header and the cells of the sampled
/// `rows` (indexes into `snapshot.rows`: [`rows_to_measure`], so a namespace filter leaves out
/// the widths of rows it hides and a text filter moves nothing), within limits. The name column
/// is measured up to the longest name. A Secret's masked column is as wide as the mask, whatever
/// its value. Runs on a background thread; it is the only per-row work outside `compute_view`.
pub fn measure_columns(snapshot: &KindSnapshot, rows: &[u32], now: i64) -> Vec<usize> {
    let step = (rows.len() / SAMPLE_ROWS).max(1);
    // Sampled in snapshot order, not display order: a sort must not change which rows are
    // measured, or it could widen a column, push it out of a narrow pane and so suspend itself.
    let stable;
    let rows = if step > 1 {
        let mut sorted = rows.to_vec();
        sorted.sort_unstable();
        stable = sorted;
        &stable[..]
    } else {
        rows
    };
    let secret = is_secret_list(snapshot.kind.as_str());
    snapshot
        .columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let cells = if is_masked_column(secret, &snapshot.columns, i) {
                super::object::MASK.chars().count()
            } else {
                rows.iter()
                    .step_by(step)
                    .map(|&row| {
                        let row = &snapshot.rows[row as usize];
                        let extra = if column.role == ColumnRole::Name {
                            marker_chars(row, secret)
                        } else if column.role == ColumnRole::Ready {
                            // Leave room for the health dot and the gap beside it on the cell,
                            // without widening a short column past its header.
                            2
                        } else {
                            0
                        };
                        row.cell_text(i, now).chars().count() + extra
                    })
                    .max()
                    .unwrap_or(0)
            };
            // The header also holds the sort arrow.
            let header = column.name.chars().count() + 2;
            let max = if column.role == ColumnRole::Name {
                NAME_MAX_CHARS
            } else {
                MAX_CHARS
            };
            cells.max(header).clamp(MIN_CHARS, max)
        })
        .collect()
}

/// The widths [`measure_columns`] gave for one snapshot and namespace selection. A text filter
/// moves neither, so a filter edit reuses them instead of measuring again.
#[derive(Clone, Debug)]
pub struct MeasuredWidths {
    version: u64,
    namespaces: Vec<String>,
    widths: Vec<usize>,
}

/// The measured widths of `snapshot` in `namespaces`: `prior` when it was measured for the same
/// snapshot version and selection and no restart was asked for, else whatever `measure` returns.
/// The second value is what to keep for the next call.
pub fn measured_widths(
    prior: Option<&MeasuredWidths>,
    snapshot: &KindSnapshot,
    namespaces: &[String],
    restart: bool,
    measure: impl FnOnce() -> Vec<usize>,
) -> (Vec<usize>, MeasuredWidths) {
    if let Some(prior) = prior
        && !restart
        && prior.version == snapshot.version
        && prior.namespaces == namespaces
    {
        return (prior.widths.clone(), prior.clone());
    }
    let widths = measure();
    let kept = MeasuredWidths {
        version: snapshot.version,
        namespaces: namespaces.to_vec(),
        widths: widths.clone(),
    };
    (widths, kept)
}

/// What the markers `row` draws take from its name cell, in characters: a GitOps manager's
/// (`list_managed.rs`) and a hold's ([`super::held::marker`]). A Secret list draws none.
pub fn marker_chars(row: &flint_core::Row, secret_list: bool) -> usize {
    if secret_list {
        return 0;
    }
    let managed = if row.managed_by().is_some() {
        MARKER_CHARS
    } else {
        0
    };
    managed + super::held::marker_text(row).map_or(0, word_chars)
}

/// What a marker reading `word` takes, in characters: a short word's is [`MARKER_CHARS`].
pub fn word_chars(word: &str) -> usize {
    word.len().max(MARKER_CHARS)
}

/// The width left for the text of `row`'s cell in `column`, `width` wide, beside any marker.
pub fn text_width(column: &Column, row: &flint_core::Row, secret_list: bool, width: f32) -> f32 {
    if column.role == ColumnRole::Name {
        width - marker_chars(row, secret_list) as f32 * CHAR_WIDTH
    } else {
        width
    }
}

/// The rows that set the column widths, in snapshot order: those in `namespaces` (all of them
/// when the filter is empty or the kind is cluster-scoped), whatever the text filter hides.
pub fn rows_to_measure(snapshot: &KindSnapshot, namespaces: &[String]) -> Vec<u32> {
    if namespaces.is_empty() || !snapshot.namespaced {
        return (0..snapshot.rows.len() as u32).collect();
    }
    let mut ranges: Vec<_> = namespaces
        .iter()
        .map(|namespace| snapshot.namespace_range(namespace))
        .collect();
    ranges.sort_by_key(|range| range.start);
    ranges.dedup();
    ranges.into_iter().flatten().map(|row| row as u32).collect()
}

/// How many rows of `snapshot` are in `namespaces` (all of them when the filter is empty or the
/// kind is cluster-scoped): what the list counts against.
pub fn rows_in_namespaces(snapshot: &KindSnapshot, namespaces: &[String]) -> usize {
    if namespaces.is_empty() || !snapshot.namespaced {
        snapshot.rows.len()
    } else {
        snapshot.in_namespaces(namespaces).count()
    }
}

/// The most of one namespace's name the missing-namespace message quotes.
const MISSING_NAMESPACE_CHARS: usize = 40;

/// The selection as the missing-namespace message names it: at most two names, each bounded and
/// on one line, then how many more.
pub fn missing_namespaces_text(namespaces: &[String]) -> String {
    let shown = |name: &String| {
        flint_core::display::middle_truncate(
            &flint_core::display::single_line(name),
            MISSING_NAMESPACE_CHARS,
        )
    };
    match namespaces {
        [one] => format!("namespace {}", shown(one)),
        [one, two] => format!("namespaces {}, {}", shown(one), shown(two)),
        [one, two, rest @ ..] => format!(
            "namespaces {}, {} and {} more",
            shown(one),
            shown(two),
            rest.len()
        ),
        [] => "the selected namespaces".to_owned(),
    }
}

/// The toolbar's row count and its tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowCount {
    /// "7", or "2 of 7" while filtering.
    pub text: String,
    /// Each count spelled out: what matches the text filter, what is in the selected
    /// namespaces, and what the cluster has.
    pub tip: String,
}

pub fn count_text(shown: usize, total: usize, filtered: bool) -> String {
    if filtered || shown != total {
        format!("{shown} of {total}")
    } else {
        total.to_string()
    }
}

/// Text searches count within the chosen namespaces. A namespace selection alone
/// shows how many of the cluster's rows it includes.
pub fn row_count(
    shown: usize,
    scoped: usize,
    total: usize,
    namespaces: &[String],
    filtering_rows: bool,
) -> RowCount {
    let text = if filtering_rows || shown != scoped {
        count_text(shown, scoped, true)
    } else {
        count_text(shown, total, !namespaces.is_empty())
    };
    let mut tip = Vec::new();
    if shown != scoped {
        tip.push(format!("{shown} match the filter"));
    }
    if scoped != total || !namespaces.is_empty() {
        let within = match namespaces {
            [one] => one.clone(),
            many => format!("{} namespaces", many.len()),
        };
        tip.push(format!("{scoped} in {within}"));
        tip.push(format!("{total} in all namespaces"));
    } else {
        tip.push(format!("{total} in the cluster"));
    }
    RowCount {
        text,
        tip: tip.join("\n"),
    }
}

/// Widths that only grow while the same columns are shown, so columns do not jitter as rows
/// change. New columns (a different `Arc`) start over. A list that was open before starts from
/// the widths it was saved with, until the first measurement folds in.
#[derive(Debug, Default, Clone)]
pub struct ColumnWidths {
    columns: Option<Arc<[Column]>>,
    chars: Vec<usize>,
    /// The widths the list was last saved with, by column key.
    saved: SavedColumnWidths,
    /// The saved widths have not met a column they apply to yet.
    fresh: bool,
}

impl ColumnWidths {
    /// Widths that start from `saved`, laid out for `columns` once they are known.
    pub fn seeded(saved: SavedColumnWidths, columns: &Arc<[Column]>) -> Self {
        let mut widths = ColumnWidths {
            fresh: !saved.is_empty(),
            saved,
            ..Default::default()
        };
        widths.seed(columns);
        widths
    }

    /// Starts from the saved widths for `columns`, unless there are none yet.
    fn seed(&mut self, columns: &Arc<[Column]>) {
        if columns.is_empty() || self.saved.is_empty() {
            return;
        }
        // A column with no saved width is 0: not measured yet.
        self.chars = ranked_keys(columns)
            .iter()
            .map(|key| self.saved.get(key).map_or(0, |&saved| saved as usize))
            .collect();
        self.columns = Some(columns.clone());
    }

    /// The widths of a measurement of `columns`, by column key, as they are saved. Columns with
    /// the same key are told apart by their rank.
    pub fn to_saved(columns: &[Column], measured: &[usize]) -> SavedColumnWidths {
        ranked_keys(columns)
            .into_iter()
            .zip(measured)
            .map(|(key, &chars)| (key, u32::try_from(chars).unwrap_or(u32::MAX)))
            .collect()
    }

    /// Folds a measurement of `columns` in. `restart` drops the widths so far, for when other
    /// rows are measured (the namespace filter changed), so columns fit them. The saved widths
    /// hold against a restart until they have met a column they apply to: a list opened already
    /// narrowed still opens at them.
    pub fn update(&mut self, columns: &Arc<[Column]>, measured: &[usize], restart: bool) {
        let keys = ranked_keys(columns);
        let applies = self.fresh && keys.iter().any(|key| self.saved.contains_key(key));
        let restart = restart && !applies;
        self.fresh &= !applies;
        // The first columns the list has: start from the saved widths, which the measurement
        // only grows.
        if !restart && self.chars.is_empty() {
            self.seed(columns);
        }
        let same = self
            .columns
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, columns) || **c == **columns);
        if restart || !same || self.chars.len() != measured.len() {
            let before = self.columns.as_ref().map(|c| ranked_keys(c));
            let before = before.zip(Some(std::mem::take(&mut self.chars)));
            self.columns = Some(columns.clone());
            self.chars = measured.to_vec();
            if !restart {
                // Columns that stay when others come or go (usage columns found missing) keep
                // their widths, so nothing snaps; columns that come take their saved ones.
                let (old_keys, old_chars) = before.unwrap_or_default();
                for (have, key) in self.chars.iter_mut().zip(&keys) {
                    let old = old_keys
                        .iter()
                        .position(|k| k == key)
                        .map(|at| old_chars[at]);
                    let saved = self.saved.get(key).map(|&saved| saved as usize);
                    *have = (*have).max(old.or(saved).unwrap_or(0));
                }
            }
            return;
        }
        for (have, new) in self.chars.iter_mut().zip(measured) {
            *have = (*have).max(*new);
        }
    }

    /// Width in characters of column `i`, or a default before anything was measured.
    pub fn chars(&self, i: usize, column: &Column) -> usize {
        let chars = self
            .chars
            .get(i)
            .copied()
            .filter(|&chars| chars > 0)
            .unwrap_or_else(|| (column.name.chars().count() + 2).max(8));
        if column.role == ColumnRole::Name {
            return chars.clamp(NAME_MIN_CHARS, MAX_CHARS);
        }
        // Ages keep counting without new snapshots (and so without new measurements): leave
        // room for two-unit values such as "99d23h" or "1y11m".
        if column.role == ColumnRole::Age || column.ty == ColumnType::Date {
            chars.max(AGE_CHARS)
        } else {
            chars
        }
    }

    /// Width in characters column `i` would need to show every cell in full. Only the name
    /// column can need more than [`ColumnWidths::chars`].
    pub fn wanted(&self, i: usize, column: &Column) -> usize {
        match (column.role, self.chars.get(i)) {
            (ColumnRole::Name, Some(&chars)) => chars.max(NAME_MIN_CHARS),
            _ => self.chars(i, column),
        }
    }
}

/// The keys of `columns` as they are saved: [`Column::key`], and `#n` after it for the n-th
/// later column with the same key (two columns can share a header, one of them wide).
fn ranked_keys(columns: &[Column]) -> Vec<String> {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    columns
        .iter()
        .map(|column| {
            let key = column.key();
            let count = seen.entry(key.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                key
            } else {
                format!("{key}#{}", *count - 1)
            }
        })
        .collect()
}

/// Which columns a narrow list may leave out.
#[derive(Debug, Clone, Copy)]
pub struct ShedRules {
    /// Status says what Ready says ([`ready_repeats_status`]).
    pub ready_repeats_status: bool,
    /// The list shows exactly one namespace, so every row's namespace is the same.
    pub one_namespace: bool,
}

/// Whether `kind`'s Ready column repeats its Status column. Only Pods are known to have both with
/// that meaning: a CRD's `Ready` printer column can mean anything and is always kept.
pub fn ready_repeats_status(kind: &str) -> bool {
    kind == "pods"
}

/// Leaves out Ready, then Namespace, while the columns up to and including Status would not fit
/// `room` even with Name and Namespace at their minimums. Columns after Status may scroll. A list
/// without Status sheds nothing. Namespace leaves only when `rules` says the list shows one
/// namespace, so two rows never look identical. A column for which `keep` holds stays: it is the
/// one the list is sorted by, and hiding it would reorder the rows when a detail pane opens.
pub fn shed_columns(
    drawn: &mut Vec<(usize, f32)>,
    columns: &[Column],
    room: f32,
    name_min: f32,
    namespace_min: f32,
    rules: ShedRules,
    keep: impl Fn(usize) -> bool,
) {
    let named = |i: usize, name: &str| {
        columns[i].role == ColumnRole::Value && columns[i].name.eq_ignore_ascii_case(name)
    };
    let is_ready = |i: usize| rules.ready_repeats_status && named(i, "Ready");
    let is_namespace = |i: usize| rules.one_namespace && columns[i].role == ColumnRole::Namespace;
    let candidates: [&dyn Fn(usize) -> bool; 2] = [&is_ready, &is_namespace];
    for candidate in candidates {
        let Some(status) = drawn.iter().position(|&(i, _)| named(i, "Status")) else {
            return;
        };
        let needed: f32 = drawn[..=status]
            .iter()
            .map(|&(i, width)| match columns[i].role {
                ColumnRole::Name => width.min(name_min),
                ColumnRole::Namespace => width.min(namespace_min),
                _ => width,
            })
            .sum();
        if needed <= room {
            return;
        }
        drawn.retain(|&(i, _)| !candidate(i) || keep(i));
    }
}

/// Columns that give way together when the list is tight.
#[derive(Debug, Clone)]
pub struct Give {
    /// Their indexes in the list's columns.
    pub columns: Vec<usize>,
    /// How much narrower each may get.
    pub by: f32,
}

impl Give {
    /// Nothing gives way.
    pub fn none() -> Self {
        Self {
            columns: Vec::new(),
            by: 0.,
        }
    }
}

/// Narrows the columns of `gives`, the first of them first, so that as many default columns as
/// can fit `room` are in view, and at least those up to and including Status (up to the last
/// identity column when there is no Status). A column that does not fit even with every give
/// scrolls sideways, and so do the wide columns and what follows them: they never cost a name
/// its width. Long names truncate in the middle and show in full in a tooltip.
pub fn squeeze_identity(drawn: &mut [(usize, f32)], columns: &[Column], room: f32, gives: &[Give]) {
    let must = drawn
        .iter()
        .position(|&(i, _)| {
            columns[i].role == ColumnRole::Value && columns[i].name.eq_ignore_ascii_case("Status")
        })
        .or_else(|| {
            drawn.iter().rposition(|&(i, _)| {
                matches!(columns[i].role, ColumnRole::Name | ColumnRole::Namespace)
            })
        })
        .map_or(0, |last| last + 1);
    let default = drawn
        .iter()
        .take_while(|&&(i, _)| columns[i].priority == 0)
        .count();
    let gives_way = |i: usize| -> f32 {
        gives
            .iter()
            .filter(|give| give.columns.contains(&i))
            .map(|give| give.by)
            .sum()
    };
    let fitting = (must..=default)
        .rev()
        .find(|&count| {
            let least: f32 = drawn[..count].iter().map(|&(i, w)| w - gives_way(i)).sum();
            least <= room
        })
        .unwrap_or(must);
    let in_view = &mut drawn[..fitting];
    for give in gives {
        let over = in_view.iter().map(|(_, w)| w).sum::<f32>() - room;
        if over <= 0. {
            return;
        }
        let giving = |i: &usize| give.columns.contains(i);
        let count = in_view.iter().filter(|(i, _)| giving(i)).count();
        for (_, width) in in_view.iter_mut().filter(|(i, _)| giving(i)) {
            *width -= (over / count as f32).min(give.by);
        }
    }
}

/// Widens the Name column into the room the drawn columns leave free, up to `name_wanted`
/// (the width its longest name needs), so a long name is not cut while the list has room.
pub fn widen_name(drawn: &mut [(usize, f32)], columns: &[Column], room: f32, name_wanted: f32) {
    let total: f32 = drawn.iter().map(|(_, w)| w).sum();
    if total >= room {
        return;
    }
    if let Some((_, width)) = drawn
        .iter_mut()
        .find(|(i, _)| columns[*i].role == ColumnRole::Name)
        && *width < name_wanted
    {
        *width = name_wanted.min(*width + (room - total));
    }
}

/// `text` cut in the middle to fit `chars` characters, so names that share a long prefix (the
/// pods of one workload) stay distinguishable by their ends. `None` when it fits as is.
pub fn fit_name(text: &str, chars: usize) -> Option<String> {
    (text.chars().count() > chars).then(|| flint_core::display::middle_truncate(text, chars))
}

/// Whether the rows show something that changes with time alone (ages, timestamps), so the list
/// needs redrawing every second.
pub fn has_ticking_columns(columns: &[Column]) -> bool {
    columns
        .iter()
        .any(|c| c.role == ColumnRole::Age || c.ty == ColumnType::Date)
}

/// Approximate advance of one character at the table's text size, for column widths.
pub const CHAR_WIDTH: f32 = 8.5;
/// A cell's horizontal padding, both sides together.
pub const CELL_PADDING: f32 = 16.;

/// What a row contributes to how its cells are drawn.
#[derive(Debug, Clone, Copy, Default)]
pub struct RowFlags {
    /// The list is not current: its rows are already muted, so cells get no tone.
    pub stale: bool,
    /// The kind has [`has_health_columns`].
    pub health: bool,
    /// The row has finished for good ([`row_finished`]).
    pub finished: bool,
    /// This cell's column hides its value ([`flint_core::redact::is_masked_column`]).
    pub masked: bool,
}

/// A cell's text type. `from_static` must not copy: the mask is drawn in every hidden cell.
pub trait CellText: Clone + AsRef<str> + From<String> {
    fn from_static(text: &'static str) -> Self;
}

/// How one list cell is drawn, decided without GPUI. `T` is the text type: the view's shared
/// strings, so a cell that is not cut shares its text instead of copying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellStyle<T> {
    /// The text in the cell, cut to fit if it is a name.
    pub shown: T,
    /// The full text, when it does not fit the cell.
    pub tooltip: Option<T>,
    pub tone: Tone,
    /// Right-aligned, with tabular figures.
    pub numeric: bool,
    /// A name, in the monospace font.
    pub mono: bool,
}

impl<T: CellText> CellStyle<T> {
    /// The style of `column`'s cell, `width` wide. `raw_text` is not called for a masked cell.
    pub fn of(column: &Column, raw_text: impl FnOnce() -> T, width: f32, flags: RowFlags) -> Self {
        let text = if flags.masked {
            T::from_static(super::object::MASK)
        } else {
            raw_text()
        };
        let chars = text.as_ref();
        // stale rows are already muted, and flint ready cells show health in the dot.
        let tone = if super::list_usage::is_usage(column.role)
            && chars == super::list_usage::MISSING_TEXT
        {
            Tone::Muted
        } else if !flags.stale
            && let Some(tone) = super::list_namespaces::tone(column.role, chars)
        {
            tone
        } else if flags.stale || !flags.health || column.role == ColumnRole::Ready {
            Tone::Normal
        } else {
            cell_tone(&column.name, chars, flags.finished)
        };
        let mono = column.role == ColumnRole::Name;
        let fits = (chars.chars().count() as f32) * CHAR_WIDTH + CELL_PADDING <= width;
        // Names of one workload share their start: cut them in the middle, so the ends that
        // tell them apart stay in view. Other cells truncate at the end.
        let room = ((width - CELL_PADDING) / CHAR_WIDTH).floor().max(0.) as usize;
        let shown = match mono.then(|| fit_name(chars, room)) {
            Some(Some(cut)) => T::from(cut),
            _ => text.clone(),
        };
        Self {
            shown,
            tooltip: (!fits).then_some(text),
            tone,
            numeric: is_numeric(column),
            mono,
        }
    }
}

/// How a cell's text is colored, so a failing object stands out from healthy ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Normal,
    /// Failed or broken: CrashLoopBackOff, Error, NotReady, a failed pull, ...
    Danger,
    /// Not there yet, or partly: Pending, ContainerCreating, Terminating, `1/2` ready, restarts.
    Warning,
    /// Finished and no longer running: Completed, Succeeded.
    Muted,
}

/// Whether `kind` is a built-in kind whose Status, Phase, Ready and Restarts columns mean what
/// `kubectl` means by them. A CRD's printer column of the same name can mean anything (a
/// configured `Restarts` limit, say), so CRDs are never colored.
pub fn has_health_columns(kind: &str) -> bool {
    matches!(
        kind,
        "pods"
            | "nodes"
            | "namespaces"
            | "persistentvolumes"
            | "persistentvolumeclaims"
            | "replicationcontrollers"
            | "deployments.apps"
            | "statefulsets.apps"
            | "daemonsets.apps"
            | "replicasets.apps"
            | "jobs.batch"
    )
}

/// Whether a row has finished for good: its Status or Phase reads Completed or Succeeded. Its
/// `0/1` ready count is then expected, not a warning.
pub fn row_finished(columns: &[Column], text_of: impl Fn(usize) -> String) -> bool {
    columns.iter().enumerate().any(|(i, column)| {
        let status =
            column.name.eq_ignore_ascii_case("status") || column.name.eq_ignore_ascii_case("phase");
        status && status_tone(text_of(i).trim()) == Tone::Muted
    })
}

/// The tone of a cell of a kind with [`has_health_columns`], from its column's name and its
/// text. Only the status-like columns are colored (Status, Phase, Ready, Restarts); every other
/// cell is normal, so color keeps meaning "look here". In a `finished` row the ready count is
/// muted along with the status.
pub fn cell_tone(column: &str, text: &str, finished: bool) -> Tone {
    let text = text.trim();
    if column.eq_ignore_ascii_case("restarts") {
        // `3` or `3 (5m ago)`.
        let count: u64 = text
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        return if count > 0 {
            Tone::Warning
        } else {
            Tone::Normal
        };
    }
    if column.eq_ignore_ascii_case("ready") {
        // `ready/total` (pods, deployments, ...); other Ready columns (nodes' True/False) fall
        // through to the status words.
        if let Some((ready, total)) = text.split_once('/')
            && let (Ok(ready), Ok(total)) = (ready.parse::<u32>(), total.parse::<u32>())
        {
            return match (ready < total, finished) {
                (true, true) => Tone::Muted,
                (true, false) => Tone::Warning,
                (false, _) => Tone::Normal,
            };
        }
    }
    let status_column = ["status", "phase", "ready"]
        .iter()
        .any(|name| column.eq_ignore_ascii_case(name));
    if !status_column {
        return Tone::Normal;
    }
    status_tone(text)
}

/// The tone of a status word, as kubectl prints it. A node's `Ready,SchedulingDisabled` is
/// judged by its worst part.
fn status_tone(text: &str) -> Tone {
    use flint_core::problems::{StatusHealth, status_health};
    // Keep an init container's failure visible while the pod is in the initializing group.
    if text
        .strip_prefix("Init:")
        .is_some_and(|reason| status_health(reason) == StatusHealth::Problem)
    {
        return Tone::Danger;
    }
    match status_health(text) {
        StatusHealth::Problem => Tone::Danger,
        StatusHealth::Waiting => Tone::Warning,
        StatusHealth::Finished => Tone::Muted,
        StatusHealth::Healthy | StatusHealth::Unrecognized => Tone::Normal,
    }
}

/// Whether `text` in a Status or Phase cell is a healthy, running state (Running, Active,
/// Bound, ...), drawn in the success color.
pub fn healthy_status(column: &str, text: &str) -> bool {
    use flint_core::problems::{StatusHealth, status_health};
    let status_column = ["status", "phase"]
        .iter()
        .any(|name| column.eq_ignore_ascii_case(name));
    status_column && status_health(text.trim()) == StatusHealth::Healthy
}

/// Whether a current list without an object proves it gone. A namespace-limited list proves it
/// only once the object's own namespace was listed after `seen`, the revision of the rows it
/// was last in: a namespace no longer covered, or republished from old rows, says nothing.
pub fn listing_proves_gone(
    limit: Option<&NamespaceLimit>,
    namespace: Option<&str>,
    seen: Option<u64>,
) -> bool {
    let (Some(limit), Some(namespace)) = (limit, namespace) else {
        return true;
    };
    limit
        .revision_of(namespace)
        .is_some_and(|now| now > seen.unwrap_or(0))
}

/// The view-model of a list over several clusters ([`flint_core::combined`]).
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "opening a combined list is wired in later")
)]
pub mod combined {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use flint_core::combined::{
        ColumnKey, CombineError, CombinedCell, CombinedColumn, CombinedLine, CombinedList,
        CombinedMember, CombinedQuery, CombinedRowId, CombinedSort, CombinedView, RowRef,
    };
    use flint_core::redact::{is_masked_column, is_secret_list};
    use flint_core::{ClusterId, Column, ColumnRole, Feed, KindId, NamespaceLimit};

    use crate::ui::list_combined_usage::{CombinedUsage, MemberSources};
    use crate::ui::list_usage;

    use crate::ui::list_coverage::Gap;

    use super::{listing_proves_gone, marker_chars, next_sort_direction};

    /// What one member's rows cover, which the core keeps private to it.
    #[derive(Debug, Clone, Default)]
    pub struct MemberCoverage {
        /// The revision of the member's whole list.
        pub revision: u64,
        /// Set when the member lists namespace by namespace.
        pub limit: Option<Arc<NamespaceLimit>>,
    }

    /// Where a selected row was last seen, to judge a later list without it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RowSeen {
        pub namespace: Option<Box<str>>,
        pub revision: u64,
    }

    /// The selection judged against a new list and view.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TrackedRow {
        pub line: Option<usize>,
        pub seen: Option<RowSeen>,
        pub gone: bool,
    }

    /// Column widths measured for one list and namespace scope.
    #[derive(Debug, Clone)]
    pub struct MeasuredWidths {
        pub list: Arc<CombinedList>,
        pub namespaces: Vec<String>,
        pub widths: Arc<[usize]>,
        /// How many rows were measured.
        pub rows: usize,
        /// The most that one of them draws beside its name, in characters.
        pub marker_chars: usize,
    }

    /// What a combined list draws from: the merged list, plus what the core keeps private to
    /// it and the shared cell code needs. Replaced as a whole, so its parts always agree.
    #[derive(Debug, Clone)]
    pub struct CombinedSource {
        pub(in crate::ui) usage: Arc<CombinedUsage>,
        pub list: Arc<CombinedList>,
        /// One per combined column, for the code single-cluster lists draw cells with.
        pub columns: Arc<[Column]>,
        /// Per combined column: whether any member masks it, so it cannot be sorted.
        pub masked: Arc<[bool]>,
        /// Per member of [`CombinedList::members`].
        pub feeds: Arc<[Feed]>,
        /// Per member of [`CombinedList::members`].
        pub coverage: Arc<[MemberCoverage]>,
        /// `None` with no members.
        pub kind: Option<KindId>,
    }

    impl CombinedSource {
        /// Whether some member's rows fill their NodePool column
        /// ([`super::fills_node_pools`]), so it is drawn.
        pub fn fills_node_pools(&self) -> bool {
            self.list.members().iter().any(|member| {
                let snapshot = member.snapshot();
                super::fills_node_pools(&snapshot.columns, snapshot.rows.iter().map(|row| &**row))
            })
        }

        /// Merges `members`. What a later caller hands the list to open or update it.
        pub fn new(members: Vec<CombinedMember>) -> Result<Self, CombineError> {
            Self::with_usage(members, &MemberSources::default())
        }

        pub(in crate::ui) fn with_usage(
            members: Vec<CombinedMember>,
            sources: &MemberSources,
        ) -> Result<Self, CombineError> {
            Self::with_usage_after(members, sources, None)
        }

        /// [`Self::with_usage`], keeping the usage values `previous` already holds.
        pub(in crate::ui) fn with_usage_after(
            members: Vec<CombinedMember>,
            sources: &MemberSources,
            previous: Option<&CombinedUsage>,
        ) -> Result<Self, CombineError> {
            let usage = CombinedUsage::new(&members, sources, previous);
            let kind = members.first().map(|m| m.snapshot.kind.clone());
            let feed_of: HashMap<ClusterId, Feed> = members
                .iter()
                .map(|m| (m.snapshot.cluster.clone(), m.snapshot.feed))
                .collect();
            let coverage_of: HashMap<ClusterId, MemberCoverage> = members
                .iter()
                .map(|m| {
                    let coverage = MemberCoverage {
                        revision: m.snapshot.revision,
                        limit: m.snapshot.limited_to.clone(),
                    };
                    (m.snapshot.cluster.clone(), coverage)
                })
                .collect();
            let masked_keys: HashSet<ColumnKey> = members.iter().flat_map(masked_keys).collect();
            let list = CombinedList::with_usage(members, usage.visible())?;
            let columns: Arc<[Column]> = list.columns().iter().map(as_column).collect();
            let masked = list
                .columns()
                .iter()
                .map(|c| masked_keys.contains(&c.key))
                .collect();
            let feeds = list
                .members()
                .iter()
                .map(|m| feed_of.get(m.cluster()).copied().unwrap_or_default())
                .collect();
            let coverage = list
                .members()
                .iter()
                .map(|m| coverage_of.get(m.cluster()).cloned().unwrap_or_default())
                .collect();
            Ok(Self {
                usage: Arc::new(usage),
                list: Arc::new(list),
                columns,
                masked,
                feeds,
                coverage,
                kind,
            })
        }

        pub fn is_secret_list(&self) -> bool {
            self.kind
                .as_ref()
                .is_some_and(|kind| is_secret_list(kind.as_str()))
        }

        /// Whether some member has a colour tag.
        pub fn any_tag(&self) -> bool {
            self.list.members().iter().any(|m| m.tag().is_some())
        }

        /// Rows across all members, before any filter.
        pub fn total_rows(&self) -> usize {
            self.list.members().iter().map(|m| m.row_count()).sum()
        }
    }

    /// The keys of the columns `member` masks, numbered as the core numbers repeated headers.
    fn masked_keys(member: &CombinedMember) -> Vec<ColumnKey> {
        let snapshot = &member.snapshot;
        let secret = is_secret_list(snapshot.kind.as_str());
        let mut seen: HashMap<String, u32> = HashMap::new();
        let mut masked = Vec::new();
        for (i, column) in snapshot.columns.iter().enumerate() {
            let key = column.key();
            let count = seen.entry(key.clone()).or_default();
            let occurrence = *count;
            *count += 1;
            if is_masked_column(secret, &snapshot.columns, i) {
                masked.push(ColumnKey { key, occurrence });
            }
        }
        masked
    }

    fn as_column(column: &CombinedColumn) -> Column {
        Column {
            name: column.name.clone(),
            ty: column.ty,
            format: column.format.clone(),
            description: column.description.clone(),
            priority: column.priority,
            role: column.role.unwrap_or(ColumnRole::Value),
        }
    }

    /// The combined list follows the same header sort cycle as the single list.
    pub fn next_sort(
        current: Option<&CombinedSort>,
        clicked: &ColumnKey,
        numeric: bool,
    ) -> Option<CombinedSort> {
        let current = current
            .filter(|s| s.column == *clicked)
            .map(|s| s.descending);
        next_sort_direction(current, numeric).map(|descending| CombinedSort {
            column: clicked.clone(),
            descending,
        })
    }

    /// The sort to apply: `None` while its column is gone, not drawn, or masked by any member.
    pub fn effective_sort(
        source: &CombinedSource,
        sort: Option<&CombinedSort>,
        show_wide: bool,
    ) -> Option<CombinedSort> {
        let sort = sort?;
        let column = source.list.column_index(&sort.column)?;
        let drawn = super::drawn_columns(&source.columns, show_wide, source.fills_node_pools())
            .contains(&column);
        (drawn && !source.masked[column]).then(|| sort.clone())
    }

    /// The cluster filter after clicking `cluster`'s chip. Empty means every cluster: the first
    /// click narrows to one, and choosing the last one left out goes back to every cluster.
    pub fn toggle_cluster(chosen: &mut Vec<ClusterId>, cluster: &str, members: usize) {
        if let Some(at) = chosen.iter().position(|c| c == cluster) {
            chosen.remove(at);
            return;
        }
        chosen.push(cluster.to_owned());
        if chosen.len() >= members {
            chosen.clear();
        }
    }

    /// Each column's width in characters over the sampled `rows`, for
    /// [`super::ColumnWidths::update`]. The Cluster column leaves room for its dot.
    fn measure(source: &CombinedSource, rows: &[RowRef], now: i64) -> Vec<usize> {
        // One tagged cluster sets every name in by its dot's room, as they are cut alike.
        let tag = if source.any_tag() { 2 } else { 0 };
        let secrets = source.is_secret_list();
        source
            .columns
            .iter()
            .enumerate()
            .map(|(col, column)| {
                if list_usage::is_usage(column.role) {
                    return source.usage.widths.column_chars(column);
                }
                let cells = rows
                    .iter()
                    .map(|&at| match source.list.cell(at, col, now) {
                        CombinedCell::Cluster { name, .. } => {
                            crate::ui::list::text_cells(name) + tag
                        }
                        CombinedCell::Value(text) => {
                            let marker = if column.role == ColumnRole::Name {
                                let snapshot = source.list.members()[at.member()].snapshot();
                                marker_chars(&snapshot.rows[at.row()], secrets)
                            } else {
                                0
                            };
                            text.chars().count() + marker
                        }
                        CombinedCell::Masked => crate::ui::object::MASK.chars().count(),
                        CombinedCell::Blank => 0,
                    })
                    .max()
                    .unwrap_or(0);
                let max = if column.role == ColumnRole::Name {
                    super::NAME_MAX_CHARS
                } else {
                    super::MAX_CHARS
                };
                cells
                    .max(column.name.chars().count() + 2)
                    .clamp(super::MIN_CHARS, max)
            })
            .collect()
    }

    /// The line of the row `id` in `view`, if it is shown. Linear: run off the UI thread, or
    /// for a single click.
    pub fn line_of(list: &CombinedList, view: &CombinedView, id: &CombinedRowId) -> Option<usize> {
        (0..view.line_count()).find(|&line| {
            matches!(view.line(line), Some(CombinedLine::Row(at))
                if list.members()[at.member()].cluster() == &*id.cluster
                    && list.row_info(at).is_some_and(|row| row.uid == &*id.uid))
        })
    }

    /// Where the row at `at` is now, by its own member's coverage.
    pub fn row_seen(source: &CombinedSource, at: RowRef) -> Option<RowSeen> {
        let row = source.list.row_info(at)?;
        let coverage = source.coverage.get(at.member())?;
        let revision = match (&coverage.limit, row.namespace) {
            (Some(limit), Some(namespace)) => limit.revision_of(namespace).unwrap_or(0),
            _ => coverage.revision,
        };
        Some(RowSeen {
            namespace: row.namespace.map(Into::into),
            revision,
        })
    }

    /// Finds the selected row `id` in a new list. It is gone only if its cluster left, or a
    /// current list of its cluster covers its namespace and no longer holds it.
    pub fn track_selection(
        source: &CombinedSource,
        view: &CombinedView,
        id: &CombinedRowId,
        seen: Option<&RowSeen>,
        now: i64,
    ) -> TrackedRow {
        let list = &source.list;
        if let Some(line) = line_of(list, view, id)
            && let Some(CombinedLine::Row(at)) = view.line(line)
        {
            return TrackedRow {
                line: Some(line),
                seen: row_seen(source, at),
                gone: false,
            };
        }
        let kept = |seen: Option<RowSeen>| TrackedRow {
            line: None,
            seen,
            gone: false,
        };
        let Some(member) = list
            .members()
            .iter()
            .position(|m| m.cluster() == &*id.cluster)
        else {
            return TrackedRow {
                gone: true,
                ..kept(None)
            };
        };
        // Hidden by a filter or a collapsed group, it still exists.
        let all = list.compute(
            &CombinedQuery {
                clusters: vec![id.cluster.to_string()],
                ..CombinedQuery::default()
            },
            now,
        );
        let held = all
            .rows()
            .iter()
            .find(|&&at| list.row_info(at).is_some_and(|row| row.uid == &*id.uid));
        if let Some(&at) = held {
            return kept(row_seen(source, at));
        }
        let limit = source.coverage[member].limit.as_deref();
        let proven = match seen {
            Some(seen) => {
                listing_proves_gone(limit, seen.namespace.as_deref(), Some(seen.revision))
            }
            None => limit.is_none(),
        };
        TrackedRow {
            gone: list.members()[member].state().is_current() && proven,
            ..kept(seen.cloned())
        }
    }

    /// The widths for `query`'s namespaces. Filters, sorts and collapsing keep them, so only a
    /// new list or scope measures again.
    pub fn measure_scope(
        source: &CombinedSource,
        query: &CombinedQuery,
        cached: Option<MeasuredWidths>,
        now: i64,
    ) -> MeasuredWidths {
        if let Some(cached) = cached
            && Arc::ptr_eq(&cached.list, &source.list)
            && cached.namespaces == query.namespaces
        {
            return cached;
        }
        let (sample, rows) = source
            .list
            .sample_scope(&query.namespaces, super::SAMPLE_ROWS);
        let widths = measure(source, &sample, now);
        let secrets = source.is_secret_list();
        let marks = |at: &RowRef| {
            let rows = &source.list.members()[at.member()].snapshot().rows;
            marker_chars(&rows[at.row()], secrets)
        };
        let marker_chars = sample.iter().map(marks).max().unwrap_or(0);
        MeasuredWidths {
            list: source.list.clone(),
            namespaces: query.namespaces.clone(),
            widths: widths.into(),
            rows,
            marker_chars,
        }
    }

    /// A limited member's short note: the namespaces its rows come from.
    pub fn limited_note(limit: &NamespaceLimit) -> String {
        let note = if limit.listed.is_empty() {
            "no namespaces listed".to_owned()
        } else {
            format!("only {}", limit.listed.join(", "))
        };
        match limit.unlisted {
            0 => note,
            1 => format!("{note}; 1 more namespace not listed"),
            n => format!("{note}; {n} more namespaces not listed"),
        }
    }

    /// The nearest row line after (or before) `from`, skipping group headers.
    pub fn step_row(view: &CombinedView, from: Option<usize>, forward: bool) -> Option<usize> {
        let is_row = |line: &usize| matches!(view.line(*line), Some(CombinedLine::Row(_)));
        let count = view.line_count();
        match (from, forward) {
            (None, _) => (0..count).find(is_row),
            (Some(at), true) => (at + 1..count).find(is_row).or(Some(at)),
            (Some(at), false) => (0..at).rev().find(is_row).or(Some(at)),
        }
    }

    /// The first or last row line.
    pub fn edge_row(view: &CombinedView, last: bool) -> Option<usize> {
        let is_row = |line: &usize| matches!(view.line(*line), Some(CombinedLine::Row(_)));
        if last {
            (0..view.line_count()).rev().find(is_row)
        } else {
            (0..view.line_count()).find(is_row)
        }
    }

    /// What replaces the rows when none pass.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EmptyState {
        Loading,
        NoRows,
        /// No rows, but a chosen cluster lists only some namespaces: others may hold some.
        NoRowsListed,
        NoMatch,
        /// No row passes, but a chosen cluster was not read in full or currently: a match may
        /// be on it.
        NoMatchInPart,
        /// A chosen cluster holds no rows and is not current, so its contents are unknown.
        Unresolved,
    }

    /// `None` while any row passes. Judged over the clusters `chosen` (empty: all), with each
    /// member's gap in `gaps`.
    pub fn empty_state(
        source: &CombinedSource,
        view: &CombinedView,
        chosen: &[ClusterId],
        gaps: &[Option<Gap>],
    ) -> Option<EmptyState> {
        if view.matched() > 0 {
            return None;
        }
        let members: Vec<_> = source
            .list
            .members()
            .iter()
            .zip(gaps)
            .filter(|(m, _)| chosen.is_empty() || chosen.iter().any(|c| c == m.cluster()))
            .collect();
        let has_gap = |test: fn(Gap) -> bool| members.iter().any(|(_, gap)| gap.is_some_and(test));
        Some(if members.iter().any(|(m, _)| m.row_count() > 0) {
            if has_gap(|_| true) {
                EmptyState::NoMatchInPart
            } else {
                EmptyState::NoMatch
            }
        } else if has_gap(Gap::is_loading) {
            EmptyState::Loading
        } else if has_gap(|gap| gap != Gap::SomeNamespaces) {
            EmptyState::Unresolved
        } else if has_gap(|_| true) {
            EmptyState::NoRowsListed
        } else {
            EmptyState::NoRows
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_core::table::ControllerOwner;

    fn col(name: &str, priority: i32, role: ColumnRole, ty: ColumnType) -> Column {
        Column {
            name: name.into(),
            ty,
            format: "".into(),
            description: "".into(),
            priority,
            role,
        }
    }

    /// Every column of `columns` drawn.
    fn all(columns: &[Column]) -> Vec<usize> {
        (0..columns.len()).collect()
    }

    fn pod_columns() -> Vec<Column> {
        vec![
            col("Name", 0, ColumnRole::Name, ColumnType::String),
            col("Namespace", 0, ColumnRole::Namespace, ColumnType::String),
            col("Ready", 0, ColumnRole::Value, ColumnType::String),
            col("Restarts", 0, ColumnRole::Value, ColumnType::Integer),
            col("Age", 0, ColumnRole::Age, ColumnType::String),
            col("IP", 1, ColumnRole::Value, ColumnType::String),
            col("Node", 1, ColumnRole::Value, ColumnType::String),
        ]
    }

    // covers UP-20
    #[test]
    fn wide_columns_are_hidden_until_toggled() {
        let columns = pod_columns();
        assert_eq!(visible_columns(&columns, false), vec![0, 1, 2, 3, 4]);
        assert_eq!(visible_columns(&columns, true), vec![0, 1, 2, 3, 4, 5, 6]);
        assert!(has_wide_columns(&columns));
        assert!(!has_wide_columns(&columns[..5]));
    }

    fn node_row(pool: Option<&str>) -> Row {
        Row {
            uid: "u".into(),
            name: "n".into(),
            namespace: None,
            resource_version: "1".into(),
            generation: None,
            created: None,
            labels: Box::new([]),
            controller_owner: None,
            cells: Box::new([
                Cell::Name,
                pool.map_or(Cell::Null, |pool| Cell::Text(pool.into())),
                Cell::Age,
            ]),
        }
    }

    #[test]
    fn the_node_pool_column_is_drawn_only_when_a_node_has_one() {
        let columns = vec![
            col("Name", 0, ColumnRole::Name, ColumnType::String),
            col("NodePool", 0, ColumnRole::NodePool, ColumnType::String),
            col("Age", 0, ColumnRole::Age, ColumnType::Date),
        ];
        let karpenter = [node_row(None), node_row(Some("general"))];
        let plain = [node_row(None), node_row(None)];
        assert!(fills_node_pools(&columns, &karpenter));
        assert!(!fills_node_pools(&columns, &plain));
        assert!(!fills_node_pools(&columns, &[]));
        assert_eq!(drawn_columns(&columns, false, true), vec![0, 1, 2]);
        assert_eq!(drawn_columns(&columns, false, false), vec![0, 2]);
        // A list with no NodePool column reads no row.
        assert!(!fills_node_pools(&pod_columns(), &karpenter));
        assert_eq!(
            drawn_columns(&pod_columns(), true, false),
            visible_columns(&pod_columns(), true)
        );
    }

    // covers UP-21
    #[test]
    fn columns_start_with_their_default_direction_then_reverse_and_clear() {
        for column in pod_columns() {
            let key = column.key();
            let numeric = is_numeric(&column);
            let previous = SortSpec {
                column: "server:Other".into(),
                descending: !numeric,
            };
            for current in [None, Some(&previous)] {
                let first = next_sort(current, &key, numeric).unwrap();
                assert_eq!(first.column, key);
                assert_eq!(first.descending, numeric, "{key}");
                let second = next_sort(Some(&first), &key, numeric).unwrap();
                assert_eq!(second.column, key);
                assert_eq!(second.descending, !numeric, "{key}");
                assert_eq!(next_sort(Some(&second), &key, numeric), None, "{key}");
            }
        }
    }

    #[test]
    fn date_sorts_translate_to_the_cores_age_order() {
        let columns = [
            col("Age", 0, ColumnRole::Age, ColumnType::String),
            col("Last Seen", 0, ColumnRole::Value, ColumnType::Date),
        ];
        for (index, column) in columns.iter().enumerate() {
            assert!(is_numeric(column));
            for descending in [true, false] {
                let spec = SortSpec {
                    column: column.key(),
                    descending,
                };
                assert_eq!(
                    resolve_sort(&columns, Some(&spec), &[index]),
                    Some(SortBy {
                        column: index,
                        descending: !descending,
                    })
                );
            }
        }
    }

    // covers UP-21, UP-22
    #[test]
    fn sort_follows_its_column_by_key_when_columns_change() {
        let spec = SortSpec {
            column: "server:Restarts".into(),
            descending: true,
        };
        let columns = pod_columns();
        assert_eq!(
            resolve_sort(&columns, Some(&spec), &all(&columns)),
            Some(SortBy {
                column: 3,
                descending: true
            })
        );
        // A CRD edit inserts a column before it: the index moves, the sort stays on Restarts.
        let mut changed = columns.clone();
        changed.insert(2, col("Phase", 0, ColumnRole::Value, ColumnType::String));
        assert_eq!(
            resolve_sort(&changed, Some(&spec), &all(&changed)),
            Some(SortBy {
                column: 4,
                descending: true
            })
        );
        // The column is gone: back to the default order rather than sorting by a stranger.
        changed.retain(|c| &*c.name != "Restarts");
        assert_eq!(resolve_sort(&changed, Some(&spec), &all(&changed)), None);
        assert_eq!(resolve_sort(&columns, None, &all(&columns)), None);
    }

    // covers UP-20, UP-21
    #[test]
    fn a_sort_on_a_wide_column_applies_only_while_wide_is_on() {
        let columns = pod_columns();
        let node = SortSpec {
            column: "server:Node".into(),
            descending: false,
        };
        let narrow = visible_columns(&columns, false);
        assert_eq!(sort_column(&columns, Some(&node), &narrow), None);
        let wide = visible_columns(&columns, true);
        assert_eq!(sort_column(&columns, Some(&node), &wide), Some(6));
    }

    // covers UP-21
    #[test]
    fn a_sort_keeps_to_its_column_when_another_has_the_same_header() {
        // A CRD's printer column named "Namespace", beside Flint's own Namespace column.
        let mut columns = pod_columns();
        columns.push(col("Namespace", 0, ColumnRole::Value, ColumnType::String));
        let flint = SortSpec {
            column: "flint:namespace".into(),
            descending: false,
        };
        let server = SortSpec {
            column: "server:Namespace".into(),
            descending: false,
        };
        assert_eq!(sort_column(&columns, Some(&flint), &all(&columns)), Some(1));
        assert_eq!(
            sort_column(&columns, Some(&server), &all(&columns)),
            Some(7)
        );
    }

    #[test]
    fn a_sort_saved_on_the_server_ready_follows_flints_ready_when_only_it_is_drawn() {
        let columns = vec![
            col("Name", 0, ColumnRole::Name, ColumnType::String),
            col("Ready", 0, ColumnRole::Ready, ColumnType::Other),
            col("Ready", 1, ColumnRole::Value, ColumnType::String),
        ];
        let server = SortSpec {
            column: "server:Ready".into(),
            descending: true,
        };
        assert_eq!(sort_column(&columns, Some(&server), &[0, 1]), Some(1));
        assert_eq!(sort_column(&columns, Some(&server), &[0, 1, 2]), Some(2));
        assert_eq!(sort_column(&columns, Some(&server), &[0]), None);
        let other = SortSpec {
            column: "server:Image".into(),
            descending: false,
        };
        assert_eq!(sort_column(&columns, Some(&other), &[0, 1]), None);
    }

    #[test]
    fn numbers_and_ages_are_numeric() {
        let columns = pod_columns();
        let numeric: Vec<bool> = columns.iter().map(is_numeric).collect();
        assert_eq!(numeric, [false, false, false, true, true, false, false]);
    }

    fn row(name: &str, ready: &str) -> Arc<Row> {
        Arc::new(Row {
            uid: name.into(),
            name: name.into(),
            namespace: Some("default".into()),
            resource_version: "1".into(),
            generation: None,
            controller_owner: None,
            created: Some(0),
            labels: Box::new([]),
            cells: Box::new([Cell::Name, Cell::Namespace, Cell::Text(ready.into())]),
        })
    }

    #[test]
    fn only_deployment_controlled_replica_sets_with_integer_zero_counts_are_old() {
        let current = col("Current", 0, ColumnRole::Value, ColumnType::Integer);
        let desired = col("Desired", 0, ColumnRole::Value, ColumnType::Integer);
        let columns = [current, desired];
        let counts = OldRevisionColumns::for_list("replicasets.apps", &columns).unwrap();
        assert!(OldRevisionColumns::for_list("replicasets", &columns).is_none());
        assert!(OldRevisionColumns::for_list("replicasets.example.com", &columns).is_none());
        assert!(OldRevisionColumns::for_list("replicasets.apps", &columns[..1]).is_none());

        for (name, owner_kind, cells, expected) in [
            (
                "random-name",
                Some("Deployment"),
                vec![Cell::Int(0), Cell::Int(0)],
                true,
            ),
            (
                "web-7b9c8d5f4",
                None,
                vec![Cell::Int(0), Cell::Int(0)],
                false,
            ),
            (
                "web-7b9c8d5f4",
                Some("StatefulSet"),
                vec![Cell::Int(0), Cell::Int(0)],
                false,
            ),
            (
                "scaling-down",
                Some("Deployment"),
                vec![Cell::Int(1), Cell::Int(0)],
                false,
            ),
            (
                "scaling-up",
                Some("Deployment"),
                vec![Cell::Int(0), Cell::Int(1)],
                false,
            ),
            ("missing", Some("Deployment"), vec![Cell::Int(0)], false),
            (
                "null",
                Some("Deployment"),
                vec![Cell::Null, Cell::Int(0)],
                false,
            ),
            (
                "float",
                Some("Deployment"),
                vec![Cell::Float(0.), Cell::Int(0)],
                false,
            ),
            (
                "string",
                Some("Deployment"),
                vec![Cell::Int(0), Cell::Text("0".into())],
                false,
            ),
        ] {
            let mut row = Arc::unwrap_or_clone(row(name, ""));
            row.controller_owner = owner_kind.map(|kind| ControllerOwner {
                group: "apps".into(),
                kind: kind.into(),
                uid: "owner".into(),
            });
            row.cells = cells.into();
            assert_eq!(counts.is_old(&row), expected, "{name}");
        }
    }

    #[test]
    fn a_replicaset_owned_by_a_custom_deployment_stays_visible() {
        let mut snapshot =
            Arc::unwrap_or_clone(crate::ui::support_tests::replicasets(&[("old", 0)], 1));
        let row = Arc::make_mut(&mut snapshot.rows[0]);
        row.controller_owner.as_mut().unwrap().group = "example.com".into();
        let columns =
            OldRevisionColumns::for_list(snapshot.kind.as_str(), &snapshot.columns).unwrap();
        let (shown, revisions) = columns.filter(&snapshot, Arc::from([0]), &[], false, false, None);
        assert_eq!(&*shown, [0]);
        assert_eq!(revisions.hidden_text(), None);
    }

    #[test]
    fn the_old_revision_header_uses_singular_and_plural() {
        let text = |hidden_in_scope| {
            OldRevisions {
                hidden_in_scope,
                ..Default::default()
            }
            .hidden_text()
        };
        assert_eq!(text(0), None);
        assert_eq!(text(1).as_deref(), Some("1 old revision hidden"));
        assert_eq!(text(2).as_deref(), Some("2 old revisions hidden"));
    }

    // covers UP-20, UP-21
    #[test]
    fn sampled_widths_do_not_depend_on_the_display_order() {
        let columns: Arc<[Column]> = pod_columns()[..3].to_vec().into();
        // Three times the rows sampled, so every third is measured; the long Ready cells are on
        // the rows in between.
        let rows: Vec<Arc<Row>> = (0..(SAMPLE_ROWS * 3))
            .map(|i| {
                let ready = if i % 3 == 1 {
                    "x".repeat(40)
                } else {
                    "1/1".into()
                };
                row(&format!("pod-{i:05}"), &ready)
            })
            .collect();
        let snapshot = KindSnapshot {
            columns,
            rows,
            ..Default::default()
        };
        let in_order: Vec<u32> = (0..snapshot.rows.len() as u32).collect();
        // A sort that brings the long cells to where the sample falls.
        let mut sorted = in_order.clone();
        sorted.sort_by_key(|&i| (i % 3 != 1, i));
        assert_eq!(
            measure_columns(&snapshot, &sorted, 10),
            measure_columns(&snapshot, &in_order, 10)
        );
    }

    // covers UP-20, UP-21
    #[test]
    fn drawn_columns_map_one_to_one_onto_new_definitions() {
        // Two server columns headed "Node": the first wide (hidden), the second shown.
        let mut columns = pod_columns()[..5].to_vec();
        columns.push(col("Node", 1, ColumnRole::Value, ColumnType::String));
        columns.push(col("Node", 0, ColumnRole::Value, ColumnType::String));
        let drawn = vec![0, 1, 2, 3, 4, 6];
        // Unchanged definitions: the same indexes, never the hidden twin too.
        assert_eq!(map_drawn(&columns, &drawn, &columns), drawn);
        let node = SortSpec {
            column: "server:Node".into(),
            descending: false,
        };
        let mapped = map_drawn(&columns, &drawn, &columns);
        assert_eq!(sort_column(&columns, Some(&node), &mapped), Some(6));
        // A column inserted before them: each drawn column maps to its own match.
        let mut changed = columns.clone();
        changed.insert(2, col("Phase", 0, ColumnRole::Value, ColumnType::String));
        let mapped = map_drawn(&columns, &drawn, &changed);
        assert_eq!(mapped, vec![0, 1, 3, 4, 5, 7]);
        assert_eq!(sort_column(&changed, Some(&node), &mapped), Some(7));
        // A drawn column that is gone maps to nothing.
        changed.truncate(6);
        assert_eq!(map_drawn(&columns, &drawn, &changed), vec![0, 1, 3, 4, 5]);
    }

    #[test]
    fn saved_widths_seed_the_first_frame_and_the_first_measurement_only_grows_them() {
        let columns: Arc<[Column]> = pod_columns()[..3].to_vec().into();
        let measured = [20, 11, 7];
        let saved = ColumnWidths::to_saved(&columns, &[40, 14, 9]);
        assert_eq!(saved.len(), 3);
        assert_eq!(saved["flint:name"], 40);

        let mut widths = ColumnWidths::seeded(saved.clone(), &columns);
        // Before any measurement: the saved widths, not the header's.
        assert_eq!(widths.chars(0, &columns[0]), 40);
        assert_eq!(widths.chars(1, &columns[1]), 14);
        // The first measurement folds in grow-only: the narrower ones keep the saved width.
        widths.update(&columns, &measured, false);
        assert_eq!(widths.chars(0, &columns[0]), 40);
        assert_eq!(widths.chars(1, &columns[1]), 14);
        assert_eq!(widths.chars(2, &columns[2]), 9);
        widths.update(&columns, &[44, 11, 7], false);
        assert_eq!(widths.chars(0, &columns[0]), 44);
        assert_eq!(widths.chars(2, &columns[2]), 9, "never shrinks");

        // A filter change on the opening measurement keeps the saved widths; a later one
        // measures from scratch.
        let mut restarted = ColumnWidths::seeded(saved, &columns);
        restarted.update(&columns, &measured, true);
        assert_eq!(restarted.chars(0, &columns[0]), 40);
        restarted.update(&columns, &measured, true);
        assert_eq!(restarted.chars(0, &columns[0]), 20);
        assert_eq!(restarted.chars(2, &columns[2]), 7);
    }

    #[test]
    fn columns_that_arrive_later_take_their_saved_widths() {
        let all = pod_columns()[..3].to_vec();
        let saved = ColumnWidths::to_saved(&all, &[40, 14, 9]);
        // A combined list opens with only its leading column before any member has published.
        let first: Arc<[Column]> = all[..1].to_vec().into();
        let mut widths = ColumnWidths::seeded(saved, &first);
        widths.update(&first, &[6], false);
        let full: Arc<[Column]> = all.into();
        widths.update(&full, &[20, 11, 7], false);
        assert_eq!(widths.chars(0, &full[0]), 40);
        assert_eq!(widths.chars(1, &full[1]), 14);
        assert_eq!(widths.chars(2, &full[2]), 9);
    }

    #[test]
    fn same_headed_columns_keep_their_own_widths_and_staying_columns_keep_theirs() {
        let mut columns = pod_columns()[..3].to_vec();
        columns.push(col("Ready", 1, ColumnRole::Value, ColumnType::String));
        let columns: Arc<[Column]> = columns.into();
        let saved = ColumnWidths::to_saved(&columns, &[40, 14, 9, 30]);
        assert_eq!(saved.len(), 4, "{saved:?}");
        let mut widths = ColumnWidths::seeded(saved, &columns);
        assert_eq!(widths.chars(2, &columns[2]), 9);
        assert_eq!(widths.chars(3, &columns[3]), 30);

        // Columns that go (metrics found missing) leave the others where they were.
        let fewer: Arc<[Column]> = columns[..2].to_vec().into();
        widths.update(&columns, &[10, 10, 10, 10], false);
        widths.update(&fewer, &[20, 11], false);
        assert_eq!(widths.chars(0, &fewer[0]), 40);
        assert_eq!(widths.chars(1, &fewer[1]), 14);
    }

    #[test]
    fn widths_fit_content_within_limits_and_only_grow() {
        let columns: Arc<[Column]> = pod_columns()[..3].to_vec().into();
        let snapshot = KindSnapshot {
            columns: columns.clone(),
            rows: vec![row("a", "1/1"), row(&"x".repeat(80), "1/1")],
            ..Default::default()
        };
        let measured = measure_columns(&snapshot, &[0, 1], 10);
        // The whole name, "Namespace" header (+2 for the arrow), and "Ready" header beats "1/1".
        assert_eq!(measured, vec![80, 11, 7]);

        let mut widths = ColumnWidths::default();
        widths.update(&columns, &measured, false);
        widths.update(&columns, &[30, 11, 5], false);
        assert_eq!(widths.chars(2, &columns[2]), 7, "never shrinks");
        assert_eq!(widths.chars(1, &columns[1]), 11);
        assert_eq!(
            widths.chars(0, &columns[0]),
            MAX_CHARS,
            "the name column is as wide as the longest name, capped"
        );
        assert_eq!(
            widths.wanted(0, &columns[0]),
            80,
            "but it can take spare room up to the longest name"
        );
        assert_eq!(widths.wanted(1, &columns[1]), 11);

        // Only the rows given are measured: "a" alone is narrower than the "Name" header.
        assert_eq!(measure_columns(&snapshot, &[0], 10)[0], 6);
        // A restart (another namespace) lets columns shrink to the rows now measured.
        widths.update(&columns, &[6, 11, 5], true);
        assert_eq!(widths.chars(2, &columns[2]), 5);

        // New columns start over; the name column keeps its minimum.
        let other: Arc<[Column]> = pod_columns()[..1].to_vec().into();
        widths.update(&other, &[5], false);
        assert_eq!(widths.chars(0, &other[0]), NAME_MIN_CHARS);
    }

    #[test]
    fn ready_dot_room_applies_to_cells_not_headers() {
        let columns: Arc<[Column]> = vec![
            col("Name", 0, ColumnRole::Name, ColumnType::String),
            col("Namespace", 0, ColumnRole::Namespace, ColumnType::String),
            col("Ready", 0, ColumnRole::Ready, ColumnType::Other),
        ]
        .into();
        let short = KindSnapshot {
            columns: columns.clone(),
            rows: vec![row("web", "1/1")],
            ..Default::default()
        };
        // "1/1" + 2 for the dot is 5, which fits inside the "Ready" + 2 header (7).
        assert_eq!(measure_columns(&short, &[0], 10)[2], 7);
        let mut widths = ColumnWidths::default();
        widths.update(&columns, &measure_columns(&short, &[0], 10), false);
        assert_eq!(widths.chars(2, &columns[2]), 7);

        // Wide replica counts still add room for the dot.
        let wide = KindSnapshot {
            columns: columns.clone(),
            rows: vec![row("web", "100/100")],
            ..Default::default()
        };
        assert_eq!(measure_columns(&wide, &[0], 10)[2], 9);
    }

    #[test]
    fn only_lists_with_ages_or_times_tick() {
        let columns = pod_columns();
        assert!(has_ticking_columns(&columns));
        assert!(!has_ticking_columns(&columns[..4]));
    }

    // covers UP-20
    #[test]
    fn status_cells_are_toned_by_how_healthy_they_read() {
        use Tone::*;
        let cases = [
            ("Status", "Running", Normal),
            ("Status", "Completed", Muted),
            ("Status", "Pending", Warning),
            ("Status", "ContainerCreating", Warning),
            ("Status", "Terminating", Warning),
            ("Status", "Init:0/2", Warning),
            ("Status", "CrashLoopBackOff", Danger),
            ("Status", "Init:CrashLoopBackOff", Danger),
            ("Status", "Error", Danger),
            ("Status", "ImagePullBackOff", Danger),
            ("Status", "CreateContainerConfigError", Danger),
            ("Status", "OOMKilled", Danger),
            ("Status", "Ready", Normal),
            ("Status", "Ready,SchedulingDisabled", Warning),
            ("Status", "NotReady", Danger),
            ("Status", "Bound", Normal),
            ("Status", "Lost", Danger),
            ("Phase", "Failed", Danger),
            ("Phase", "Succeeded", Muted),
            ("Ready", "2/2", Normal),
            ("Ready", "1/2", Warning),
            ("Ready", "0/1", Warning),
            ("Ready", "0/0", Normal),
            ("Ready", "True", Normal),
            ("Ready", "False", Danger),
            ("Restarts", "0", Normal),
            ("Restarts", "3", Warning),
            ("Restarts", "3 (5m ago)", Warning),
            // Only status-like columns: a name or label that reads "Error" is not colored.
            ("Name", "Error", Normal),
            ("Reason", "BackOff", Normal),
            ("Up-to-date", "1/2", Normal),
        ];
        for (column, text, want) in cases {
            assert_eq!(cell_tone(column, text, false), want, "{column} = {text}");
        }
        // A completed Job pod's 0/1 is expected, not a warning.
        assert_eq!(cell_tone("Ready", "0/1", true), Muted);
    }

    // covers UP-20, UP-22
    #[test]
    fn only_built_in_kinds_get_health_colors_and_finished_rows_are_recognized() {
        assert!(has_health_columns("pods"));
        assert!(has_health_columns("deployments.apps"));
        assert!(!has_health_columns("widgets.example.com"));
        assert!(!has_health_columns("configmaps"));
        let columns = vec![
            col("Name", 0, ColumnRole::Name, ColumnType::String),
            col("Ready", 0, ColumnRole::Value, ColumnType::String),
            col("Status", 0, ColumnRole::Value, ColumnType::String),
        ];
        let row = |status: &'static str| move |i: usize| ["job-x", "0/1", status][i].to_owned();
        assert!(row_finished(&columns, row("Completed")));
        assert!(!row_finished(&columns, row("Running")));
        assert!(!row_finished(&columns, row("Error")));
    }

    /// Namespace (column 1, 170 wide), then Name (column 0, 400 wide), down to their minimums.
    fn identity_gives(name_min: f32, namespace_min: f32) -> [Give; 2] {
        [(1, 170. - namespace_min), (0, 400. - name_min)].map(|(at, by)| Give {
            columns: vec![at],
            by,
        })
    }

    // covers UP-20, UP-23: a long pod name must not push Status out of the list beside an open
    // detail pane.
    #[test]
    fn long_names_give_way_so_the_status_column_stays_in_view() {
        // The real pod columns, in kubectl order.
        let columns = vec![
            col("Name", 0, ColumnRole::Name, ColumnType::String),
            col("Namespace", 0, ColumnRole::Namespace, ColumnType::String),
            col("Ready", 0, ColumnRole::Value, ColumnType::String),
            col("Status", 0, ColumnRole::Value, ColumnType::String),
            col("Restarts", 0, ColumnRole::Value, ColumnType::Integer),
            col("Age", 0, ColumnRole::Age, ColumnType::String),
        ];
        let (name_min, namespace_min) = (118., 84.);
        let squeeze = |drawn: &mut [(usize, f32)], columns: &[Column], room: f32| {
            squeeze_identity(
                drawn,
                columns,
                room,
                &identity_gives(name_min, namespace_min),
            );
        };
        // Name 400, Namespace 170 (local-path-storage), Ready 60, Status 152, Restarts 80, Age 76.
        let widths = [400., 170., 60., 152., 80., 76.];
        let drawn = || -> Vec<(usize, f32)> { widths.iter().copied().enumerate().collect() };
        let status_x = |d: &[(usize, f32)]| d[0].1 + d[1].1 + d[2].1;

        let mut roomy = drawn();
        squeeze(&mut roomy, &columns, 1000.);
        assert_eq!(roomy, drawn(), "nothing changes when everything fits");

        // A little short of the 938 px of every column: only Namespace gives way, and the names
        // stay whole.
        let mut close = drawn();
        squeeze(&mut close, &columns, 900.);
        assert_eq!(
            (close[0].1, close[1].1),
            (400., 132.),
            "Name and Namespace widths at 900 px"
        );

        // Mid-size: Namespace is at its minimum, then Name gives way, so that Age still shows.
        let mut mid = drawn();
        squeeze(&mut mid, &columns, 650.);
        assert_eq!(
            (mid[0].1, mid[1].1),
            (198., 84.),
            "Name and Namespace widths at 650 px"
        );

        // A column that cannot be in view even with the names at their minimum overflows into
        // the scroll instead of shrinking them.
        let mut without = drawn();
        squeeze(&mut without, &columns, 800.);
        let mut tail = drawn();
        tail.push((6, 300.));
        let mut columns_tail = columns.clone();
        columns_tail.push(col("CPU", 0, ColumnRole::CpuUsage, ColumnType::Number));
        squeeze(&mut tail, &columns_tail, 800.);
        assert_eq!(tail[..6], without[..], "a trailing column cuts no name");
        assert_eq!(tail[0].1, 348.);

        // The list's 360 px minimum beside a detail pane: Status starts well inside the list.
        let mut tight = drawn();
        squeeze(&mut tight, &columns, 360.);
        assert_eq!((tight[0].1, tight[1].1), (name_min, namespace_min));
        assert!(
            360. - status_x(&tight) >= 90.,
            "Status starts at {}",
            status_x(&tight)
        );
    }

    // covers UP-20, UP-22, UP-23: Ready, then Namespace, leave only when the columns through
    // Status do not fit, and only when that cannot make two rows look the same.
    #[test]
    fn a_narrow_pane_sheds_ready_then_namespace() {
        let columns = vec![
            col("Name", 0, ColumnRole::Name, ColumnType::String),
            col("Namespace", 0, ColumnRole::Namespace, ColumnType::String),
            col("Ready", 0, ColumnRole::Value, ColumnType::String),
            col("Status", 0, ColumnRole::Value, ColumnType::String),
            col("Restarts", 0, ColumnRole::Value, ColumnType::Integer),
        ];
        let shed = |room: f32, rules: ShedRules, keep: Option<usize>| {
            let mut drawn = vec![(0, 300.), (1, 170.), (2, 76.), (3, 152.), (4, 90.)];
            shed_columns(&mut drawn, &columns, room, 152., 110., rules, |i| {
                Some(i) == keep
            });
            drawn.into_iter().map(|(i, _)| i).collect::<Vec<_>>()
        };
        let pods_in_one = ShedRules {
            ready_repeats_status: true,
            one_namespace: true,
        };
        let pods_in_many = ShedRules {
            one_namespace: false,
            ..pods_in_one
        };
        let custom_in_one = ShedRules {
            ready_repeats_status: false,
            ..pods_in_one
        };
        // 152 + 110 + 76 + 152 = 490 through Status; Restarts may scroll.
        assert_eq!(shed(490., pods_in_one, None), [0, 1, 2, 3, 4]);
        assert_eq!(shed(489., pods_in_one, None), [0, 1, 3, 4], "Ready first");
        assert_eq!(shed(413., pods_in_one, None), [0, 3, 4], "then Namespace");
        assert_eq!(
            shed(300., pods_in_one, Some(2)),
            [0, 2, 3, 4],
            "the sorted column stays"
        );
        assert_eq!(
            shed(300., pods_in_many, None),
            [0, 1, 3, 4],
            "Namespace tells rows apart across namespaces"
        );
        assert_eq!(
            shed(300., custom_in_one, None),
            [0, 2, 3, 4],
            "a custom Ready column stays"
        );
        assert!(ready_repeats_status("pods"));
        assert!(!ready_repeats_status("pods.example.com"));
        assert!(!ready_repeats_status("deployments.apps"));

        // Without a Status column, nothing is shed.
        let deployment = [columns[0].clone(), columns[2].clone()];
        let mut drawn = vec![(0, 300.), (1, 76.)];
        shed_columns(
            &mut drawn,
            &deployment,
            100.,
            152.,
            110.,
            pods_in_one,
            |_| false,
        );
        assert_eq!(drawn.len(), 2);
    }

    #[test]
    fn narrow_layout_keeps_wide_and_usage_columns_at_their_measured_widths() {
        let mut columns = pod_columns();
        columns.insert(3, col("Status", 0, ColumnRole::Value, ColumnType::String));
        columns.extend([
            col("CPU", 0, ColumnRole::CpuUsage, ColumnType::Number),
            col("Memory", 0, ColumnRole::MemoryUsage, ColumnType::Number),
        ]);
        let mut drawn: Vec<_> = visible_columns(&columns, true)
            .into_iter()
            .map(|i| (i, 200.))
            .collect();
        let rules = ShedRules {
            ready_repeats_status: true,
            one_namespace: true,
        };
        shed_columns(&mut drawn, &columns, 100., 152., 110., rules, |_| false);
        let name = Give {
            columns: vec![0],
            by: 48.,
        };
        squeeze_identity(&mut drawn, &columns, 100., &[name]);
        let kept: Vec<_> = drawn
            .iter()
            .map(|&(i, w)| (columns[i].name.as_ref(), w))
            .collect();
        assert_eq!(
            kept,
            [
                ("Name", 152.),
                ("Status", 200.),
                ("Restarts", 200.),
                ("Age", 200.),
                ("IP", 200.),
                ("Node", 200.),
                ("CPU", 200.),
                ("Memory", 200.)
            ]
        );
    }

    // covers UP-20, UP-25, UP-27: a long name must not be cut while the list has room.
    #[test]
    fn spare_width_goes_to_the_name_column_up_to_its_longest_name() {
        let columns = pod_columns()[..5].to_vec();
        let drawn =
            || -> Vec<(usize, f32)> { vec![(0, 200.), (1, 100.), (2, 60.), (3, 80.), (4, 70.)] };
        // 510 drawn in 900: Name grows to what its longest name needs, the rest stays a filler.
        let mut wide = drawn();
        widen_name(&mut wide, &columns, 900., 330.);
        assert_eq!(wide[0].1, 330.);
        assert_eq!(wide[1..], drawn()[1..]);
        // Less room than it wants: it takes all of it.
        let mut some = drawn();
        widen_name(&mut some, &columns, 600., 330.);
        assert_eq!(some[0].1, 290.);
        // No room, or a name that already fits: nothing changes.
        let mut full = drawn();
        widen_name(&mut full, &columns, 500., 330.);
        assert_eq!(full, drawn());
        let mut fits = drawn();
        widen_name(&mut fits, &columns, 900., 150.);
        assert_eq!(fits, drawn());
    }

    // covers UP-23: truncated pod names of one workload must stay distinguishable.
    #[test]
    fn names_are_cut_in_the_middle_keeping_their_distinct_ends() {
        let a = fit_name("podinfo-7b9c8d5f4-abcde", 14).unwrap();
        let b = fit_name("podinfo-7b9c8d5f4-vwxyz", 14).unwrap();
        assert_ne!(a, b);
        assert!(a.ends_with("abcde") && a.contains('…'), "{a}");
        assert_eq!(a.chars().count(), 14);
        assert_eq!(fit_name("api", 14), None);
    }

    impl CellText for String {
        fn from_static(text: &'static str) -> Self {
            text.to_owned()
        }
    }

    fn style(column: &Column, text: &str, width: f32, flags: RowFlags) -> CellStyle<String> {
        CellStyle::of(column, || text.to_owned(), width, flags)
    }

    fn value(name: &str) -> Column {
        col(name, 0, ColumnRole::Value, ColumnType::String)
    }

    const WIDE: f32 = 1_000.;
    const HEALTHY: RowFlags = RowFlags {
        stale: false,
        health: true,
        finished: false,
        masked: false,
    };

    #[test]
    fn only_missing_usage_is_muted() {
        for column in flint_core::table::usage_columns() {
            assert_eq!(style(&column, "—", WIDE, HEALTHY).tone, Tone::Muted);
            assert_eq!(style(&column, "0", WIDE, HEALTHY).tone, Tone::Normal);
        }
        assert_eq!(
            style(&value("Other"), "—", WIDE, HEALTHY).tone,
            Tone::Normal
        );
    }

    #[test]
    fn flint_ready_leaves_health_coloring_to_the_dot() {
        let ready = Column::synthetic("Ready", ColumnType::Other, ColumnRole::Ready);
        assert_eq!(style(&ready, "1/2", WIDE, HEALTHY).tone, Tone::Normal);
        assert_eq!(
            style(&value("Ready"), "1/2", WIDE, HEALTHY).tone,
            Tone::Warning,
        );
    }

    fn token_snapshot(kind: flint_core::KindId, token: &str) -> KindSnapshot {
        KindSnapshot {
            kind,
            columns: vec![
                col("Name", 0, ColumnRole::Name, ColumnType::String),
                value("Token"),
            ]
            .into(),
            rows: vec![Arc::new(Row {
                uid: "u".into(),
                name: "creds".into(),
                namespace: None,
                resource_version: "1".into(),
                generation: None,
                controller_owner: None,
                created: Some(0),
                labels: Box::new([]),
                cells: Box::new([Cell::Name, Cell::Text(token.into())]),
            })],
            ..Default::default()
        }
    }

    #[test]
    fn measured_widths_are_reused_until_snapshot_selection_or_restart_changes() {
        let snapshot = token_snapshot(flint_core::KindId::new("", "configmaps"), "abcdef");
        let none: Vec<String> = Vec::new();
        let calls = std::cell::Cell::new(0);
        let measure_for = |snapshot: &KindSnapshot, namespaces: &[String]| {
            let rows = rows_to_measure(snapshot, namespaces);
            calls.set(calls.get() + 1);
            measure_columns(snapshot, &rows, 0)
        };
        let (first, kept) = measured_widths(None, &snapshot, &none, false, || {
            measure_for(&snapshot, &none)
        });
        assert_eq!(calls.get(), 1);
        // The same version and selection, as after a filter text edit: no measuring.
        let (again, kept) = measured_widths(Some(&kept), &snapshot, &none, false, || {
            measure_for(&snapshot, &none)
        });
        assert_eq!(calls.get(), 1);
        assert_eq!(again, first);
        assert_eq!(
            first,
            measure_columns(&snapshot, &rows_to_measure(&snapshot, &none), 0)
        );

        let mut newer = snapshot.clone();
        newer.version += 1;
        measured_widths(Some(&kept), &newer, &none, false, || {
            measure_for(&newer, &none)
        });
        assert_eq!(calls.get(), 2);
        let other = vec!["a".to_owned()];
        measured_widths(Some(&kept), &snapshot, &other, false, || {
            measure_for(&snapshot, &other)
        });
        assert_eq!(calls.get(), 3);
        measured_widths(Some(&kept), &snapshot, &none, true, || {
            measure_for(&snapshot, &none)
        });
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn a_masked_column_is_as_wide_whatever_its_value() {
        let secrets = flint_core::KindId::new("", "secrets");
        let short = measure_columns(&token_snapshot(secrets.clone(), "x"), &[0], 0);
        let long = measure_columns(&token_snapshot(secrets, &"x".repeat(40)), &[0], 0);
        assert_eq!(short, long);
        assert_eq!(short[1], crate::ui::object::MASK.chars().count());
    }

    #[test]
    fn other_kinds_measure_the_same_column_by_its_value() {
        let long = token_snapshot(flint_core::KindId::pods(), &"x".repeat(40));
        assert_eq!(measure_columns(&long, &[0], 0)[1], 40);
    }

    #[test]
    fn a_masked_cell_never_reads_its_value() {
        let flags = RowFlags {
            masked: true,
            ..RowFlags::default()
        };
        let cell = CellStyle::<String>::of(
            &value("Token"),
            || panic!("a masked value was read"),
            WIDE,
            flags,
        );
        assert_eq!(cell.shown, crate::ui::object::MASK);
        assert_eq!(cell.tooltip, None);
        // Too narrow: the tooltip offers the mask too, not the value.
        let cell = CellStyle::<String>::of(
            &value("Token"),
            || panic!("a masked value was read"),
            20.,
            flags,
        );
        assert_eq!(cell.tooltip.as_deref(), Some(crate::ui::object::MASK));
    }

    #[test]
    fn a_cell_that_is_not_masked_shows_its_value() {
        let cell = style(&value("Type"), "Opaque", WIDE, RowFlags::default());
        assert_eq!(cell.shown, "Opaque");
    }

    #[test]
    fn only_current_rows_of_health_kinds_get_a_tone() {
        let status = value("Status");
        assert_eq!(style(&status, "Error", WIDE, HEALTHY).tone, Tone::Danger);
        let stale = RowFlags {
            stale: true,
            ..HEALTHY
        };
        assert_eq!(style(&status, "Error", WIDE, stale).tone, Tone::Normal);
        let no_health = RowFlags {
            health: false,
            ..HEALTHY
        };
        assert_eq!(style(&status, "Error", WIDE, no_health).tone, Tone::Normal);
    }

    #[test]
    fn a_finished_row_mutes_its_ready_count() {
        let ready = value("Ready");
        assert_eq!(style(&ready, "0/1", WIDE, HEALTHY).tone, Tone::Warning);
        let finished = RowFlags {
            finished: true,
            ..HEALTHY
        };
        assert_eq!(style(&ready, "0/1", WIDE, finished).tone, Tone::Muted);
    }

    #[test]
    fn numeric_columns_are_marked_and_others_are_not() {
        let number = col("Restarts", 0, ColumnRole::Value, ColumnType::Integer);
        assert!(style(&number, "3", WIDE, RowFlags::default()).numeric);
        assert!(!style(&value("Node"), "3", WIDE, RowFlags::default()).numeric);
    }

    #[test]
    fn a_name_is_mono_and_cut_in_the_middle_with_its_full_text_in_the_tooltip() {
        let name = col("Name", 0, ColumnRole::Name, ColumnType::String);
        let long = "podinfo-7b9c8d5f4-abcde";
        let cell = style(&name, long, 16. + 10. * CHAR_WIDTH, RowFlags::default());
        assert!(cell.mono);
        assert!(cell.shown.contains('…'), "{}", cell.shown);
        assert!(cell.shown.ends_with("bcde"), "{}", cell.shown);
        assert_eq!(cell.tooltip.as_deref(), Some(long));
    }

    #[test]
    fn other_cells_keep_their_text_and_truncate_when_drawn() {
        let long = "a-long-node-name";
        let cell = style(&value("Node"), long, 40., RowFlags::default());
        assert!(!cell.mono);
        assert_eq!(cell.shown, long);
        assert_eq!(cell.tooltip.as_deref(), Some(long));
    }

    #[test]
    fn a_cell_has_a_tooltip_only_past_its_exact_fit() {
        let exact = 4. * CHAR_WIDTH + CELL_PADDING;
        let node = value("Node");
        assert_eq!(
            style(&node, "node", exact, RowFlags::default()).tooltip,
            None
        );
        assert!(
            style(&node, "node", exact - 0.5, RowFlags::default())
                .tooltip
                .is_some()
        );
    }

    #[test]
    fn a_cell_narrower_than_its_padding_still_has_a_style() {
        let name = col("Name", 0, ColumnRole::Name, ColumnType::String);
        let cell = style(&name, "podinfo", 4., RowFlags::default());
        assert_eq!(
            cell.shown,
            flint_core::display::middle_truncate("podinfo", 0)
        );
        assert_eq!(cell.tooltip.as_deref(), Some("podinfo"));
    }

    #[test]
    fn a_name_that_fits_is_shown_whole_without_a_tooltip() {
        let name = col("Name", 0, ColumnRole::Name, ColumnType::String);
        let cell = style(&name, "podinfo", WIDE, RowFlags::default());
        assert!(cell.mono);
        assert_eq!(cell.shown, "podinfo");
        assert_eq!(cell.tooltip, None);
    }

    // covers UP-21: the count is within the namespace filter, which the header names.
    #[test]
    fn the_count_matches_the_namespace_filter() {
        let none: [String; 0] = [];
        let demo = ["demo".to_owned()];
        let two = ["demo".to_owned(), "kube-system".to_owned()];
        // All namespaces, no text filter.
        assert_eq!(
            row_count(17, 17, 17, &none, false),
            RowCount {
                text: "17".into(),
                tip: "17 in the cluster".into()
            }
        );
        // One namespace selected: 7 of the cluster's 17 are in it.
        assert_eq!(
            row_count(7, 7, 17, &demo, false),
            RowCount {
                text: "7 of 17".into(),
                tip: "7 in demo\n17 in all namespaces".into()
            }
        );
        // And a text filter: counted against the namespace, not the cluster (was "2 of 17").
        assert_eq!(
            row_count(2, 7, 17, &demo, true),
            RowCount {
                text: "2 of 7".into(),
                tip: "2 match the filter\n7 in demo\n17 in all namespaces".into()
            }
        );
        assert_eq!(
            row_count(3, 9, 17, &two, true).tip,
            "3 match the filter\n9 in 2 namespaces\n17 in all namespaces"
        );
        assert_eq!(row_count(17, 17, 17, &none, true).text, "17 of 17");
        assert_eq!(row_count(7, 7, 17, &demo, true).text, "7 of 7");
        // A text filter on all namespaces.
        assert_eq!(row_count(2, 17, 17, &none, true).text, "2 of 17");
    }

    // covers UP-21
    #[test]
    fn rows_are_counted_within_the_selected_namespaces() {
        let columns: Arc<[Column]> = pod_columns()[..3].to_vec().into();
        let in_ns = |ns: &str, name: &str| {
            let mut r = (*row(name, "1/1")).clone();
            r.namespace = Some(ns.into());
            Arc::new(r)
        };
        let snapshot = KindSnapshot {
            columns,
            namespaced: true,
            rows: vec![
                in_ns("a", "x"),
                in_ns("b", "x"),
                in_ns("b", "y"),
                in_ns("c", "z"),
            ],
            ..Default::default()
        };
        assert_eq!(rows_in_namespaces(&snapshot, &[]), 4);
        assert_eq!(rows_in_namespaces(&snapshot, &["b".into()]), 2);
        assert_eq!(rows_in_namespaces(&snapshot, &["a".into(), "c".into()]), 2);
        assert_eq!(rows_in_namespaces(&snapshot, &["gone".into()]), 0);
        let cluster_scoped = KindSnapshot {
            namespaced: false,
            ..snapshot
        };
        assert_eq!(rows_in_namespaces(&cluster_scoped, &["b".into()]), 4);
    }
}
