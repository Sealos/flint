//! What Go to Problem and Next Problem looked at: how many watched clusters were checked, and
//! which were not and why, so no problem listed never reads as an all-clear.

use flint_core::SlotBinding;

use super::dashboard::overview::{NO_PROBLEMS_SO_FAR, suppressed_note};
use super::palette::Choice;

/// What a pick of an unchecked cluster's row holds before the cluster's name. A problem's value
/// starts with a quote, so the two never mix.
const CLUSTER: &str = "cluster/";
/// The most clusters one line names. Each has a row of its own as well.
const MAX_NAMED: usize = 5;

/// A watched cluster whose problems are not all known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NotChecked {
    pub cluster: String,
    /// Its name as shown.
    pub shown: String,
    /// The slot it was listed on.
    pub slot: SlotBinding,
    /// Why nothing of it was read, or `None` when only some kinds could not be.
    pub why: Option<&'static str>,
}

/// How the watched clusters were covered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ProblemCoverage {
    /// How many clusters are watched.
    pub watched: usize,
    /// Those of them not checked in full.
    pub not_checked: Vec<NotChecked>,
    /// Current problems of the checked clusters that suppressions hide.
    pub suppressed: usize,
}

impl ProblemCoverage {
    /// "Checked 1 of 3 watched clusters. Not checked: a (sign-in needed). Partly checked: b."
    pub fn line(&self) -> String {
        if self.watched == 0 {
            return "No clusters are watched. Keep a cluster watching to find its problems here."
                .to_owned();
        }
        let checked = self.watched - self.not_checked.len();
        let clusters = if self.watched == 1 {
            "cluster"
        } else {
            "clusters"
        };
        let mut line = format!("Checked {checked} of {} watched {clusters}.", self.watched);
        let unread = self.not_checked.iter().filter_map(|c| {
            let why = c.why?;
            Some(format!("{} ({why})", c.shown))
        });
        let partly = self.not_checked.iter().filter(|c| c.why.is_none());
        for (label, names) in [
            ("Not checked", unread.collect::<Vec<_>>()),
            ("Partly checked", partly.map(|c| c.shown.clone()).collect()),
        ] {
            if !names.is_empty() {
                line.push_str(&format!(" {label}: {}.", named(&names)));
            }
        }
        if self.suppressed > 0 {
            line.push_str(&format!(" {}", suppressed_note(self.suppressed)));
        }
        line
    }

    /// [`Self::line`] when no problem is known.
    pub fn without_problems(&self) -> String {
        if self.watched == 0 {
            return self.line();
        }
        let found = if self.not_checked.is_empty() {
            "No known problems on watched clusters."
        } else if self.not_checked.iter().all(|c| c.why.is_some())
            && self.not_checked.len() == self.watched
        {
            // Nothing was read, so nothing can be said of problems.
            return self.line();
        } else {
            NO_PROBLEMS_SO_FAR
        };
        format!("{found} {}", self.line())
    }

    /// A row for each cluster not checked in full: picking it opens the cluster.
    pub fn choices(&self) -> impl Iterator<Item = Choice> + '_ {
        self.not_checked.iter().map(|c| {
            let state = if c.why.is_some() {
                "Not checked"
            } else {
                "Partly checked"
            };
            Choice {
                value: cluster_value(&c.cluster, c.slot),
                label: format!("{} · {state}", c.shown),
                detail: Some(match c.why {
                    Some(why) => format!("Open the cluster: {why}"),
                    None => "Open the cluster".to_owned(),
                }),
                aliases: vec![format!("{} {state}", c.cluster)],
                bound: None,
            }
        })
    }
}

/// What picking the row of `cluster` holds: the cluster on this slot, so not one that replaced it.
pub(super) fn cluster_value(cluster: &str, slot: SlotBinding) -> String {
    format!("{CLUSTER}{cluster:?}/{slot:?}")
}

/// Whether a picked row is one of [`ProblemCoverage::choices`].
pub(super) fn is_cluster(value: &str) -> bool {
    value.starts_with(CLUSTER)
}

fn named(names: &[String]) -> String {
    match names.len().checked_sub(MAX_NAMED) {
        None | Some(0) => names.join(", "),
        Some(more) => format!("{} and {more} more", names[..MAX_NAMED].join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use flint_core::SlotBinding;

    use super::{NotChecked, ProblemCoverage, cluster_value, is_cluster};

    fn slot(generation: u64) -> SlotBinding {
        SlotBinding {
            generation,
            definition: 1,
        }
    }

    fn cluster(name: &str, why: Option<&'static str>) -> NotChecked {
        NotChecked {
            cluster: format!("ctx-{name}"),
            shown: name.to_owned(),
            slot: slot(1),
            why,
        }
    }

    #[test]
    fn it_never_reads_as_an_all_clear_while_a_cluster_was_not_checked() {
        let none = ProblemCoverage::default();
        assert!(
            none.without_problems()
                .starts_with("No clusters are watched.")
        );

        let all = ProblemCoverage {
            watched: 2,
            ..Default::default()
        };
        assert_eq!(
            all.without_problems(),
            "No known problems on watched clusters. Checked 2 of 2 watched clusters."
        );
        let hidden = ProblemCoverage {
            suppressed: 3,
            ..all
        };
        assert!(hidden.without_problems().ends_with(" 3 suppressed."));

        let some = ProblemCoverage {
            watched: 3,
            not_checked: vec![cluster("a", Some("sign-in needed")), cluster("b", None)],
            suppressed: 0,
        };
        assert_eq!(
            some.without_problems(),
            "No problems in what could be checked. Checked 1 of 3 watched clusters. \
             Not checked: a (sign-in needed). Partly checked: b."
        );

        let nothing = ProblemCoverage {
            watched: 1,
            not_checked: vec![cluster("a", Some("paused"))],
            suppressed: 0,
        };
        assert_eq!(
            nothing.without_problems(),
            "Checked 0 of 1 watched cluster. Not checked: a (paused)."
        );
    }

    #[test]
    fn a_long_list_is_cut_and_every_cluster_still_has_its_row() {
        let coverage = ProblemCoverage {
            watched: 7,
            not_checked: ["a", "b", "c", "d", "e", "f", "g"]
                .map(|name| cluster(name, Some("starting")))
                .into(),
            suppressed: 0,
        };
        assert!(coverage.line().ends_with("e (starting) and 2 more."));
        let rows: Vec<_> = coverage.choices().collect();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[6].label, "g · Not checked");
        assert!(is_cluster(&rows[6].value) && !is_cluster("\"ctx-g\"/problem"));
        assert_eq!(rows[6].value, cluster_value("ctx-g", slot(1)));
        // The same name on another slot is another cluster.
        assert_ne!(rows[6].value, cluster_value("ctx-g", slot(2)));
    }
}
