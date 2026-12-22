//! The resource list's part of the visible view tree ([`crate::ui::view_state`]).
// module-tests: list_tests.rs

use flint_core::combined::CombinedCell;
use flint_core::redact::{is_masked_column, is_secret_list};
use flint_core::replicas::{Health, ReplicaFacts, Rollout};
use flint_core::table::unix_now;
use flint_core::{ColumnRole, Feed, ListFormat, SyncState};

use gpui_kit::*;

use super::super::object::MASK;
use super::super::view_state::{
    Banner, Focus, Level, ListState, ReadyState, RowState, SortState, error_text, sync_word,
};
use super::combined::{self, CombinedResourceList};
use super::{ResourceList, limited_banner, list_model, problems};

fn ready_state(facts: &ReplicaFacts, health: Health) -> ReadyState {
    ReadyState {
        health: match health {
            Health::Red => "red",
            Health::Amber => "amber",
            Health::Green => "green",
            Health::Grey => "grey",
        },
        rollout: match facts.rollout() {
            Rollout::None => "none",
            Rollout::RollingOut => "rolling out",
            Rollout::Paused => "paused",
            Rollout::Stuck => "stuck",
            Rollout::Partitioned => "partitioned",
            Rollout::OnDelete => "on delete",
        },
    }
}

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "opening a combined list is wired in later")
)]
impl CombinedResourceList {
    /// The list as drawn: the Cluster column first, a row's cells read through its own member,
    /// and a banner per member that is not current.
    pub fn view_state(&self) -> ListState {
        let list = &self.shown.list;
        let columns: Vec<usize> = if self.drawn.is_empty() {
            list_model::drawn_columns(&self.shown.columns, self.show_wide, self.node_pools)
        } else {
            self.drawn.iter().map(|&(col, _)| col).collect()
        };
        let names: Vec<String> = columns
            .iter()
            .map(|&col| list.columns()[col].name.to_string())
            .collect();
        let ready_col = list_model::ready_column(&self.shown.columns);
        let ready_shown = ready_col.is_some_and(|col| columns.contains(&col));
        let now = unix_now();
        // A covered list that changed has no rows to report until it computes them again.
        let out_of_date = self.out_of_date();
        let rows = self
            .view
            .rows()
            .iter()
            .take(if out_of_date { 0 } else { ListState::ROW_LIMIT })
            .filter_map(|&at| {
                let info = list.row_info(at)?;
                let id = list.row_id(at)?;
                let ready = ready_col.and_then(|col| list.ready_facts(at, col));
                let health = ready.map(ReplicaFacts::health);
                let cells: Vec<String> = columns
                    .iter()
                    .map(|&col| match self.shown.cell(at, col, now) {
                        CombinedCell::Cluster { name, .. } => name.to_owned(),
                        CombinedCell::Value(text) => text.into_owned(),
                        CombinedCell::Blank => String::new(),
                        CombinedCell::Masked => MASK.to_owned(),
                    })
                    .collect();
                Some(RowState {
                    id: combined::row_id(&id.cluster, &id.uid),
                    namespace: info.namespace.map(str::to_owned),
                    name: info.name.to_owned(),
                    selected: self.selected.as_ref() == Some(&id),
                    dimmed: health == Some(Health::Grey),
                    ready: ready
                        .zip(health)
                        .filter(|_| ready_shown)
                        .map(|(facts, health)| ready_state(facts, health)),
                    // Reversed so the first of two equal headers wins: Flint's Cluster column
                    // over a server column also named Cluster.
                    cells_by_column: by_header(columns.iter().zip(&names).zip(&cells).rev().map(
                        |((&col, name), cell)| {
                            let ready = list.columns()[col].role == Some(ColumnRole::Ready);
                            (name.clone(), cell.clone(), ready)
                        },
                    )),
                    cells,
                })
            })
            .collect();
        let members = list.members();
        let feed = |i: usize| self.shown.feeds[i] == Feed::Poll;
        let sync = members
            .iter()
            .enumerate()
            .find(|(_, m)| !m.state().is_current())
            .or(members.iter().enumerate().next())
            .map_or("not watched", |(i, m)| sync_word(m.state(), feed(i)));
        let banners = members
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.state().is_current())
            .map(|(i, m)| {
                let level = match m.state() {
                    SyncState::Failed { .. } => Level::Danger,
                    SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. } => {
                        Level::Warning
                    }
                    _ => Level::Muted,
                };
                Banner::new(
                    &format!("list-member-{}", m.cluster()),
                    level,
                    format!("{}: {}", m.display_name(), sync_word(m.state(), feed(i))),
                )
            })
            .chain(
                self.problems_note()
                    .map(|text| Banner::new(problems::UNCHECKED_BANNER, Level::Warning, text)),
            )
            .chain(
                self.shown
                    .usage
                    .hint
                    .as_ref()
                    .map(|hint| Banner::new("list-usage-hint", Level::Muted, hint.clone())),
            )
            .chain(self.objects_label().map(|label| {
                Banner::new(
                    "combined-objects-note",
                    Level::Info,
                    format!("Showing only {label}"),
                )
            }))
            .chain(members.iter().enumerate().filter_map(|(i, m)| {
                let limit = self.shown.coverage[i].limit.as_ref()?;
                Some(Banner::new(
                    &format!("list-limited-{}", m.cluster()),
                    Level::Info,
                    format!(
                        "{}: {}",
                        m.display_name(),
                        combined::limit_detail(&self.label, limit)
                    ),
                ))
            }))
            .collect();
        ListState {
            kind: self
                .shown
                .kind
                .as_ref()
                .map_or_else(String::new, ToString::to_string),
            label: self.label.clone(),
            sync,
            total: self.shown.total_rows(),
            shown: if out_of_date { 0 } else { self.view.matched() },
            count: self.count(),
            columns: names,
            rows,
            rows_truncated: !out_of_date && self.view.rows().len() > ListState::ROW_LIMIT,
            filter: self.query.text.clone(),
            sort: self.applied_sort.as_ref().and_then(|sort| {
                let col = list.column_index(&sort.column)?;
                Some(SortState {
                    column: list.columns()[col].name.to_string(),
                    descending: sort.descending,
                })
            }),
            wide: self.show_wide,
            show_old_revisions: None,
            old_revisions_hidden: None,
            problems_only: self.problems.is_on(),
            placeholder: self.empty_state().filter(|_| !out_of_date).map_or(
                out_of_date.then_some("loading"),
                |empty| {
                    Some(match empty {
                        list_model::combined::EmptyState::Loading => "loading",
                        list_model::combined::EmptyState::NoRows
                        | list_model::combined::EmptyState::NoRowsListed => "empty",
                        list_model::combined::EmptyState::NoMatch => "no_match",
                        list_model::combined::EmptyState::NoMatchInPart => "no_match_in_part",
                        list_model::combined::EmptyState::Unresolved => "failed",
                    })
                },
            ),
            banners,
        }
    }
}

