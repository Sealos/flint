use super::ConditionHealth::{Failing, Healthy, Neutral, Warning};
use super::*;

fn of(type_: &str, status: &str) -> ConditionHealth {
    condition_health(type_, status, None)
}

#[test]
fn keda_fallback_is_failing_when_true_and_healthy_when_false() {
    assert_eq!(of("Fallback", "True"), Failing);
    assert_eq!(of("Fallback", "False"), Healthy);
}

#[test]
fn states_and_unknown_types_are_neutral_either_way() {
    for type_ in [
        "Paused",
        "Drifted",
        "Consolidatable",
        "Active",
        "Suspended",
        "Reconciling",
        "SomethingNew",
    ] {
        for status in ["True", "False", "Unknown"] {
            assert_eq!(of(type_, status), Neutral, "{type_} {status}");
        }
    }
}

#[test]
fn a_known_type_with_an_unknown_status_is_neutral() {
    assert_eq!(of("Ready", "Unknown"), Neutral);
    assert_eq!(of("MemoryPressure", "Unknown"), Neutral);
}

#[test]
fn an_hpa_is_limited_only_above_its_maximum() {
    let limited = |status, reason| condition_health("ScalingLimited", status, Some(reason));
    assert_eq!(limited("True", "TooManyReplicas"), Warning);
    assert_eq!(limited("True", "TooFewReplicas"), Neutral);
    assert_eq!(limited("False", "DesiredWithinRange"), Neutral);
}

#[test]
fn a_target_scaled_to_zero_is_not_a_failing_hpa() {
    let active = |reason| condition_health("ScalingActive", "False", Some(reason));
    assert_eq!(active("ScalingDisabled"), Neutral);
    assert_eq!(active("FailedGetResourceMetric"), Failing);
    assert_eq!(of("AbleToScale", "False"), Failing);
}

#[test]
fn pressures_and_readiness_keep_their_polarity() {
    for type_ in [
        "MemoryPressure",
        "Failed",
        "FailureTarget",
        "ReplicaFailure",
    ] {
        assert_eq!(of(type_, "True"), Failing, "{type_}");
        assert_eq!(of(type_, "False"), Healthy, "{type_}");
    }
    for type_ in ["Ready", "Available", "ContainersReady", "Registered"] {
        assert_eq!(of(type_, "True"), Healthy, "{type_}");
        assert_eq!(of(type_, "False"), Failing, "{type_}");
    }
    let not_ready = |type_, reason| condition_health(type_, "False", Some(reason));
    for type_ in ["Ready", "ContainersReady"] {
        assert_eq!(not_ready(type_, "PodCompleted"), Neutral, "{type_}");
        assert_eq!(not_ready(type_, "ContainersNotReady"), Failing, "{type_}");
        assert_eq!(not_ready(type_, "PodFailed"), Failing, "{type_}");
    }
    assert_eq!(not_ready("Available", "PodCompleted"), Failing);
    for type_ in ["Complete", "PodReadyToStartContainers"] {
        assert_eq!(of(type_, "True"), Healthy, "{type_}");
        assert_eq!(of(type_, "False"), Neutral, "{type_}");
    }
}
