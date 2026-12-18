//! Namespace filter, text filter and sort over a snapshot, for list views. Pure functions; run
//! them off the UI thread with [`crate::CoreHandle::compute_view`].

use std::cmp::Ordering;

use crate::gitops::ROW_MANAGER_KEY;
use crate::karpenter_protect::ROW_PROTECTED_KEY;
use crate::problems::{StatusHealth, status_health};
use crate::redact::{is_masked_column, is_secret_list};
use crate::replicas::ReplicaFacts;
use crate::store::KindSnapshot;
use crate::table::{Cell, Row};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewQuery {
    /// Only rows in these namespaces. Empty means all namespaces. Ignored for cluster-scoped
    /// kinds.
    pub namespaces: Vec<String>,
    /// Case-insensitive substring of the name, namespace, any cell text, a `key=value` label, or
    /// `managed by <manager>` (so `managed` finds every object GitOps or a Helm release manages,
    /// `argo`, `flux` or `helm release` those of one). A Secret's masked columns and its manager are not searched.
    pub text: String,
    pub sort: Option<SortBy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortBy {
    /// Index into [`KindSnapshot::columns`]. Columns can change between snapshots (an edited
    /// CRD); look the index up again by name when [`KindSnapshot::columns`] is a different
    /// `Arc` than before.
    pub column: usize,
    pub descending: bool,
}

/// Indexes into `snapshot.rows` of the rows that pass `query`, in display order. Rows that tie
/// on the sort column keep snapshot order (namespace, then name). `now` is Unix seconds. A
/// Secret's masked columns affect neither: sorting on one keeps snapshot order.
pub fn compute(snapshot: &KindSnapshot, query: &ViewQuery, now: i64) -> Vec<u32> {
    let mut picked: Vec<u32> = if query.namespaces.is_empty() || !snapshot.namespaced {
        (0..snapshot.rows.len() as u32).collect()
    } else {
        let mut ranges: Vec<_> = query
            .namespaces
            .iter()
            .map(|n| snapshot.namespace_range(n))
            .collect();
        ranges.sort_by_key(|r| r.start);
        ranges.dedup();
        ranges.into_iter().flatten().map(|i| i as u32).collect()
    };
    let secret = is_secret_list(snapshot.kind.as_str());
    // A cell with no declared column has no name to allow, so a Secret's stays hidden.
    let masked = |column: usize| is_masked_column(secret, &snapshot.columns, column);
    if !query.text.trim().is_empty() {
        let matches = text_filter(snapshot, &query.text, now);
        picked.retain(|&i| matches(&snapshot.rows[i as usize]));
    }
    if let Some(sort) = query
        .sort
        .filter(|s| s.column < snapshot.columns.len() && !masked(s.column))
    {
        let is_status = snapshot.columns[sort.column].is_status();
        let key =
            |i: u32| SortKey::of_cell(&snapshot.rows[i as usize], sort.column, now, is_status);
        picked.sort_by(|&a, &b| {
            let ord = key(a).compare(&key(b), false);
            if sort.descending { ord.reverse() } else { ord }
        });
    }
    picked
}

/// The list's text matcher, also used to check whether an individual row can be selected.
pub fn text_filter<'a>(
    snapshot: &'a KindSnapshot,
    text: &str,
    now: i64,
) -> impl Fn(&Row) -> bool + 'a {
    let needle = text.trim().to_ascii_lowercase();
    let secret = is_secret_list(snapshot.kind.as_str());
    move |row| {
        needle.is_empty()
            || matches_text(row, &needle, now, |i| {
                is_masked_column(secret, &snapshot.columns, i)
            })
            || (!secret && matches_manager(row, &needle))
    }
}

fn matches_text(row: &Row, needle: &str, now: i64, masked: impl Fn(usize) -> bool) -> bool {
    if contains_ignore_case(&row.name, needle)
        || row
            .namespace
            .as_deref()
            .is_some_and(|n| contains_ignore_case(n, needle))
    {
        return true;
    }
    for (i, cell) in row.cells.iter().enumerate() {
        if masked(i) {
            continue;
        }
        let hit = match cell {
            Cell::Text(s) => contains_ignore_case(s, needle),
            Cell::Int(_) | Cell::Float(_) | Cell::Bool(_) | Cell::Replicas(_) => {
                contains_ignore_case(&row.cell_text(i, now), needle)
            }
            _ => false,
        };
        if hit {
            return true;
        }
    }
    row.labels
        .iter()
        .filter(|(k, _)| &**k != ROW_MANAGER_KEY && &**k != ROW_PROTECTED_KEY)
        .any(|(k, v)| contains_ignore_case(&format!("{k}={v}"), needle))
}

