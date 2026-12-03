use flint_core::SafeErrorText;
use flint_core::autoscaler_hold::{HoldState, ReplicaRange};
use flint_core::blast_radius::{
    Autoscaler, AutoscalerKind, BlastRadius, Budget, Count, DrainPods, Found, Gap, Held, Volume,
};

use super::lines;

fn exactly(n: usize) -> Count {
    Count { n, at_least: false }
}

// covers #1072: a Namespace's deletion says what was counted, what it holds none of, what could
// not be counted, and that other kinds go too.
#[test]
fn a_namespace_says_its_counts_and_its_gaps() {
    let blast = BlastRadius::Namespace(vec![
        Held {
            kind: "Pods",
            count: Ok(exactly(12)),
        },
        Held {
            kind: "Deployments",
            count: Ok(exactly(1)),
        },
        Held {
            kind: "Jobs",
            count: Ok(exactly(0)),
        },
        Held {
            kind: "ConfigMaps",
            count: Ok(Count {
                n: 2000,
                at_least: true,
            }),
        },
        Held {
            kind: "Secrets",
            count: Err(Gap::Forbidden),
        },
    ]);
    assert_eq!(
        lines(&blast),
        [
            "Deletes everything in it, now: 12 Pods, 1 Deployment, at least 2000 ConfigMaps.",
            "Holds no Jobs now.",
            "Could not count Secrets (not allowed to read it): what it holds is not fully known.",
            "Other kinds in it, custom resources included, are deleted too.",
        ]
    );
}

// covers #1072: a Namespace whose every count failed never reads as empty.
#[test]
fn a_namespace_that_could_not_be_counted_is_not_empty() {
    let blast = BlastRadius::Namespace(vec![Held {
        kind: "Pods",
        count: Err(Gap::TimedOut),
    }]);
    let text = lines(&blast).join("\n");
    assert!(!text.contains("Holds no"), "{text}");
    assert!(
        text.contains("Could not count Pods (no answer in time)"),
        "{text}"
    );
    assert!(text.contains("not fully known"), "{text}");
}

// covers #1072: a definition's deletion names its custom resources, and a failed count says
// they all go.
#[test]
fn a_definition_names_its_resources() {
    let found = Found {
        count: exactly(7),
        named: (0..5).map(|i| format!("shop/w{i}")).collect(),
    };
    let blast = BlastRadius::Definition {
        kind: "Widget".into(),
        objects: Ok(found),
    };
    assert_eq!(
        lines(&blast),
        [
            "Deletes every Widget with it, in all namespaces: 7 now (shop/w0, shop/w1, shop/w2, \
          shop/w3, shop/w4, and 2 more)."
        ]
    );
    let failed = BlastRadius::Definition {
        kind: "Widget".into(),
        objects: Err(Gap::Failed(SafeErrorText::reduced("boom"))),
    };
    let text = lines(&failed).join("\n");
    assert!(
        text.starts_with("Could not count its Widget objects"),
        "{text}"
    );
    assert!(
        text.ends_with("every one of them is deleted with it."),
        "{text}"
    );
}

// covers #1072: a claim's deletion says whether its volume is reclaimed.
#[test]
fn a_claim_says_whether_its_data_is_kept() {
    let bound = |policy: &str| {
        lines(&BlastRadius::Claim(Ok(Volume::Bound {
            name: "pv-1".into(),
            policy: policy.into(),
        })))
        .join("\n")
    };
    assert!(bound("Delete").contains("deleted with it (reclaim policy Delete): its data is lost"));
    assert!(bound("Retain").contains("is kept (reclaim policy Retain)"));
    assert!(bound("Recycle").contains("its data is lost"));
    assert!(bound("Odd").contains("may be lost"));
    assert_eq!(
        lines(&BlastRadius::Claim(Ok(Volume::Unbound))),
        ["No volume is bound to it."]
    );
    let unread = lines(&BlastRadius::Claim(Err(Gap::Forbidden))).join("\n");
    assert!(
        unread.contains("whether its data is kept is not known"),
        "{unread}"
    );
}

