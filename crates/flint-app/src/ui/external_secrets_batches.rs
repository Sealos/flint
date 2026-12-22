//! Which `ExternalSecret`s behind a store the next refresh from the screen covers (UP-131). One
//! refresh covers at most [`MAX_TARGETS`], so a store with more is refreshed in batches: each
//! takes those no batch before it went through, and once all were, the next starts over.

use std::collections::BTreeMap;

use flint_core::external_secrets::StoreKey;
use flint_core::external_secrets::refresh::{MAX_TARGETS, RefreshResult, RefreshTarget, stops_all};
use flint_core::write::Stored;

/// What one refresh behind a store covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub targets: Vec<RefreshTarget>,
    /// Left for another refresh, beyond [`MAX_TARGETS`].
    pub left_out: usize,
    /// Not included, as an earlier batch of this round asked for their refresh.
    pub refreshed: usize,
    /// Not included, as an earlier batch of this round could not refresh them.
    pub not_refreshed: usize,
    /// No round was under way for the store, or every target failing now had its turn in it.
    pub starts_round: bool,
}

impl Batch {
    /// Whether it is not everything behind the store: some come later, or had their turn.
    pub fn is_part(&self) -> bool {
        self.left_out + self.refreshed + self.not_refreshed > 0
    }
}

/// The stores with a round under way, and the targets that had their turn in it, each with whether
/// its refresh was asked for. The round goes on though all of those recovered: it ends when every
/// target failing now had its turn. Kept with the open screen only.
#[derive(Debug, Default)]
pub struct Batches(BTreeMap<StoreKey, BTreeMap<RefreshTarget, bool>>);

impl Batches {
    /// The next batch of `targets`, everything to refresh behind `store` now.
    pub fn next(&self, store: &StoreKey, targets: Vec<RefreshTarget>) -> Batch {
        let (mut refreshed, mut not_refreshed) = (0, 0);
        let mut rest = targets.clone();
        if let Some(done) = self.0.get(store) {
            rest.retain(|target| match done.get(target) {
                Some(true) => {
                    refreshed += 1;
                    false
                }
                Some(false) => {
                    not_refreshed += 1;
                    false
                }
                None => true,
            });
        }
        let starts_round = !self.0.contains_key(store) || rest.is_empty();
        if rest.is_empty() {
            (rest, refreshed, not_refreshed) = (targets, 0, 0);
        }
        let left_out = rest.len().saturating_sub(MAX_TARGETS);
        rest.truncate(MAX_TARGETS);
        Batch {
            targets: rest,
            left_out,
            refreshed,
            not_refreshed,
            starts_round,
        }
    }

    /// Remembers what `batch` behind `store` went through, or forgets the store once no target is
    /// left for another. The first batch of a round forgets the round before.
    pub fn went_through(
        &mut self,
        store: &StoreKey,
        batch: &Batch,
        results: &[(RefreshTarget, RefreshResult)],
    ) {
        if batch.starts_round {
            self.0.remove(store);
        }
        let waiting = results.iter().any(|(_, result)| !tried(result));
        if batch.left_out == 0 && (batch.starts_round || !waiting) {
            self.0.remove(store);
            return;
        }
        let done = results.iter().filter(|(_, result)| tried(result));
        self.0
            .entry(store.clone())
            .or_default()
            .extend(done.map(|(target, result)| (target.clone(), refreshed(result))));
    }
}

/// Whether `result` is a refresh the cluster kept: one it stored otherwise is not counted.
pub fn refreshed(result: &RefreshResult) -> bool {
    matches!(result, RefreshResult::Refreshed(outcome)
        if !matches!(outcome.stored, Stored::Altered(_)))
}

