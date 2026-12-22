//! A snapshot per set dashboard. Opening it reads each member's release list (metadata only).
//! Helm's Details reads, which fetch records, wait for an explicit Compare versions and then
//! cover the displayed page only (ADR-0025). That consent lasts until a refresh or a member
//! change and is never saved. Dropping the task cancels outstanding reads on close or feed change.

use std::collections::BTreeMap;

use flint_core::CoreHandle;
use flint_core::helm::{HelmOutput, HelmPin, HelmQuery, MASK, ReleaseRef};
use futures::{StreamExt as _, stream};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::feed::FeedId;
use super::{NO_VALUE, SetDashboardView};
use crate::ui::registry::{
    self, CompareSetHelmVersions, NextSetHelmPage, PreviousSetHelmPage, RefreshSetHelm,
};

const COLUMN_WIDTH: f32 = 200.;
const PAGE: usize = 12;
const PARALLEL: usize = 4;
/// The most characters kept of a status or version: a record can decode to 32 MiB.
const CAP: usize = 64;
type Key = (String, String); // name, namespace

#[derive(Default)]
pub(in crate::ui) struct Matrix {
    pub(in crate::ui) core: Option<CoreHandle>,
    /// Per member, a core bound to the definition the set admitted: a Helm read for a member
    /// that has changed is refused. A member without one is never read.
    pub(in crate::ui) bound: BTreeMap<String, CoreHandle>,
    members: Vec<(String, Option<FeedId>)>,
    lists: BTreeMap<String, List>,
    pins: BTreeMap<String, HelmPin>,
    keys: Vec<Key>,
    start: usize,
    loading: bool,
    /// Set by Compare versions: only then are records read, for the visible page. Kept for
    /// this matrix only, so a refresh or a member change asks again.
    compare: bool,
    task: Option<Task<()>>,
}

struct List {
    partial: bool,
    releases: BTreeMap<Key, Release>,
}

struct Release {
    status: String,
    versions: Option<Result<(String, String), ()>>,
}

/// The members to read: showing a feed and bound to the definition the set admitted. A member
/// without a bound core is never read, so a changed context cannot reach the matrix.
fn readable<V>(members: &[(String, Option<FeedId>)], bound: &BTreeMap<String, V>) -> Vec<String> {
    members
        .iter()
        .filter(|(cluster, feed)| feed.is_some() && bound.contains_key(cluster))
        .map(|(cluster, _)| cluster.clone())
        .collect()
}