/// Whether the row's manager (GitOps or a Helm release), read as `managed by <manager>`, holds `needle`.
fn matches_manager(row: &Row, needle: &str) -> bool {
    row.managed_by()
        .is_some_and(|manager| contains_ignore_case(&format!("managed by {manager}"), needle))
}

/// Whether `haystack` contains `needle` (already lowercase), ignoring ASCII case.
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len())
        .any(|w| w.iter().zip(n).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

/// Orders two rows by one column: numbers numerically, ages and times by age (youngest first),
/// text with embedded numbers compared as numbers ("pod-9" before "pod-10"). Empty cells last.
pub fn compare_cells<'r>(a: &'r Row, b: &'r Row, column: usize, now: i64) -> Ordering {
    SortKey::of_cell(a, column, now, false).compare(&SortKey::of_cell(b, column, now, false), false)
}

/// One cell reduced to what sorting compares. Integers stay exact, so values above 2^53 keep
/// their order.
pub(crate) enum SortKey<'a> {
    Empty,
    Int(i64),
    Float(f64),
    Replicas(&'a ReplicaFacts),
    Health(StatusHealth),
    Text(&'a str),
}

impl<'a> SortKey<'a> {
    /// The key of `row`'s cell at `column`; a missing column sorts as empty.
    pub(crate) fn of_cell(row: &'a Row, column: usize, now: i64, is_status: bool) -> Self {
        match row.cells.get(column) {
            None | Some(Cell::Null) => SortKey::Empty,
            Some(Cell::Name) => SortKey::Text(&row.name),
            Some(Cell::Namespace) => row
                .namespace
                .as_deref()
                .map_or(SortKey::Empty, SortKey::Text),
            Some(Cell::Age) => row.created.map_or(SortKey::Empty, |created| {
                SortKey::Int(now.saturating_sub(created))
            }),
            Some(Cell::Time(t)) => SortKey::Int(now.saturating_sub(*t)),
            Some(Cell::Int(i)) => SortKey::Int(*i),
            Some(Cell::Replicas(facts)) => SortKey::Replicas(facts),
            Some(Cell::Float(f)) => SortKey::Float(*f),
            Some(Cell::Bool(b)) => SortKey::Int(i64::from(*b)),
            Some(Cell::Text(s)) if s.is_empty() || &**s == "<none>" => SortKey::Empty,
            Some(Cell::Text(s)) if is_status => match status_health(s) {
                StatusHealth::Unrecognized => SortKey::Text(s),
                StatusHealth::Finished => SortKey::Health(StatusHealth::Healthy),
                health => SortKey::Health(health),
            },
            Some(Cell::Text(s)) => SortKey::Text(s),
        }
    }

    pub(crate) fn compare(&self, other: &Self, descending: bool) -> Ordering {
        let ord = match (self, other) {
            (SortKey::Empty, SortKey::Empty) => return Ordering::Equal,
            (SortKey::Empty, _) => return Ordering::Greater,
            (_, SortKey::Empty) => return Ordering::Less,
            (SortKey::Int(x), SortKey::Int(y)) => x.cmp(y),
            (SortKey::Float(x), SortKey::Float(y)) => x.total_cmp(y),
            (SortKey::Int(x), SortKey::Float(y)) => compare_int_float(*x, *y),
            (SortKey::Float(x), SortKey::Int(y)) => compare_int_float(*y, *x).reverse(),
            (SortKey::Replicas(x), SortKey::Replicas(y)) => x.sort_cmp(y),
            (SortKey::Replicas(_), SortKey::Int(_) | SortKey::Float(_)) => Ordering::Less,
            (SortKey::Int(_) | SortKey::Float(_), SortKey::Replicas(_)) => Ordering::Greater,
            (SortKey::Text(x), SortKey::Text(y)) => natural_cmp(x, y),
            (SortKey::Text(_), _) => Ordering::Greater,
            (_, SortKey::Text(_)) => Ordering::Less,
            (SortKey::Health(x), SortKey::Health(y)) => x.cmp(y),
            (SortKey::Health(_), _) => Ordering::Greater,
            (_, SortKey::Health(_)) => Ordering::Less,
        };
        if descending { ord.reverse() } else { ord }
    }
}

/// Compares exactly, with no rounding of `int`. Agrees with [`f64::total_cmp`] so that sorting
/// sees one total order: a negative NaN is below every integer, a positive NaN above, and `-0.0`
/// just below the integer 0.
pub(crate) fn compare_int_float(int: i64, float: f64) -> Ordering {
    /// 2^63, the first float above every `i64`.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if float.is_nan() {
        return if float.is_sign_negative() {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    if float >= LIMIT {
        return Ordering::Less;
    }
    if float < -LIMIT {
        return Ordering::Greater;
    }
    let whole = float.trunc();
    int.cmp(&(whole as i64)).then_with(|| {
        let fraction = float - whole;
        if fraction > 0.0 {
            Ordering::Less
        } else if fraction < 0.0 || (float == 0.0 && float.is_sign_negative()) {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    })
}

/// Compares text with runs of digits compared by value, ignoring ASCII case.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let da = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let db = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (na, nb) = (trim_zeros(&a[..da]), trim_zeros(&b[..db]));
                let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[da..];
                b = &b[db..];
            }
            (Some(x), Some(y)) => {
                let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let start = digits
        .iter()
        .position(|&d| d != b'0')
        .unwrap_or(digits.len());
    &digits[start..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{Column, ColumnRole, ColumnType};
    use std::sync::Arc;

    fn row(ns: &str, name: &str, status: &str, restarts: i64, created: i64) -> Arc<Row> {
        Arc::new(Row {
            uid: format!("{ns}/{name}").into(),
            name: name.into(),
            namespace: Some(ns.into()),
            resource_version: "1".into(),
            generation: None,
            controller_owner: None,
            created: Some(created),
            labels: vec![(Arc::from("app"), Arc::from("web"))].into(),
            cells: vec![
                Cell::Name,
                Cell::Namespace,
                Cell::Text(status.into()),
                Cell::Int(restarts),
                Cell::Age,
            ]
            .into(),
        })
    }

    fn snapshot() -> KindSnapshot {
        let col = |n: &str, role| Column {
            name: n.into(),
            ty: ColumnType::String,
            format: "".into(),
            description: "".into(),
            priority: 0,
            role,
        };
        KindSnapshot {
            namespaced: true,
            columns: vec![
                col("Name", ColumnRole::Name),
                col("Namespace", ColumnRole::Namespace),
                col("Status", ColumnRole::Value),
                col("Restarts", ColumnRole::Value),
                col("Age", ColumnRole::Age),
            ]
            .into(),
            rows: vec![
                row("a", "pod-10", "Running", 2, 100),
                row("a", "pod-9", "Pending", 10, 300),
                row("b", "db-0", "Running", 0, 200),
                row("c", "x", "CrashLoopBackOff", 7, 50),
            ],
            ..Default::default()
        }
    }

    fn names(s: &KindSnapshot, idx: &[u32]) -> Vec<String> {
        idx.iter()
            .map(|&i| s.rows[i as usize].name.to_string())
            .collect()
    }

    #[test]
    fn a_row_s_protection_marker_is_not_matched_as_a_label() {
        let mut protected = (*row("a", "node-1", "Ready", 0, 100)).clone();
        protected.labels = vec![
            (Arc::from("app"), Arc::from("web")),
            (Arc::from(ROW_PROTECTED_KEY), Arc::from("true")),
        ]
        .into();
        assert!(matches_text(&protected, "app=web", 0, |_| false));
        assert!(!matches_text(&protected, "karpenter-protected", 0, |_| {
            false
        }));
    }

    #[test]
    fn ready_cells_sort_by_health_and_share_and_match_their_display_text() {
        use crate::replicas::{ReplicaFacts, ReplicaKind};

        let rows = [
            ("a-green", 3, 3, None),
            ("b-grey", 0, 0, None),
            ("c-amber-half", 1, 2, None),
            ("d-red", 0, 2, None),
            ("e-amber-quarter", 1, 4, None),
            ("f-starting", 0, 3, Some(0)),
            ("g-grey", 0, 0, None),
        ]
        .into_iter()
        .map(|(name, ready, desired, updated)| {
            let mut item = row("demo", name, "", 0, 0);
            let facts = ReplicaFacts {
                updated,
                ..ReplicaFacts::from_cells(ReplicaKind::Deployment, ready, desired, desired)
            };
            Arc::make_mut(&mut item).cells[2] = Cell::Replicas(Box::new(facts));
            item
        })
        .collect();
        let mut snapshot = snapshot();
        snapshot.rows = rows;
        Arc::make_mut(&mut snapshot.columns)[2] =
            Column::synthetic("Ready", ColumnType::Other, ColumnRole::Ready);
        let mut query = ViewQuery {
            sort: Some(SortBy {
                column: 2,
                descending: false,
            }),
            ..Default::default()
        };
        assert_eq!(
            names(&snapshot, &compute(&snapshot, &query, 0)),
            [
                "d-red",
                "f-starting",
                "e-amber-quarter",
                "c-amber-half",
                "a-green",
                "b-grey",
                "g-grey"
            ]
        );
        query.sort.as_mut().unwrap().descending = true;
        assert_eq!(
            names(&snapshot, &compute(&snapshot, &query, 0)),
            [
                "b-grey",
                "g-grey",
                "a-green",
                "c-amber-half",
                "e-amber-quarter",
                "f-starting",
                "d-red"
            ]
        );
        query.text = "0/3 ↻ ROLLING OUT".into();
        assert_eq!(
            names(&snapshot, &compute(&snapshot, &query, 0)),
            ["f-starting"]
        );
    }

    /// A list of `kind` with a `Token` printer column holding `values`, one row each, plus a cell
    /// past the declared columns.
    fn with_tokens(kind: crate::KindId, values: [&str; 3]) -> KindSnapshot {
        let col = |n: &str, role| Column {
            name: n.into(),
            ty: ColumnType::String,
            format: "".into(),
            description: "".into(),
            priority: 0,
            role,
        };
        let rows = ["a", "b", "c"]
            .into_iter()
            .zip(values)
            .map(|(name, value)| {
                Arc::new(Row {
                    uid: name.into(),
                    name: name.into(),
                    namespace: Some("ns".into()),
                    resource_version: "1".into(),
                    generation: None,
                    controller_owner: None,
                    created: Some(0),
                    labels: Box::new([]),
                    cells: vec![
                        Cell::Name,
                        Cell::Text("Opaque".into()),
                        Cell::Text(value.into()),
                        Cell::Text(format!("extra-{value}").into()),
                    ]
                    .into(),
                })
            })
            .collect();
        KindSnapshot {
            kind,
            namespaced: true,
            columns: vec![
                col("Name", ColumnRole::Name),
                col("Type", ColumnRole::Value),
                col("Token", ColumnRole::Value),
            ]
            .into(),
            rows,
            ..Default::default()
        }
    }

    fn secrets(values: [&str; 3]) -> KindSnapshot {
        with_tokens(crate::KindId::new("", "secrets"), values)
    }

    fn text(s: &KindSnapshot, needle: &str) -> Vec<String> {
        let query = ViewQuery {
            text: needle.into(),
            ..Default::default()
        };
        names(s, &compute(s, &query, 0))
    }

    fn sorted(s: &KindSnapshot, column: usize, descending: bool) -> Vec<String> {
        let query = ViewQuery {
            sort: Some(SortBy { column, descending }),
            ..Default::default()
        };
        names(s, &compute(s, &query, 0))
    }

    // covers UP-21: filtering must not reveal a masked Secret value one character at a time.
    #[test]
    fn a_text_filter_never_matches_a_masked_secret_value() {
        let s = secrets(["hunter2", "swordfish", "letmein"]);
        for needle in ["h", "hunter", "hunter2", "extra-hunter2"] {
            assert!(text(&s, needle).is_empty(), "{needle} matched");
        }
        // What the list shows still matches.
        assert_eq!(text(&s, "b"), ["b"]);
        assert_eq!(text(&s, "opaque"), ["a", "b", "c"]);
    }

    /// A Secret list with the standard columns, then one more column under each safe header.
    fn with_repeated_headers(values: [&str; 3]) -> KindSnapshot {
        let col = |n: &str, role| Column {
            name: n.into(),
            ty: ColumnType::String,
            format: "".into(),
            description: "".into(),
            priority: 0,
            role,
        };
        let rows = ["a", "b", "c"]
            .into_iter()
            .zip(values)
            .map(|(name, value)| {
                Arc::new(Row {
                    uid: name.into(),
                    name: name.into(),
                    namespace: Some("ns".into()),
                    resource_version: "1".into(),
                    generation: None,
                    controller_owner: None,
                    created: Some(0),
                    labels: Box::new([]),
                    cells: vec![
                        Cell::Name,
                        Cell::Namespace,
                        Cell::Text("Opaque".into()),
                        Cell::Int(1),
                        Cell::Age,
                        Cell::Text(format!("raw-name-{value}").into()),
                        Cell::Text(format!("raw-namespace-{value}").into()),
                        Cell::Text(format!("raw-type-{value}").into()),
                        Cell::Text(format!("raw-data-{value}").into()),
                        Cell::Age,
                    ]
                    .into(),
                })
            })
            .collect();
        KindSnapshot {
            kind: crate::KindId::new("", "secrets"),
            namespaced: true,
            columns: vec![
                col("Name", ColumnRole::Name),
                col("Namespace", ColumnRole::Namespace),
                col("Type", ColumnRole::Value),
                col("Data", ColumnRole::Value),
                col("Age", ColumnRole::Age),
                col("Name", ColumnRole::Value),
                col("Namespace", ColumnRole::Value),
                col("Type", ColumnRole::Value),
                col("Data", ColumnRole::Value),
                col("Age", ColumnRole::Age),
            ]
            .into(),
            rows,
            ..Default::default()
        }
    }

    // covers UP-21: a column is not safe because of its header alone.
    #[test]
    fn a_repeated_safe_header_is_not_searched_or_sorted() {
        let s = with_repeated_headers(["x1", "x2", "x3"]);
        for needle in ["raw-name", "raw-namespace", "raw-type", "raw-data", "x2"] {
            assert!(text(&s, needle).is_empty(), "{needle} matched");
        }
        // Type and Data are ambiguous once repeated, so neither copy is searched.
        assert!(text(&s, "opaque").is_empty());
        let reversed = with_repeated_headers(["x3", "x2", "x1"]);
        for column in [2, 3, 5, 6, 7, 8] {
            assert_eq!(sorted(&s, column, true), ["a", "b", "c"], "{column}");
            assert_eq!(
                sorted(&reversed, column, false),
                ["a", "b", "c"],
                "{column}"
            );
        }
        // The object's own identity still matches and sorts.
        assert_eq!(text(&s, "b"), ["b"]);
        assert_eq!(sorted(&s, 0, true), ["c", "b", "a"]);
    }

    // covers UP-21
    #[test]
    fn sorting_on_a_masked_secret_column_ignores_its_values() {
        let ascending = secrets(["a-value", "b-value", "c-value"]);
        let reversed = secrets(["c-value", "b-value", "a-value"]);
        for descending in [false, true] {
            assert_eq!(sorted(&ascending, 2, descending), ["a", "b", "c"]);
            assert_eq!(sorted(&reversed, 2, descending), ["a", "b", "c"]);
        }
        // A shown column still sorts.
        assert_eq!(sorted(&ascending, 0, true), ["c", "b", "a"]);
    }

    // covers UP-21: only the core Secret kind is masked.
    #[test]
    fn other_kinds_filter_and_sort_on_the_same_column() {
        for kind in [
            crate::KindId::pods(),
            crate::KindId::new("example.com", "secrets"),
        ] {
            let s = with_tokens(kind, ["c-value", "b-value", "a-value"]);
            assert_eq!(text(&s, "b-value"), ["b"]);
            assert_eq!(text(&s, "extra-a-value"), ["c"]);
            assert_eq!(sorted(&s, 2, false), ["c", "b", "a"]);
        }
    }

    // covers UP-21
    #[test]
    fn filters_by_namespace_and_text() {
        let s = snapshot();
        let q = ViewQuery {
            namespaces: vec!["c".into(), "a".into()],
            ..Default::default()
        };
        assert_eq!(names(&s, &compute(&s, &q, 1000)), ["pod-10", "pod-9", "x"]);
        let q = ViewQuery {
            text: "RUNNING".into(),
            ..Default::default()
        };
        assert_eq!(names(&s, &compute(&s, &q, 1000)), ["pod-10", "db-0"]);
        let q = ViewQuery {
            text: "app=web".into(),
            namespaces: vec!["b".into()],
            ..Default::default()
        };
        assert_eq!(names(&s, &compute(&s, &q, 1000)), ["db-0"]);
        let q = ViewQuery {
            text: "10".into(),
            ..Default::default()
        };
        assert_eq!(
            names(&s, &compute(&s, &q, 1000)),
            ["pod-10", "pod-9"],
            "pod-9 has 10 restarts"
        );
    }

    #[test]
    fn ages_with_the_same_list_text_sort_by_seconds() {
        let mut s = snapshot();
        s.rows = vec![
            row("a", "older", "Running", 0, -555),
            row("a", "younger", "Running", 0, -540),
        ];
        assert!(s.rows.iter().all(|row| row.cell_text(4, 0) == "9m"));
        assert_eq!(sorted(&s, 4, false), ["younger", "older"]);
        assert_eq!(sorted(&s, 4, true), ["older", "younger"]);
    }

    // covers UP-21
    #[test]
    fn sorts_by_typed_columns() {
        let s = snapshot();
        let sorted = |column, descending| {
            let q = ViewQuery {
                sort: Some(SortBy { column, descending }),
                ..Default::default()
            };
            names(&s, &compute(&s, &q, 1000))
        };
        assert_eq!(
            sorted(0, false),
            ["db-0", "pod-9", "pod-10", "x"],
            "natural order"
        );
        assert_eq!(
            sorted(3, true),
            ["pod-9", "x", "pod-10", "db-0"],
            "restarts numeric"
        );
        assert_eq!(
            sorted(4, false),
            ["pod-9", "db-0", "pod-10", "x"],
            "youngest first"
        );
        // Ties keep namespace/name order.
        assert_eq!(sorted(2, false), ["x", "pod-9", "pod-10", "db-0"]);
    }

    #[test]
    fn status_sorts_by_health_with_stable_tiers_and_natural_custom_statuses() {
        let mut s = snapshot();
        Arc::make_mut(&mut s.columns)[2].name = "sTaTuS".into();
        s.rows = [
            "Running",
            "Pending",
            "OOMKilled",
            "Completed",
            "Custom10",
            "StartError",
            "Init:0/2",
            "Init:Error",
            "Succeeded",
            "Unknown",
            "Custom2",
            "Evicted",
        ]
        .into_iter()
        .map(|status| row("ns", status, status, 0, 0))
        .collect();
        assert_eq!(
            sorted(&s, 2, false),
            [
                "OOMKilled",
                "StartError",
                "Init:Error",
                "Evicted",
                "Pending",
                "Init:0/2",
                "Unknown",
                "Running",
                "Completed",
                "Succeeded",
                "Custom2",
                "Custom10"
            ]
        );
        assert_eq!(
            sorted(&s, 2, true),
            [
                "Custom10",
                "Custom2",
                "Running",
                "Completed",
                "Succeeded",
                "Pending",
                "Init:0/2",
                "Unknown",
                "OOMKilled",
                "StartError",
                "Init:Error",
                "Evicted"
            ]
        );
    }

    #[test]
    fn restarts_with_elapsed_time_sort_by_the_leading_count() {
        let mut s = snapshot();
        for (row, value) in
            s.rows
                .iter_mut()
                .zip(["12 (2m ago)", "3 (5m ago)", "0", "100 (1s ago)"])
        {
            Arc::make_mut(row).cells[3] = Cell::Text(value.into());
        }
        assert_eq!(sorted(&s, 3, false), ["db-0", "pod-9", "pod-10", "x"]);
        assert_eq!(sorted(&s, 3, true), ["x", "pod-10", "pod-9", "db-0"]);
    }

    #[test]
    fn integers_above_two_to_the_53_compare_exactly() {
        let at = |n: i64| {
            let mut r = (*row("n", "p", "Running", n, 0)).clone();
            r.cells = vec![Cell::Int(n)].into();
            r
        };
        let (low, high) = (at(9_007_199_254_740_992), at(9_007_199_254_740_993));
        assert_eq!(compare_cells(&low, &high, 0, 0), Ordering::Less);
        assert_eq!(compare_cells(&high, &low, 0, 0), Ordering::Greater);
        assert_eq!(compare_cells(&high, &high, 0, 0), Ordering::Equal);
        let (min, max) = (at(i64::MIN), at(i64::MAX));
        assert_eq!(compare_cells(&min, &max, 0, 0), Ordering::Less);
        // Within f64's exact range, ints and floats still order by value.
        let float = |f: f64| {
            let mut r = at(0);
            r.cells = vec![Cell::Float(f)].into();
            r
        };
        assert_eq!(compare_cells(&at(9), &float(9.5), 0, 0), Ordering::Less);
        assert_eq!(compare_cells(&at(10), &float(9.5), 0, 0), Ordering::Greater);
        assert_eq!(compare_cells(&at(3), &float(3.0), 0, 0), Ordering::Equal);
    }

    #[test]
    fn natural_ordering() {
        assert_eq!(natural_cmp("a2", "a10"), Ordering::Less);
        assert_eq!(natural_cmp("a010", "a10"), Ordering::Equal);
        assert_eq!(natural_cmp("B", "a"), Ordering::Greater);
        assert_eq!(natural_cmp("1/1", "0/1"), Ordering::Greater);
    }
}