/// Whether the target had its turn. One that failed or was refused by itself had: taking it first
/// again would keep the targets after it from ever being reached. One the write gate stopped the
/// run at, or after, had not.
fn tried(result: &RefreshResult) -> bool {
    match result {
        RefreshResult::NotTried => false,
        RefreshResult::Failed(error) => !stops_all(error),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use flint_core::external_secrets::StoreScope;
    use flint_core::write::WriteError;

    use super::*;

    fn store() -> StoreKey {
        StoreKey {
            scope: StoreScope::Cluster,
            name: "vault".into(),
        }
    }

    fn targets(range: std::ops::Range<usize>) -> Vec<RefreshTarget> {
        range
            .map(|n| RefreshTarget {
                namespace: "shop".into(),
                name: format!("es{n:03}"),
                uid: None,
            })
            .collect()
    }

    /// `batch` run, each target failing by itself.
    fn run(batch: &Batch) -> Vec<(RefreshTarget, RefreshResult)> {
        let failed = RefreshResult::Failed(WriteError::Conflict);
        let ran = batch.targets.iter().map(|t| (t.clone(), failed.clone()));
        ran.collect()
    }

    // covers UP-131: with 150 targets that all stay failing, the second refresh covers the 50 the
    // first left out, and the third starts over.
    #[test]
    fn the_second_batch_takes_what_the_first_left_out() {
        let mut batches = Batches::default();
        let first = batches.next(&store(), targets(0..150));
        assert_eq!(first.targets, targets(0..100));
        assert_eq!((first.left_out, first.not_refreshed), (50, 0));
        batches.went_through(&store(), &first, &run(&first));

        let second = batches.next(&store(), targets(0..150));
        assert_eq!(second.targets, targets(100..150));
        assert_eq!((second.left_out, second.not_refreshed), (0, 100));
        assert_eq!(second.refreshed, 0, "none was refreshed: each failed");
        batches.went_through(&store(), &second, &run(&second));

        assert_eq!(batches.next(&store(), targets(0..150)), first);
    }

    // covers UP-131: a new round starts empty, so its second batch goes on past the first 100 also
    // when the round before ended because the targets it had left recovered.
    #[test]
    fn a_new_round_forgets_the_round_before() {
        let mut batches = Batches::default();
        let first = batches.next(&store(), targets(0..250));
        batches.went_through(&store(), &first, &run(&first));
        let second = batches.next(&store(), targets(0..250));
        batches.went_through(&store(), &second, &run(&second));
        // The last 50 recovered: every target left had its turn.
        let again = batches.next(&store(), targets(0..200));
        assert_eq!(again.targets, targets(0..100));
        batches.went_through(&store(), &again, &run(&again));
        assert_eq!(
            batches.next(&store(), targets(0..200)).targets,
            targets(100..200)
        );
    }

    // covers UP-131: a round goes on though its whole first batch recovered, so the last targets do
    // not wait behind that batch when it fails again.
    #[test]
    fn a_round_goes_on_when_its_first_batch_recovered() {
        let mut batches = Batches::default();
        let first = batches.next(&store(), targets(0..250));
        batches.went_through(&store(), &first, &run(&first));
        let second = batches.next(&store(), targets(100..250));
        assert_eq!(second.targets, targets(100..200));
        batches.went_through(&store(), &second, &run(&second));
        assert_eq!(
            batches.next(&store(), targets(0..250)).targets,
            targets(200..250)
        );
    }

    // covers UP-131: a target the gate stopped the run at, and those after it, come next.
    #[test]
    fn targets_the_run_did_not_reach_are_not_passed_over() {
        let mut batches = Batches::default();
        let first = batches.next(&store(), targets(0..150));
        let mut results = run(&first);
        results[98].1 = RefreshResult::Failed(WriteError::ConnectionChanged);
        results[99].1 = RefreshResult::NotTried;
        batches.went_through(&store(), &first, &results);
        assert_eq!(
            batches.next(&store(), targets(0..150)).targets,
            targets(98..150)
        );
    }

    // covers UP-131: a store that fits one refresh is always refreshed whole.
    #[test]
    fn a_small_store_is_not_split() {
        let mut batches = Batches::default();
        let batch = batches.next(&store(), targets(0..3));
        let mut results = run(&batch);
        results[2].1 = RefreshResult::NotTried;
        batches.went_through(&store(), &batch, &results);
        assert_eq!(batches.next(&store(), targets(0..4)).targets, targets(0..4));
    }
}
