//! What an alert pass over a large cluster costs, with a counting allocator. A test binary of its
//! own, with one test, so nothing else allocates while it counts.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use flint_core::alerts::{AlertConfig, AlertEngine, AlertKey, ClusterSnapshot};
use flint_core::external_secrets::{EsKind, Subject};
use flint_core::problems::{
    Problem, ProblemId, ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind,
};
use jiff::Timestamp;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call goes to `System` with the caller's arguments; only a counter is added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller upholds `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const TARGETS: usize = 10_000;
const CRASHES: usize = 10_000;
const DEPLOYMENTS: usize = 2_000;
const STATEFUL_SETS: usize = 2_000;
const UNKNOWN_OWNERS: usize = 500;

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + seconds).unwrap()
}

fn problem(
    cluster: &Arc<str>,
    kind: ProblemKind,
    subject: ProblemSubject,
    owner: Option<ProblemOwner>,
) -> Problem {
    Problem {
        id: ProblemId {
            cluster: Arc::clone(cluster),
            kind,
            subject,
        },
        owner,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }
}

fn crash(cluster: &Arc<str>, namespace: &str, owner: &str, pod: &str) -> Problem {
    let subject = ProblemSubject::Container {
        namespace: namespace.into(),
        pod: pod.into(),
        pod_uid: Some(format!("uid-{pod}")),
        container: "app".into(),
    };
    let owner = ProblemOwner::workload(WorkloadKind::Deployment, owner);
    problem(cluster, ProblemKind::CrashLoop, subject, Some(owner))
}

fn problems(cluster: &Arc<str>) -> Vec<Problem> {
    let mut problems: Vec<Problem> = (0..CRASHES)
        .map(|i| {
            let owner = format!("web-{}", i % DEPLOYMENTS);
            crash(cluster, "apps", &owner, &format!("pod-{i}"))
        })
        .collect();
    problems.extend((0..STATEFUL_SETS).map(|i| {
        let name = format!("db-{i}");
        let subject = ProblemSubject::Workload {
            kind: WorkloadKind::StatefulSet,
            namespace: "apps".into(),
            name: name.clone(),
            uid: Some(format!("uid-{name}")),
        };
        let owner = ProblemOwner::workload(WorkloadKind::StatefulSet, &name);
        problem(cluster, ProblemKind::WorkloadShort, subject, Some(owner))
    }));
    problems.extend((0..UNKNOWN_OWNERS).map(|i| {
        let mut orphan = crash(
            cluster,
            &format!("ns-{i}"),
            "unknown",
            &format!("orphan-{i}"),
        );
        orphan.owner_known = false;
        orphan
    }));
    problems
}

// Each problem unchanged since the last pass must cost no allocation: only the tables of the pass
// are allocated, a few times each as they grow.
#[test]
fn a_pass_over_unchanged_problems_allocates_nothing_per_problem() {
    const MOST: usize = 200;
    const PASSES: i64 = 20;
    let cluster: Arc<str> = "prod".into();
    let unverified: Vec<AlertKey> = (0..TARGETS)
        .map(|i| {
            AlertKey::external_secret_target(&Subject {
                kind: EsKind::ExternalSecret,
                namespace: Some("apps".into()),
                name: format!("es-{i}"),
                uid: None,
            })
        })
        .collect();
    let problems = problems(&cluster);
    let mut engine = AlertEngine::new(AlertConfig::default());
    let mut pass = |seconds: i64, problems: &[Problem]| {
        let snapshot = ClusterSnapshot::Available {
            problems,
            unchecked: &[],
            unverified: &unverified,
            partial: &[],
            hidden: &[],
        };
        let before = ALLOCATIONS.load(Ordering::Relaxed);
        let started = std::time::Instant::now();
        // The copy a caller keeps in case the pass fails.
        let kept = engine.clone();
        engine.observe(&cluster, at(seconds), snapshot).unwrap();
        let took = started.elapsed();
        let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;
        drop(kept);
        (took, allocations)
    };
    pass(0, &[]);
    // The first two see everything for the first time and fill what can be tracked.
    pass(1, &problems);
    pass(2, &problems);
    let (mut took, mut allocations) = (std::time::Duration::ZERO, 0);
    for second in 3..3 + PASSES {
        let (time, count) = pass(second, &problems);
        took += time;
        allocations = allocations.max(count);
    }
    eprintln!(
        "{} problems and {TARGETS} unverified targets: {:?} and at most {allocations} allocations \
         a pass",
        problems.len(),
        took / u32::try_from(PASSES).unwrap(),
    );
    assert!(allocations < MOST, "{allocations} allocations");
}