/// `text` from a cluster, on one line and at most [`CAP`] characters, with an ellipsis when cut.
fn short(text: &str) -> String {
    let mut chars = text.chars();
    let mut out: String = chars
        .by_ref()
        .take(CAP)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

async fn list(core: CoreHandle, cluster: &str) -> Option<(HelmPin, List)> {
    let pin = core.helm_pin(cluster).await.ok()?;
    let HelmOutput::Releases {
        releases,
        truncated,
        timed_out,
        limited,
        ..
    } = core.helm_read(cluster, &pin, HelmQuery::List).await.ok()?
    else {
        return None;
    };
    let list = List {
        partial: truncated || timed_out || !limited.is_empty(),
        releases: releases
            .iter()
            .map(|r| {
                (
                    (r.name.clone(), r.namespace.clone()),
                    Release {
                        status: short(&r.status),
                        versions: None,
                    },
                )
            })
            .collect(),
    };
    Some((pin, list))
}

impl SetDashboardView {
    pub(in crate::ui) fn sync_helm(&mut self, cx: &mut Context<Self>) {
        let Some(core) = self.helm.core.clone() else {
            return;
        };
        let bound = self.helm.bound.clone();
        // Card severity can change the order on every update. Keep columns stable.
        let mut members: Vec<_> = self
            .model
            .cards
            .iter()
            .map(|c| {
                (
                    c.cluster.clone(),
                    c.feed.clone().filter(|_| c.state.counts()),
                )
            })
            .collect();
        members.sort_by(|a, b| a.0.cmp(&b.0));
        if members == self.helm.members {
            return;
        }
        let clusters = readable(&members, &bound);
        self.helm = Matrix {
            core: Some(core),
            bound: bound.clone(),
            loading: true,
            members,
            ..Default::default()
        };
        self.helm.task = Some(cx.spawn(async move |this, cx| {
            let lists = stream::iter(clusters.into_iter().filter_map(|cluster| {
                let core = bound.get(&cluster)?.clone();
                Some(async move { (cluster.clone(), list(core, &cluster).await) })
            }))
            .buffer_unordered(PARALLEL)
            .collect::<Vec<_>>()
            .await;
            let _ = this.update(cx, |view, cx| {
                let matrix = &mut view.helm;
                for (cluster, list) in lists {
                    if let Some((pin, list)) = list {
                        matrix.pins.insert(cluster.clone(), pin);
                        matrix.insert(cluster, list);
                    }
                }
                matrix.loaded();
                // Lists only: no record is read until Compare versions.
                view.helm_page(0, cx);
            });
        }));
        cx.notify();
    }

    pub(in crate::ui) fn refresh_helm(&mut self, cx: &mut Context<Self>) {
        self.helm.members.clear();
        self.sync_helm(cx);
    }

    /// Compare versions: read the records of the visible page, and of each page turned to
    /// after it, until a refresh or a member change.
    pub(in crate::ui) fn compare_helm_versions(&mut self, cx: &mut Context<Self>) {
        if self.helm.can_compare() {
            self.helm.compare = true;
            self.helm_page(self.helm.start, cx);
        }
    }

    pub(in crate::ui) fn previous_helm_page(&mut self, cx: &mut Context<Self>) {
        if self.helm.has_previous() {
            self.helm_page(self.helm.start.saturating_sub(PAGE), cx);
        }
    }

    pub(in crate::ui) fn next_helm_page(&mut self, cx: &mut Context<Self>) {
        if self.helm.has_next() {
            self.helm_page(self.helm.start + PAGE, cx);
        }
    }

    fn helm_page(&mut self, start: usize, cx: &mut Context<Self>) {
        let matrix = &mut self.helm;
        if matrix.core.is_none() {
            return;
        }
        let Some(wanted) = matrix.turn_to(start) else {
            return;
        };
        cx.notify();
        if wanted.is_empty() {
            return;
        }
        let bound = matrix.bound.clone();
        let reads: Vec<_> = wanted
            .into_iter()
            .filter_map(|(cluster, key)| {
                let pin = matrix.pins.get(&cluster)?.clone();
                Some((cluster, pin, key))
            })
            .collect();
        matrix.task = Some(cx.spawn(async move |this, cx| {
            let mut pending = stream::iter(reads.into_iter().filter_map(|(cluster, pin, key)| {
                let core = bound.get(&cluster)?.clone();
                Some(async move {
                    let result = match ReleaseRef::new(&key.0, &key.1) {
                        Ok(release) => {
                            core.helm_read(&cluster, &pin, HelmQuery::Details(release))
                                .await
                        }
                        Err(err) => Err(err),
                    };
                    (cluster, key, result)
                })
            }))
            .buffer_unordered(PARALLEL);
            while let Some((cluster, key, result)) = pending.next().await {
                let _ = this.update(cx, |view, cx| {
                    let Some(release) = view
                        .helm
                        .lists
                        .get_mut(&cluster)
                        .and_then(|list| list.releases.get_mut(&key))
                    else {
                        return;
                    };
                    release.versions = Some(match result {
                        Ok(HelmOutput::Details(d)) => {
                            if !d.status.is_empty() {
                                release.status = short(&d.status);
                            }
                            Ok((short(&d.chart_version), short(&d.app_version)))
                        }
                        _ => Err(()),
                    });
                    cx.notify();
                });
            }
        }));
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(in crate::ui) struct Row {
    name: String,
    namespace: String,
    cells: Vec<Cell>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Cell {
    cluster: String,
    chart: String,
    app: String,
    status: String,
    note: Option<&'static str>,
    drift: bool,
}

impl Cell {
    /// `compared`: whether Compare versions was chosen, so a release without versions yet is
    /// being read rather than waiting for it.
    fn new(
        cluster: &str,
        release: Option<&Release>,
        missing: &'static str,
        compared: bool,
    ) -> Self {
        let mut cell = Self {
            cluster: cluster.to_owned(),
            chart: String::new(),
            app: String::new(),
            status: String::new(),
            note: Some(missing),
            drift: false,
        };
        if let Some(r) = release {
            cell.status.clone_from(&r.status);
            cell.note = match &r.versions {
                // Hidden values were scrubbed out of it: not comparable, so it never votes.
                Some(Ok((chart, app)))
                    if [chart, app, &r.status].iter().any(|v| v.contains(MASK)) =>
                {
                    Some("Version hidden")
                }
                Some(Ok((chart, app))) => {
                    cell.chart.clone_from(chart);
                    cell.app.clone_from(app);
                    None
                }
                Some(Err(())) => Some("Versions unavailable"),
                None if compared => Some("Loading versions…"),
                None => Some("Not compared"),
            };
        }
        cell
    }

    fn values(&self) -> (&str, &str, &str) {
        (&self.chart, &self.app, &self.status)
    }
}

impl Row {
    fn new((name, namespace): &Key, mut cells: Vec<Cell>) -> Self {
        // Compare known releases only. In a tie the first cluster in name order wins.
        let mut counts = BTreeMap::new();
        for cell in &cells {
            if cell.note.is_none() {
                *counts.entry(cell.values()).or_insert(0usize) += 1;
            }
        }
        let reference = cells
            .iter()
            .rev()
            .filter(|c| c.note.is_none())
            .max_by_key(|c| counts[&c.values()])
            .cloned();
        if let Some(reference) = reference {
            for cell in &mut cells {
                cell.drift = cell.note.is_none() && cell.values() != reference.values();
            }
        }
        Self {
            name: name.clone(),
            namespace: namespace.clone(),
            cells,
        }
    }
}

impl Matrix {
    fn insert(&mut self, cluster: String, list: List) {
        self.keys.extend(list.releases.keys().cloned());
        self.lists.insert(cluster, list);
    }

    fn loaded(&mut self) {
        self.loading = false;
        self.keys.sort();
        self.keys.dedup();
    }

    /// Show the page at `start`. Returns the records to read for it, by member and release:
    /// none before Compare versions. `None` when that page cannot be shown.
    fn turn_to(&mut self, start: usize) -> Option<Vec<(String, Key)>> {
        if self.loading || start > 0 && start >= self.keys.len() {
            return None;
        }
        self.start = start;
        if !self.compare {
            return Some(Vec::new());
        }
        let mut reads = Vec::new();
        for key in self.page() {
            for (cluster, list) in &self.lists {
                if list.releases.get(key).is_some_and(|r| r.versions.is_none()) {
                    reads.push((cluster.clone(), key.clone()));
                }
            }
        }
        Some(reads)
    }

    /// Refresh needs the bound cores of a validated dashboard read.
    pub(in crate::ui) fn can_refresh(&self) -> bool {
        self.core.is_some() && !self.bound.is_empty()
    }

    pub(in crate::ui) fn can_compare(&self) -> bool {
        self.can_refresh() && !self.loading && !self.compare && !self.keys.is_empty()
    }

    pub(in crate::ui) fn has_previous(&self) -> bool {
        self.start > 0
    }

    pub(in crate::ui) fn has_next(&self) -> bool {
        self.start + PAGE < self.keys.len()
    }

    fn page(&self) -> impl Iterator<Item = &Key> {
        self.keys.iter().skip(self.start).take(PAGE)
    }

    pub(in crate::ui) fn rows(&self) -> Vec<Row> {
        self.page()
            .map(|key| {
                Row::new(
                    key,
                    self.members
                        .iter()
                        .map(|(cluster, _)| {
                            let list = self.lists.get(cluster);
                            let missing = match list {
                                None => "Unavailable",
                                Some(list) if list.partial => "Unknown",
                                Some(_) => "Not installed",
                            };
                            Cell::new(
                                cluster,
                                list.and_then(|l| l.releases.get(key)),
                                missing,
                                self.compare,
                            )
                        })
                        .collect(),
                )
            })
            .collect()
    }
}

fn column() -> Div {
    v_flex().flex_none().w(px(COLUMN_WIDTH)).p_2()
}

fn value(text: &str) -> &str {
    if text.is_empty() { NO_VALUE } else { text }
}

impl SetDashboardView {
    pub(super) fn render_helm(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let matrix = &self.helm;
        let start = matrix.start;
        let total = matrix.keys.len();
        let header = h_flex()
            .gap_2()
            .child("Helm releases")
            .child(
                Button::new("set-helm-refresh")
                    .ghost()
                    .xsmall()
                    .label("Refresh")
                    .disabled(!matrix.can_refresh())
                    .on_click(registry::on_click(RefreshSetHelm)),
            )
            .when(matrix.can_compare(), |el| {
                el.child(
                    Button::new("set-helm-compare")
                        .ghost()
                        .xsmall()
                        .label("Compare Versions")
                        .on_click(registry::on_click(CompareSetHelmVersions)),
                )
            })
            .when(matrix.has_previous(), |el| {
                el.child(
                    Button::new("set-helm-prev")
                        .ghost()
                        .xsmall()
                        .label("Previous")
                        .on_click(registry::on_click(PreviousSetHelmPage)),
                )
            })
            .when(total > PAGE, |el| {
                el.child(format!(
                    "{}–{} of {total}",
                    start + 1,
                    (start + PAGE).min(total)
                ))
            })
            .when(matrix.has_next(), |el| {
                el.child(
                    Button::new("set-helm-next")
                        .ghost()
                        .xsmall()
                        .label("Next")
                        .on_click(registry::on_click(NextSetHelmPage)),
                )
            });
        let mut section = v_flex()
            .id("set-helm")
            .flex_none()
            .w_full()
            .gap_1()
            .child(header);
        if matrix.loading || matrix.core.is_none() {
            return section.child("Loading Helm releases…");
        }
        if total > 0 {
            section = section.child(div().text_xs().text_color(theme.muted_foreground)
                .child(if matrix.compare {
                    "Drift compares chart version, app version and status with the most common combination. Ties use the leftmost tied member."
                } else {
                    "Compare versions reads each release's record on this page from every member."
                }));
        }
        let width = px(COLUMN_WIDTH * (matrix.members.len() + 1) as f32);
        let headings = h_flex()
            .min_w(width)
            .items_start()
            .child(column().child("Release / namespace"))
            .children(matrix.members.iter().map(|(cluster, _)| {
                let shown = self.model.card(cluster).map_or(cluster, |c| &c.shown);
                let note = match matrix.lists.get(cluster) {
                    None => Some("Unavailable"),
                    Some(list) if list.partial => Some("Partial list"),
                    _ => None,
                };
                column().child(shown.clone()).when_some(note, |el, note| {
                    el.child(div().text_color(theme.warning).child(note))
                })
            }));
        let table = v_flex()
            .id("set-helm-table")
            .w_full()
            .overflow_x_scroll()
            .text_xs()
            .child(headings)
            .children(matrix.rows().into_iter().map(|row| {
                h_flex()
                    .min_w(width)
                    .items_start()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        column().child(row.name).child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(row.namespace),
                        ),
                    )
                    .children(row.cells.into_iter().map(|cell| {
                        column()
                            .when(cell.drift, |el| {
                                el.bg(theme.warning.opacity(0.12))
                                    .child(div().text_color(theme.warning).child("Drift"))
                            })
                            .when_some(cell.note, |el, note| el.child(note))
                            .when(cell.note.is_none(), |el| {
                                el.child(format!("Chart {}", value(&cell.chart)))
                                    .child(format!("App {}", value(&cell.app)))
                            })
                            .when(!cell.status.is_empty(), |el| el.child(cell.status))
                    }))
            }));
        section = section.child(table);
        if total == 0 {
            section = section.child(if matrix.lists.is_empty() {
                "Helm releases unavailable"
            } else {
                "No releases found in readable lists"
            });
        }
        section
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::super::feed::FeedId;
    use super::{CAP, Cell, List, MASK, Matrix, PAGE, Release, Row, readable, short};

    #[test]
    fn a_member_without_a_bound_core_is_never_read() {
        let feed = |n: &str| Some(FeedId::for_test(n));
        let members = vec![
            ("a".to_owned(), feed("1")),
            ("b".to_owned(), feed("2")),
            ("c".to_owned(), None),
        ];
        let bound = BTreeMap::from([("a".to_owned(), ()), ("c".to_owned(), ())]);
        assert_eq!(readable(&members, &bound), vec!["a".to_owned()]);
    }

    fn deployed(cluster: &str, chart: &str) -> Cell {
        let release = Release {
            status: "deployed".into(),
            versions: Some(Ok((chart.into(), "3.0".into()))),
        };
        Cell::new(cluster, Some(&release), "Not installed", true)
    }

    fn row(cells: Vec<Cell>) -> Row {
        Row::new(&("web".into(), "apps".into()), cells)
    }

    #[test]
    fn the_second_members_different_chart_version_is_highlighted() {
        let web = row(vec![deployed("prod", "1.0"), deployed("stage", "1.1")]);
        assert!(!web.cells[0].drift);
        let stage = &web.cells[1];
        assert_eq!(stage.cluster, "stage");
        assert_eq!(stage.chart, "1.1");
        assert_eq!(stage.app, "3.0");
        assert_eq!(stage.status, "deployed");
        assert!(stage.drift);
    }

    #[test]
    fn a_majority_outweighs_the_first_column_and_unknowns_do_not_vote() {
        let web = row(vec![
            deployed("a", "1.0"),
            deployed("b", "1.1"),
            deployed("c", "1.1"),
            Cell::new("d", None, "Unavailable", true),
            Cell::new("e", None, "Not installed", true),
        ]);
        assert!(web.cells[0].drift);
        assert!(web.cells[1..].iter().all(|cell| !cell.drift));
    }

    #[test]
    fn app_or_status_alone_can_drift() {
        let mut app = deployed("b", "1.0");
        app.app = "3.1".into();
        let mut failed = deployed("c", "1.0");
        failed.status = "failed".into();
        let web = row(vec![deployed("a", "1.0"), app, failed]);
        assert!(web.cells[1].drift);
        assert!(web.cells[2].drift);
    }

    /// A loaded matrix of `members`, each listing releases `r0`, `r1`, … in namespace `apps`.
    fn loaded(members: &[&str], releases: usize) -> Matrix {
        let mut matrix = Matrix {
            members: members.iter().map(|m| ((*m).to_owned(), None)).collect(),
            loading: true,
            ..Default::default()
        };
        for member in members {
            let releases = (0..releases)
                .map(|i| {
                    let release = Release {
                        status: "deployed".into(),
                        versions: None,
                    };
                    ((format!("r{i:02}"), "apps".to_owned()), release)
                })
                .collect();
            matrix.insert(
                (*member).to_owned(),
                List {
                    partial: false,
                    releases,
                },
            );
        }
        matrix.loaded();
        matrix
    }

    #[test]
    fn opening_the_dashboard_reads_no_record_until_compare_versions() {
        let mut matrix = loaded(&["a", "b"], PAGE + 2);
        // What the list task does once the lists are in.
        assert_eq!(matrix.turn_to(0), Some(Vec::new()));
        assert_eq!(matrix.turn_to(PAGE), Some(Vec::new()));
        assert!(
            matrix.rows()[0]
                .cells
                .iter()
                .all(|c| c.note == Some("Not compared") && !c.drift)
        );

        matrix.compare = true;
        let page = matrix.turn_to(PAGE).expect("second page");
        assert_eq!(page.len(), 2 * 2, "only the visible page, from each member");
        assert!(page.iter().all(|(_, (name, _))| name.as_str() >= "r12"));
        let first = matrix.turn_to(0).expect("first page");
        assert_eq!(first.len(), PAGE * 2);
        assert_eq!(matrix.rows()[0].cells[0].note, Some("Loading versions…"));
    }

    #[test]
    fn statuses_and_versions_are_cut_to_a_cap() {
        let long = "1".repeat(32 << 20);
        let cut = short(&long);
        assert_eq!(cut.chars().count(), CAP + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(short("1.0\n"), "1.0 ");
        let exact = "x".repeat(CAP);
        assert_eq!(short(&exact), exact);
    }

    #[test]
    fn a_masked_version_is_hidden_and_never_votes() {
        let masked = |cluster: &str| {
            let release = Release {
                status: "deployed".into(),
                versions: Some(Ok((format!("1.0-{MASK}"), "3.0".into()))),
            };
            Cell::new(cluster, Some(&release), "Not installed", true)
        };
        // Two masked members would outvote the third if they counted.
        let web = row(vec![masked("a"), masked("b"), deployed("c", "2.0")]);
        assert!(web.cells.iter().all(|cell| !cell.drift));
        assert_eq!(web.cells[0].note, Some("Version hidden"));
        assert!(web.cells[0].chart.is_empty());
        let web = row(vec![
            masked("a"),
            deployed("b", "1.0"),
            deployed("c", "2.0"),
        ]);
        assert!(!web.cells[0].drift);
        assert!(!web.cells[1].drift);
        assert!(web.cells[2].drift);
    }
}