impl ResourceList {
    /// The sort in effect, if its column is in the snapshot drawn: its header and direction.
    fn sort_shown(&self) -> Option<(&str, bool)> {
        let col = self.drawn_sort_column()?;
        let descending = self.query.sort.as_ref()?.descending;
        Some((&self.shown_columns[col].name, descending))
    }

    /// The list as drawn: the columns on screen, the rows passing the filters (in order), and
    /// what replaces or tops them.
    pub fn view_state(&self) -> ListState {
        let snapshot = &self.shown;
        let shown_columns = &self.shown_columns;
        let columns: Vec<usize> = if self.drawn.is_empty() {
            list_model::drawn_columns(shown_columns, self.show_wide, self.node_pools)
        } else {
            self.drawn.iter().map(|&(col, _)| col).collect()
        };
        let secrets = is_secret_list(self.kind.as_str());
        let ready_col = list_model::ready_column(shown_columns)
            .filter(|&col| !is_masked_column(secrets, shown_columns, col));
        let ready_shown = ready_col.is_some_and(|col| columns.contains(&col));
        let selected = self.selected.as_ref().map(|s| &*s.uid);
        let now = unix_now();
        let rows = self
            .rows
            .iter()
            .take(ListState::ROW_LIMIT)
            .map(|&i| {
                let row = &snapshot.rows[i as usize];
                let ready = ready_col.and_then(|col| list_model::ready_facts(row, col));
                let health = ready.map(ReplicaFacts::health);
                let cells: Vec<String> = columns
                    .iter()
                    .map(|&col| {
                        if is_masked_column(secrets, shown_columns, col) {
                            MASK.to_owned()
                        } else {
                            self.shown_cell(i as usize, col, now).to_string()
                        }
                    })
                    .collect();
                RowState {
                    id: format!("row-{}", row.uid),
                    namespace: row.namespace.as_deref().map(str::to_owned),
                    name: row.name.to_string(),
                    selected: selected == Some(&*row.uid),
                    dimmed: self.old_revisions.dims(row) || health == Some(Health::Grey),
                    ready: ready
                        .zip(health)
                        .filter(|_| ready_shown)
                        .map(|(facts, health)| ready_state(facts, health)),
                    cells_by_column: by_header(columns.iter().zip(&cells).map(|(&col, cell)| {
                        let column = &shown_columns[col];
                        (
                            column.name.to_string(),
                            cell.clone(),
                            column.role == ColumnRole::Ready,
                        )
                    })),
                    cells,
                }
            })
            .collect();
        ListState {
            kind: self.kind.to_string(),
            label: self.label.clone(),
            sync: sync_word(self.displayed_sync(), self.shown.feed == Feed::Poll),
            total: snapshot.rows.len(),
            shown: self.rows.len(),
            count: self.row_count().text,
            columns: columns
                .iter()
                .map(|&col| shown_columns[col].name.to_string())
                .collect(),
            rows,
            rows_truncated: self.rows.len() > ListState::ROW_LIMIT,
            filter: self.query.text.clone(),
            sort: self.sort_shown().map(|(column, descending)| SortState {
                column: column.to_owned(),
                descending,
            }),
            wide: self.show_wide,
            show_old_revisions: self
                .has_old_revision_toggle()
                .then_some(self.show_old_revisions),
            old_revisions_hidden: (self.old_revisions.hidden_in_scope > 0 && !self.is_stale())
                .then_some(self.old_revisions.hidden_in_scope),
            problems_only: self.problems.is_on(),
            placeholder: self.placeholder_kind(),
            banners: self.banner_states(),
        }
    }

