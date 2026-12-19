//! Who reads a cluster's side reads now. A feed polls Warning events, claims and pod usage only
//! while someone does (#1157): alerting reads none of them, so a cluster kept watching with no
//! view open sends none of those requests.
//!
//! Demand is counted per cluster, apart from any one feed, so a view opened before its cluster's
//! feed starts, or kept open while the feed is replaced, still counts.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::watch;

use crate::cluster::ClusterId;

/// What a reader of [`super::SideReads`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideNeed {
    /// Warning events and claims, which an open dashboard counts.
    EventsAndClaims,
    /// Pod usage, which list and detail usage columns and the namespace summary show.
    PodUsage,
}

/// How many readers of each read a cluster has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SideDemand {
    events_and_claims: u32,
    pod_usage: u32,
    // A watch receiver can miss a zero followed at once by a new reader.
    counts_pauses: u64,
    usage_pauses: u64,
}

impl SideDemand {
    /// Every read wanted, for a feed with nobody to ask, such as one a test starts directly.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) const EVERYTHING: Self = Self {
        events_and_claims: 1,
        pod_usage: 1,
        counts_pauses: 0,
        usage_pauses: 0,
    };

    pub(crate) fn wants(self, need: SideNeed) -> bool {
        *self.count(need) > 0
    }

    fn count(&self, need: SideNeed) -> &u32 {
        match need {
            SideNeed::EventsAndClaims => &self.events_and_claims,
            SideNeed::PodUsage => &self.pod_usage,
        }
    }

    fn count_mut(&mut self, need: SideNeed) -> &mut u32 {
        match need {
            SideNeed::EventsAndClaims => &mut self.events_and_claims,
            SideNeed::PodUsage => &mut self.pod_usage,
        }
    }

    pub(crate) fn pauses(self, need: SideNeed) -> u64 {
        match need {
            SideNeed::EventsAndClaims => self.counts_pauses,
            SideNeed::PodUsage => self.usage_pauses,
        }
    }

    fn is_idle(self) -> bool {
        self.events_and_claims == 0 && self.pod_usage == 0
    }
}

