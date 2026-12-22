use flint_core::SafeErrorText;
use flint_core::autoscaler_hold::{HoldState, ReplicaRange};
use flint_core::blast_radius::{
    Allowance, Autoscaler, AutoscalerKind, BlastRadius, Budget, Budgets, Count, DrainPods, Found,
    Gap, Held, Overlap, Volume,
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
    let elsewhere = lines(&BlastRadius::Claim(Ok(Volume::NotBoundToIt {
        name: "pv-1".into(),
    })))
    .join("\n");
    assert!(elsewhere.contains("not bound to it now"), "{elsewhere}");
    assert!(!elsewhere.contains("lost"), "{elsewhere}");
    assert!(!elsewhere.contains("kept"), "{elsewhere}");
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
        reports_paused: false,
    }
}

// #1468: a scaler KEDA reports paused with no annotation on it is not said to scale.
#[test]
fn a_scale_says_a_scaler_is_reported_paused() {
    for to in [0, 5] {
        let scaler = Autoscaler {
            reports_paused: true,
            ..autoscaler(AutoscalerKind::ScaledObject, HoldState::Scaling)
        };
        let said = lines(&BlastRadius::Scale {
            to,
            autoscalers: Ok(vec![]),
            scaled_objects: Some(Ok(vec![scaler])),
        })
        .join("\n");
        assert!(said.contains("KEDA reports it paused, but"), "{said}");
        assert!(!said.contains("scales it"), "{said}");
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
        to: 5,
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
        to: 5,
        autoscalers: Ok(Vec::new()),
        scaled_objects: None,
    };
    assert_eq!(lines(&none), ["No HorizontalPodAutoscaler targets it."]);
    let unread = BlastRadius::Scale {
        to: 5,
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

// covers #1072: a scale to 0 never says an HPA with a minimum of 1 or more restores a count:
// Kubernetes turns its scaling off while the target is at 0. KEDA's pause and held count stay
// as they are, and what can scale up from 0 says it may.
#[test]
fn a_scale_to_zero_says_what_each_autoscaler_does_at_zero() {
    let at_zero = |kind, state| {
        lines(&BlastRadius::Scale {
            to: 0,
            autoscalers: Ok(vec![autoscaler(kind, state)]),
            scaled_objects: None,
        })
        .join("\n")
    };
    let hpa = AutoscalerKind::HorizontalPodAutoscaler;
    let keda = AutoscalerKind::ScaledObject;
    for now in [
        ReplicaRange { min: 2, max: 10 },
        ReplicaRange { min: 3, max: 3 },
    ] {
        let text = at_zero(hpa, HoldState::Range { now, saved: None });
        assert_eq!(
            text,
            "HorizontalPodAutoscaler shop/web stops acting while it is at 0: Kubernetes turns its \
             scaling off then, so it stays at 0 until its replicas are raised by hand."
        );
        assert!(!text.contains("set 3 back") && !text.contains("override"));
    }
    let from_zero = at_zero(
        hpa,
        HoldState::Range {
            now: ReplicaRange { min: 0, max: 4 },
            saved: None,
        },
    );
    assert!(
        from_zero.ends_with("it may scale it up from 0."),
        "{from_zero}"
    );
    assert_eq!(
        at_zero(keda, HoldState::Scaling),
        "KEDA ScaledObject shop/web scales it: it may scale it up from 0."
    );
    assert_eq!(
        at_zero(hpa, HoldState::ScaledByKeda),
        "HorizontalPodAutoscaler shop/web, run by KEDA, scales it: it may scale it up from 0."
    );
    assert_eq!(
        at_zero(keda, HoldState::Paused),
        "KEDA ScaledObject shop/web is paused: it keeps this count until it is resumed."
    );
    assert_eq!(
        at_zero(keda, HoldState::Held(2)),
        "KEDA ScaledObject shop/web holds it at 2 replicas: it will set 2 back."
    );
    assert_eq!(
        at_zero(keda, HoldState::Held(0)),
        "KEDA ScaledObject shop/web holds it at 0 replicas, the count asked for."
    );
}

// covers #1072: a drain says what it tries to evict apart from what is expected to go, and
// names the budgets that keep pods on the node, the pods more than one budget covers and the
// budgets still being processed.
#[test]
fn a_drain_counts_and_names_its_budgets() {
    let blast = BlastRadius::Drain {
        pods: Ok(DrainPods {
            attempted: 6,
            unmanaged: 1,
            local_storage: 0,
            skipped: 2,
        }),
        budgets: Ok(Budgets {
            blocking: vec![
                Budget {
                    namespace: "shop".into(),
                    name: "web".into(),
                    allowance: Allowance::Allows(0),
                    pods: vec!["shop/web-1".into(), "shop/web-2".into()],
                },
                Budget {
                    namespace: "shop".into(),
                    name: "api".into(),
                    allowance: Allowance::Allows(1),
                    pods: vec!["shop/api-1".into(), "shop/api-2".into()],
                },
                Budget {
                    namespace: "shop".into(),
                    name: "new".into(),
                    allowance: Allowance::Processing,
                    pods: vec!["shop/new-1".into()],
                },
            ],
            overlapping: vec![Overlap {
                pod: "shop/both".into(),
                budgets: vec!["front".into(), "web".into()],
            }],
        }),
    };
    assert_eq!(
        lines(&blast),
        [
            "Tries to evict 6 pods now.",
            "Leaves 1 pod without a controller, 2 pods of DaemonSets or mirrors on the node.",
            "PodDisruptionBudget shop/web allows no disruption now: 2 pods it covers stay on the \
             node (shop/web-1, shop/web-2).",
            "PodDisruptionBudget shop/api allows 1 now for 2 pods it covers: 1 may stay on the \
             node (shop/api-1, shop/api-2).",
            "PodDisruptionBudget shop/new is still being processed by Kubernetes: evicting the 1 \
             pod it covers is refused until it is (shop/new-1).",
            "Kubernetes refuses to evict 1 pod covered by more than one PodDisruptionBudget: \
             shop/both (front, web).",
            "Expected now: 1 pod evicted, 5 pods kept on the node by PodDisruptionBudgets.",
        ]
    );
    let clear = BlastRadius::Drain {
        pods: Ok(DrainPods {
            attempted: 2,
            ..DrainPods::default()
        }),
        budgets: Ok(Budgets::default()),
    };
    assert_eq!(
        lines(&clear),
        [
            "Tries to evict 2 pods now.",
            "No PodDisruptionBudget blocks them now."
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
            attempted: 1,
            ..DrainPods::default()
        }),
        budgets: Err(Gap::TimedOut),
    };
    let text = lines(&no_budgets);
    assert_eq!(
        text,
        [
            "Tries to evict 1 pod now.",
            "Could not read PodDisruptionBudgets (no answer in time): how many of them are \
             evicted is not known, and some may stay on the node.",
        ]
    );
    assert!(!text.join("\n").contains("Expected"), "{text:?}");
}

#[test]
fn nothing_read_says_nothing() {
    assert!(lines(&BlastRadius::None).is_empty());
}

// covers #1405: a member of a fleet scale says each autoscaler and each kind it could not read as
// one object does; that none targets it is kept apart, for the plan to say once.
#[test]
fn a_fleet_member_keeps_no_autoscaler_apart() {
    let scale = |autoscalers, scaled_objects| BlastRadius::Scale {
        to: 5,
        autoscalers,
        scaled_objects,
    };
    let scaler = || autoscaler(AutoscalerKind::ScaledObject, HoldState::Scaling);
    for (blast, none) in [
        (
            scale(Ok(vec![]), None),
            Some("No HorizontalPodAutoscaler targets it."),
        ),
        (
            scale(Ok(vec![]), Some(Ok(vec![]))),
            Some("No HorizontalPodAutoscaler or KEDA ScaledObject targets it."),
        ),
        (scale(Ok(vec![]), Some(Ok(vec![scaler()]))), None),
        (scale(Err(Gap::Forbidden), Some(Ok(vec![]))), None),
        (scale(Ok(vec![]), Some(Err(Gap::Forbidden))), None),
        (BlastRadius::None, None),
    ] {
        assert_eq!(super::no_autoscaler(&blast), none, "{blast:?}");
        match none {
            Some(none) => {
                assert_eq!(super::lines(&blast), [none]);
                assert!(super::member_lines(&blast).is_empty());
            }
            None => assert_eq!(super::member_lines(&blast), super::lines(&blast)),
        }
    }
}