    /// Whether focus is on the rows or in the text filter.
    pub fn focus_in(&self, window: &Window, cx: &App) -> Option<Focus> {
        if self.focus.is_focused(window) {
            Some(Focus::List)
        } else if self.filter.focus_handle(cx).is_focused(window) {
            Some(Focus::ListFilter)
        } else {
            None
        }
    }

    /// Which message replaces the rows; the same cases as `placeholder`.
    fn placeholder_kind(&self) -> Option<&'static str> {
        let snapshot = &self.shown;
        if self.is_stale() {
            return Some("loading");
        }
        match self.displayed_sync() {
            SyncState::Idle | SyncState::Loading if snapshot.rows.is_empty() => Some("loading"),
            SyncState::Unavailable => Some("unavailable"),
            s if snapshot.rows.is_empty() && s.is_checking_access() => Some("checking_access"),
            s if snapshot.rows.is_empty() && s.is_no_access() => Some("no_access"),
            SyncState::Failed { .. } if snapshot.rows.is_empty() => Some("failed"),
            SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. }
                if snapshot.rows.is_empty() =>
            {
                Some("reconnecting")
            }
            _ if self.restoring_filter => Some("loading"),
            _ if self.rows.is_empty() => {
                let filtered = !self.query.text.trim().is_empty()
                    || (snapshot.namespaced && !self.query.namespaces.is_empty())
                    || self.problems.is_checked(&self.kind, &self.cluster);
                Some(if !snapshot.rows.is_empty() && filtered {
                    "no_match"
                } else {
                    "empty"
                })
            }
            _ => None,
        }
    }

    /// The banners over the rows; the same cases as `banners`.
    fn banner_states(&self) -> Vec<Banner> {
        let snapshot = &self.shown;
        let mut banners = Vec::new();
        if let Some(text) = self.missing_text() {
            banners.push(Banner::new("list-missing", Level::Warning, text));
        }
        if let Some(text) = self.filtered_out_text() {
            banners.push(Banner::new("list-filtered-out", Level::Info, text));
        }
        if let Some(hint) = self.usage.hint() {
            banners.push(Banner::new("list-usage-hint", Level::Muted, hint));
        }
        if let Some(text) = self.problems_note() {
            banners.push(Banner::new(
                problems::UNCHECKED_BANNER,
                Level::Warning,
                text,
            ));
        }
        if let Some(text) = self
            .sync_snapshot()
            .limited_to
            .as_ref()
            .and_then(|limit| limited_banner(&self.label, limit))
        {
            banners.push(Banner::new("list-limited", Level::Info, text));
        }
        let has_rows = !snapshot.rows.is_empty();
        let state = match self.displayed_sync() {
            s @ SyncState::RetryingRefusal { .. } if s.is_checking_access() && !has_rows => None,
            s @ SyncState::RetryingRefusal { error, .. } if s.is_checking_access() => Some((
                Level::Muted,
                format!("Checking access: {}", error_text(error)),
            )),
            s @ SyncState::Failed { error, .. } if s.is_no_access() && has_rows => {
                Some((Level::Muted, format!("No access: {}", error_text(error))))
            }
            SyncState::Reconnecting { error: Some(e) }
            | SyncState::RetryingRefusal { error: e, .. } => {
                Some((Level::Warning, format!("Reconnecting: {}", error_text(e))))
            }
            SyncState::Reconnecting { error: None } => {
                Some((Level::Warning, "Reconnecting".to_owned()))
            }
            SyncState::Failed { error, .. } if !snapshot.rows.is_empty() => {
                Some((Level::Danger, format!("Failed: {}", error_text(error))))
            }
            _ if snapshot.format == ListFormat::Fallback => Some((
                Level::Muted,
                "No table: name, namespace and age only".to_owned(),
            )),
            _ => None,
        };
        if let Some((level, text)) = state {
            banners.push(Banner::new("list-banner", level, text));
        }
        banners
    }
}

/// The cells by header. Of two columns with one header the later wins, except that Flint's Ready
/// always wins over a server column of the same name.
pub(super) fn by_header(
    entries: impl Iterator<Item = (String, String, bool)>,
) -> std::collections::BTreeMap<String, String> {
    let mut entries: Vec<_> = entries.collect();
    entries.sort_by_key(|&(_, _, ready)| ready);
    entries
        .into_iter()
        .map(|(name, cell, _)| (name, cell))
        .collect()
}