fn autoscaler(kind: AutoscalerKind, state: HoldState) -> Autoscaler {
    Autoscaler {
        kind,
        namespace: "shop".into(),
        name: "web".into(),
        state,
    }
}

// covers #1072: a scale names each autoscaler that will override the count, says so when none
// does, and says when one could not be read.
#[test]
fn a_scale_warns_of_its_autoscalers() {
    let range = HoldState::Range {
        now: ReplicaRange { min: 2, max: 10 },
        saved: None,
    };
    let blast = BlastRadius::Scale {
        autoscalers: Ok(vec![autoscaler(
            AutoscalerKind::HorizontalPodAutoscaler,
            range,
        )]),
        scaled_objects: Some(Ok(vec![autoscaler(
            AutoscalerKind::ScaledObject,
            HoldState::Paused,
        )])),
    };
    let text = lines(&blast);
    assert_eq!(text.len(), 2);
    assert!(
        text[0].starts_with("HorizontalPodAutoscaler shop/web scales it between")
            && text[0].ends_with("it will override this count."),
        "{text:?}"
    );
    assert_eq!(
        text[1],
        "KEDA ScaledObject shop/web is paused: it keeps this count until it is resumed."
    );
    let none = BlastRadius::Scale {
        autoscalers: Ok(Vec::new()),
        scaled_objects: None,
    };
    assert_eq!(lines(&none), ["No HorizontalPodAutoscaler targets it."]);
    let unread = BlastRadius::Scale {
        autoscalers: Ok(Vec::new()),
        scaled_objects: Some(Err(Gap::TimedOut)),
    };
    assert_eq!(
        lines(&unread),
        [
            "Could not read its KEDA ScaledObjects (no answer in time): one may override this \
          count."
        ]
    );
}

// covers #1072: a drain counts what it evicts and leaves, and names the budgets that keep pods
// on the node.
#[test]
fn a_drain_counts_and_names_its_budgets() {
    let blast = BlastRadius::Drain {
        pods: Ok(DrainPods {
            evicted: 3,
            unmanaged: 1,
            local_storage: 0,
            skipped: 2,
        }),
        budgets: Ok(vec![
            Budget {
                namespace: "shop".into(),
                name: "web".into(),
                allowed: 0,
                pods: vec!["shop/web-1".into(), "shop/web-2".into()],
            },
            Budget {
                namespace: "shop".into(),
                name: "api".into(),
                allowed: 1,
                pods: vec!["shop/api-1".into(), "shop/api-2".into()],
            },
        ]),
    };
    assert_eq!(
        lines(&blast),
        [
            "Evicts 3 pods now.",
            "Leaves 1 pod without a controller, 2 pods of DaemonSets or mirrors on the node.",
            "PodDisruptionBudget shop/web allows no disruption now: 2 pods it covers stay on the \
             node (shop/web-1, shop/web-2).",
            "PodDisruptionBudget shop/api allows 1 now for 2 pods it covers: 1 may stay on the \
             node (shop/api-1, shop/api-2).",
        ]
    );
}

// covers #1072: a drain whose pods or budgets could not be read says so.
#[test]
fn a_drain_that_could_not_be_read_says_so() {
    let unlisted = BlastRadius::Drain {
        pods: Err(Gap::Forbidden),
        budgets: Err(Gap::Forbidden),
    };
    assert_eq!(
        lines(&unlisted),
        [
            "Could not list the node's pods (not allowed to read it): how many it evicts is not \
          known."
        ]
    );
    let no_budgets = BlastRadius::Drain {
        pods: Ok(DrainPods {
            evicted: 1,
            ..DrainPods::default()
        }),
        budgets: Err(Gap::TimedOut),
    };
    assert_eq!(
        lines(&no_budgets),
        [
            "Evicts 1 pod now.",
            "Could not read PodDisruptionBudgets (no answer in time): some pods may stay on the \
             node.",
        ]
    );
}

#[test]
fn nothing_read_says_nothing() {
    assert!(lines(&BlastRadius::None).is_empty());
}