/// Waits until `need` is wanted. A channel whose sender is gone keeps its last value for good.
pub(crate) async fn wanted(demand: &mut watch::Receiver<SideDemand>, need: SideNeed) {
    if demand.wait_for(|d| d.wants(need)).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// The demand of every cluster, shared by the board and every [`SideInterest`].
#[derive(Clone, Debug, Default)]
pub(crate) struct SideDemands(Arc<Mutex<BTreeMap<ClusterId, watch::Sender<SideDemand>>>>);

impl SideDemands {
    fn clusters(&self) -> MutexGuard<'_, BTreeMap<ClusterId, watch::Sender<SideDemand>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a feed of `cluster` follows. Also forgets clusters nobody reads and no feed follows.
    pub(crate) fn follow(&self, cluster: &str) -> watch::Receiver<SideDemand> {
        let mut clusters = self.clusters();
        clusters.retain(|_, sender| !sender.borrow().is_idle() || sender.receiver_count() > 0);
        clusters
            .entry(cluster.to_owned())
            .or_insert_with(|| watch::channel(SideDemand::default()).0)
            .subscribe()
    }

    /// Counts one reader of `need` on `cluster` until the returned interest is dropped.
    pub(crate) fn want(&self, cluster: &str, need: SideNeed) -> SideInterest {
        self.clusters()
            .entry(cluster.to_owned())
            .or_insert_with(|| watch::channel(SideDemand::default()).0)
            .send_modify(|demand| *demand.count_mut(need) += 1);
        SideInterest {
            demands: self.clone(),
            cluster: cluster.to_owned(),
            need,
        }
    }

    fn release(&self, cluster: &str, need: SideNeed) {
        let mut clusters = self.clusters();
        let Some(sender) = clusters.get(cluster) else {
            return;
        };
        sender.send_modify(|demand| {
            let count = demand.count_mut(need);
            *count = count.saturating_sub(1);
            if *count == 0 {
                match need {
                    SideNeed::EventsAndClaims => demand.counts_pauses += 1,
                    SideNeed::PodUsage => demand.usage_pauses += 1,
                }
            }
        });
        if sender.borrow().is_idle() && sender.receiver_count() == 0 {
            clusters.remove(cluster);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.clusters().len()
    }
}

/// One reader of a cluster's side reads, from
/// [`CoreHandle::want_side_reads`](crate::handle::CoreHandle::want_side_reads). Its cluster's feed
/// polls what it needs while it lives, and stops once the last such reader is dropped.
#[derive(Debug)]
#[must_use = "the read stops once nobody holds an interest in it"]
pub struct SideInterest {
    demands: SideDemands,
    cluster: ClusterId,
    need: SideNeed,
}

impl Drop for SideInterest {
    fn drop(&mut self) {
        self.demands.release(&self.cluster, self.need);
    }
}

/// One interest per cluster for a view that shows several, such as the home screen's cards.
#[derive(Debug, Default)]
pub struct SideInterests(BTreeMap<ClusterId, SideInterest>);

impl SideInterests {
    /// Holds `need` on exactly `clusters` through `core`, keeping those already held.
    pub fn hold<'a>(
        &mut self,
        core: &crate::handle::CoreHandle,
        need: SideNeed,
        clusters: impl IntoIterator<Item = &'a str>,
    ) {
        self.hold_with(|cluster| core.want_side_reads(cluster, need), clusters);
    }

    pub(crate) fn hold_with<'a>(
        &mut self,
        want: impl Fn(&str) -> SideInterest,
        clusters: impl IntoIterator<Item = &'a str>,
    ) {
        let mut held = std::mem::take(&mut self.0);
        for cluster in clusters {
            let interest = held.remove(cluster).unwrap_or_else(|| want(cluster));
            self.0.insert(cluster.to_owned(), interest);
        }
    }

    /// Lets every cluster go.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_need_is_wanted_while_any_reader_holds_it() {
        let demands = SideDemands::default();
        let demand = demands.follow("a");
        assert!(!demand.borrow().wants(SideNeed::EventsAndClaims));
        let first = demands.want("a", SideNeed::EventsAndClaims);
        let second = demands.want("a", SideNeed::EventsAndClaims);
        assert!(demand.borrow().wants(SideNeed::EventsAndClaims));
        assert!(!demand.borrow().wants(SideNeed::PodUsage));
        drop(first);
        assert!(demand.borrow().wants(SideNeed::EventsAndClaims));
        drop(second);
        assert!(!demand.borrow().wants(SideNeed::EventsAndClaims));
    }

    #[test]
    fn a_reader_before_the_feed_counts_and_clusters_are_apart() {
        let demands = SideDemands::default();
        let _usage = demands.want("a", SideNeed::PodUsage);
        assert!(demands.follow("a").borrow().wants(SideNeed::PodUsage));
        assert!(!demands.follow("b").borrow().wants(SideNeed::PodUsage));
    }

    #[test]
    fn a_cluster_nobody_reads_or_follows_is_forgotten() {
        let demands = SideDemands::default();
        drop(demands.want("a", SideNeed::PodUsage));
        assert_eq!(demands.len(), 0);
        let feed = demands.follow("b");
        drop(demands.want("b", SideNeed::PodUsage));
        assert_eq!(demands.len(), 1, "a feed still follows b");
        drop(feed);
        let _c = demands.follow("c");
        assert_eq!(demands.len(), 1, "b went once nothing followed it");
    }

    #[test]
    fn interests_follow_the_clusters_shown() {
        let demands = SideDemands::default();
        let (a, b) = (demands.follow("a"), demands.follow("b"));
        let mut interests = SideInterests::default();
        let want = |cluster: &str| demands.want(cluster, SideNeed::EventsAndClaims);
        interests.hold_with(want, ["a", "b"]);
        interests.hold_with(want, ["b"]);
        assert!(!a.borrow().wants(SideNeed::EventsAndClaims));
        assert_eq!(b.borrow().events_and_claims, 1, "kept, not taken twice");
        interests.clear();
        assert!(!b.borrow().wants(SideNeed::EventsAndClaims));
    }

    #[tokio::test]
    async fn a_wait_follows_the_count_and_a_closed_channel_keeps_its_value() {
        let demands = SideDemands::default();
        let mut demand = demands.follow("a");
        let waiting = tokio::time::timeout(
            Duration::from_millis(20),
            wanted(&mut demand, SideNeed::PodUsage),
        )
        .await;
        assert!(waiting.is_err(), "nobody reads it yet");
        let _interest = demands.want("a", SideNeed::PodUsage);
        tokio::time::timeout(
            Duration::from_secs(1),
            wanted(&mut demand, SideNeed::PodUsage),
        )
        .await
        .unwrap();

        let (sender, mut everything) = watch::channel(SideDemand::EVERYTHING);
        drop(sender);
        wanted(&mut everything, SideNeed::EventsAndClaims).await;
        let (sender, mut nothing) = watch::channel(SideDemand::default());
        drop(sender);
        let never = tokio::time::timeout(
            Duration::from_millis(20),
            wanted(&mut nothing, SideNeed::EventsAndClaims),
        )
        .await;
        assert!(never.is_err(), "a closed channel nobody wants never wakes");
    }
}
