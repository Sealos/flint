//! What a write confirmation says a change reaches beyond its object (#1072), worded from the
//! review's live reads ([`BlastRadius`]). A read that failed is said as not read, with why, and
//! what that leaves unknown: it is never worded as nothing affected.

use flint_core::autoscaler_hold::HoldState;
use flint_core::blast_radius::{
    Allowance, Autoscaler, AutoscalerKind, BlastRadius, Budget, Budgets, Count, DrainPods, Found,
    Gap, Held, NAMED, Overlap, Reading, Volume,
};
use flint_core::display::single_line;

use super::resource_actions::range_text;

/// The lines a confirmation says about `blast`, after what the action does.
pub(in crate::ui) fn lines(blast: &BlastRadius) -> Vec<String> {
    match blast {
        BlastRadius::Namespace(held) => namespace_lines(held),
        BlastRadius::Definition { kind, objects } => vec![definition_line(kind, objects)],
        BlastRadius::Claim(volume) => vec![claim_line(volume)],
        BlastRadius::Scale {
            to,
            autoscalers,
            scaled_objects,
        } => match no_autoscaler(blast) {
            Some(none) => vec![none.to_owned()],
            None => scale_lines(*to, autoscalers, scaled_objects.as_ref()),
        },
        BlastRadius::Drain { pods, budgets } => drain_lines(pods, budgets),
        _ => Vec::new(),
    }
}

/// `n` of `kind` (plural, as `Pods`), "1 Pod", or "at least 2000 Pods".
fn counted(count: Count, plural: &str) -> String {
    let at_least = if count.at_least { "at least " } else { "" };
    let kind = if count.n == 1 && !count.at_least {
        plural.strip_suffix('s').unwrap_or(plural)
    } else {
        plural
    };
    format!("{at_least}{} {kind}", count.n)
}

fn gap_text(gap: &Gap) -> String {
    single_line(&gap.to_string())
}

fn namespace_lines(held: &[Held]) -> Vec<String> {
    let some: Vec<String> = held
        .iter()
        .filter_map(|h| match &h.count {
            Ok(count) if count.n > 0 => Some(counted(*count, h.kind)),
            _ => None,
        })
        .collect();
    let none: Vec<&str> = held
        .iter()
        .filter(|h| matches!(&h.count, Ok(count) if count.n == 0))
        .map(|h| h.kind)
        .collect();
    let mut lines = vec![if some.is_empty() {
        "Deletes everything in it.".to_owned()
    } else {
        format!("Deletes everything in it, now: {}.", some.join(", "))
    }];
    if !none.is_empty() {
        lines.push(format!("Holds no {} now.", none.join(", ")));
    }
    let gaps: Vec<String> = held
        .iter()
        .filter_map(|h| match &h.count {
            Err(gap) => Some(format!("{} ({})", h.kind, gap_text(gap))),
            Ok(_) => None,
        })
        .collect();
    if !gaps.is_empty() {
        lines.push(format!(
            "Could not count {}: what it holds is not fully known.",
            gaps.join(", ")
        ));
    }
    lines.push("Other kinds in it, custom resources included, are deleted too.".to_owned());
    lines
}

/// The first named objects, and how many more.
fn named_text(found: &Found) -> String {
    let mut named: Vec<String> = found.named.iter().map(|n| single_line(n)).collect();
    let more = found.count.n.saturating_sub(named.len().min(NAMED));
    if more > 0 {
        let at_least = if found.count.at_least {
            "at least "
        } else {
            ""
        };
        named.push(format!("and {at_least}{more} more"));
    }
    named.join(", ")
}

fn definition_line(kind: &str, objects: &Reading<Found>) -> String {
    let kind = single_line(kind);
    match objects {
        Ok(found) if found.count.n == 0 => {
            format!("No {kind} exists now, in any namespace.")
        }
        Ok(found) => {
            let at_least = if found.count.at_least {
                "at least "
            } else {
                ""
            };
            format!(
                "Deletes every {kind} with it, in all namespaces: {at_least}{} now ({}).",
                found.count.n,
                named_text(found)
            )
        }
        Err(gap) => format!(
            "Could not count its {kind} objects ({}): every one of them is deleted with it.",
            gap_text(gap)
        ),
    }
}

fn claim_line(volume: &Reading<Volume>) -> String {
    match volume {
        Ok(Volume::Unbound) => "No volume is bound to it.".to_owned(),
        Ok(Volume::Missing { name }) => format!(
            "It names volume {}, which does not exist now.",
            single_line(name)
        ),
        Ok(Volume::Bound { name, policy }) => {
            let name = single_line(name);
            match policy.as_str() {
                "Delete" => format!(
                    "Its volume {name} is deleted with it (reclaim policy Delete): its data is \
                     lost."
                ),
                "Retain" => format!(
                    "Its volume {name} is kept (reclaim policy Retain): its data stays until \
                     the volume is removed."
                ),
                "Recycle" => format!(
                    "Its volume {name} is scrubbed for reuse (reclaim policy Recycle): its data \
                     is lost."
                ),
                other => format!(
                    "Its volume {name} has reclaim policy {}, which Flint does not know: its \
                     data may be lost.",
                    single_line(other)
                ),
            }
        }
        Ok(Volume::NotBoundToIt { name }) => format!(
            "It names volume {}, but that volume is not bound to it now: its reclaim policy does \
             not apply to this deletion.",
            single_line(name)
        ),
        Ok(_) => "What happens to its volume is not known: its data may be lost.".to_owned(),
        Err(gap) => format!(
            "Could not read its volume ({}): whether its data is kept is not known.",
            gap_text(gap)
        ),
    }
}

fn autoscaler_name(autoscaler: &Autoscaler) -> String {
    let kind = match autoscaler.kind {
        AutoscalerKind::HorizontalPodAutoscaler => "HorizontalPodAutoscaler",
        AutoscalerKind::ScaledObject => "KEDA ScaledObject",
    };
    format!(
        "{kind} {}/{}",
        single_line(&autoscaler.namespace),
        single_line(&autoscaler.name)
    )
}

/// An autoscaler holding the count at `n`, against the count `to` asked for.
fn held_line(name: &str, n: u32, to: u32) -> String {
    if n == to {
        format!("{name} holds it at {n} replicas, the count asked for.")
    } else {
        format!("{name} holds it at {n} replicas: it will set {n} back.")
    }
}

/// What one autoscaler does to the count `to` set by hand. At 0 a HorizontalPodAutoscaler with
/// a minimum of 1 or more stops acting (Kubernetes turns scaling off for a target at 0), so the
/// count stays at 0 until raised by hand; KEDA can still scale up from 0.
fn autoscaler_line(autoscaler: &Autoscaler, to: u32) -> String {
    let name = autoscaler_name(autoscaler);
    match autoscaler.state {
        HoldState::Range { now, .. } if to == 0 && now.min > 0 => format!(
            "{name} stops acting while it is at 0: Kubernetes turns its scaling off then, so it \
             stays at 0 until its replicas are raised by hand."
        ),
        HoldState::Range { now, .. } if to == 0 => format!(
            "{name} scales it between {}: it may scale it up from 0.",
            range_text(now)
        ),
        HoldState::Range { now, .. } => match now.fixed() {
            Some(n) => held_line(&name, n, to),
            None => format!(
                "{name} scales it between {}: it will override this count.",
                range_text(now)
            ),
        },
        // No annotation pauses it, so it may scale again at any time: that it does is not said.
        HoldState::Scaling if autoscaler.reports_paused => format!(
            "{name} targets it. KEDA reports it paused, but it has no paused or paused-replicas \
             annotation: it may override this count."
        ),
        HoldState::ScaledByKeda | HoldState::Scaling if to == 0 => {
            let by = if autoscaler.state == HoldState::ScaledByKeda {
                ", run by KEDA,"
            } else {
                ""
            };
            format!("{name}{by} scales it: it may scale it up from 0.")
        }
        HoldState::ScaledByKeda => {
            format!("{name}, run by KEDA, scales it: it will override this count.")
        }
        HoldState::Scaling => format!("{name} scales it: it will override this count."),
        HoldState::Paused => {
            format!("{name} is paused: it keeps this count until it is resumed.")
        }
        HoldState::Held(n) => held_line(&name, n, to),
        _ => format!("{name} targets it, in a state Flint can't read: it may override this count."),
    }
}

/// What a scale of a workload no autoscaler targets says, once every kind the cluster serves was
/// read: `None` when one targets it, or when that is not known.
pub(in crate::ui) fn no_autoscaler(blast: &BlastRadius) -> Option<&'static str> {
    let BlastRadius::Scale {
        autoscalers,
        scaled_objects,
        ..
    } = blast
    else {
        return None;
    };
    let none = |reading: &Reading<Vec<Autoscaler>>| reading.as_ref().is_ok_and(Vec::is_empty);
    match scaled_objects {
        _ if !none(autoscalers) => None,
        Some(scaled) => {
            none(scaled).then_some("No HorizontalPodAutoscaler or KEDA ScaledObject targets it.")
        }
        None => Some("No HorizontalPodAutoscaler targets it."),
    }
}

/// [`lines`] for one cluster of several, without the line a plan says once for all of them
/// ([`no_autoscaler`]).
pub(in crate::ui) fn member_lines(blast: &BlastRadius) -> Vec<String> {
    match no_autoscaler(blast) {
        Some(_) => Vec::new(),
        None => lines(blast),
    }
}

fn scale_lines(
    to: u32,
    autoscalers: &Reading<Vec<Autoscaler>>,
    scaled_objects: Option<&Reading<Vec<Autoscaler>>>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (reading, kinds) in [
        (Some(autoscalers), "HorizontalPodAutoscalers"),
        (scaled_objects, "KEDA ScaledObjects"),
    ] {
        match reading {
            None => {}
            Some(Ok(found)) => {
                lines.extend(found.iter().map(|a| autoscaler_line(a, to)));
            }
            Some(Err(gap)) => {
                lines.push(format!(
                    "Could not read its {kinds} ({}): one may override this count.",
                    gap_text(gap)
                ));
            }
        }
    }
    lines
}

fn pods(n: usize) -> String {
    match n {
        1 => "1 pod".to_owned(),
        n => format!("{n} pods"),
    }
}

/// The pods a budget's line names: the first few, and how many more.
fn budget_pods(budget: &Budget) -> String {
    let mut named: Vec<String> = budget
        .pods
        .iter()
        .take(NAMED)
        .map(|p| single_line(p))
        .collect();
    if budget.pods.len() > NAMED {
        named.push(format!("and {} more", budget.pods.len() - NAMED));
    }
    named.join(", ")
}

fn budget_line(budget: &Budget) -> String {
    let name = format!(
        "PodDisruptionBudget {}/{}",
        single_line(&budget.namespace),
        single_line(&budget.name)
    );
    let covered = budget.pods.len();
    match budget.allowance {
        Allowance::Processing => format!(
            "{name} is still being processed by Kubernetes: evicting the {} it covers is \
             refused until it is ({}).",
            pods(covered),
            budget_pods(budget)
        ),
        Allowance::Allows(0) => format!(
            "{name} allows no disruption now: {} it covers stay on the node ({}).",
            pods(covered),
            budget_pods(budget)
        ),
        Allowance::Allows(allowed) => format!(
            "{name} allows {allowed} now for {} it covers: {} may stay on the node ({}).",
            pods(covered),
            budget.kept(),
            budget_pods(budget)
        ),
    }
}

/// The pods more than one budget covers, which Kubernetes refuses to evict.
fn overlap_line(overlapping: &[Overlap]) -> String {
    let mut named: Vec<String> = overlapping
        .iter()
        .take(NAMED)
        .map(|o| {
            let budgets: Vec<String> = o.budgets.iter().map(|b| single_line(b)).collect();
            format!("{} ({})", single_line(&o.pod), budgets.join(", "))
        })
        .collect();
    if overlapping.len() > NAMED {
        named.push(format!("and {} more", overlapping.len() - NAMED));
    }
    format!(
        "Kubernetes refuses to evict {} covered by more than one PodDisruptionBudget: {}.",
        pods(overlapping.len()),
        named.join(", ")
    )
}

fn drain_lines(counted: &Reading<DrainPods>, budgets: &Reading<Budgets>) -> Vec<String> {
    let counted = match counted {
        Ok(counted) => counted,
        Err(gap) => {
            return vec![format!(
                "Could not list the node's pods ({}): how many it evicts is not known.",
                gap_text(gap)
            )];
        }
    };
    let mut lines = vec![format!("Tries to evict {} now.", pods(counted.attempted))];
    let mut left = Vec::new();
    if counted.unmanaged > 0 {
        left.push(format!("{} without a controller", pods(counted.unmanaged)));
    }
    if counted.local_storage > 0 {
        left.push(format!(
            "{} with emptyDir data",
            pods(counted.local_storage)
        ));
    }
    if counted.skipped > 0 {
        left.push(format!(
            "{} of DaemonSets or mirrors",
            pods(counted.skipped)
        ));
    }
    if !left.is_empty() {
        lines.push(format!("Leaves {} on the node.", left.join(", ")));
    }
    if counted.attempted == 0 {
        return lines;
    }
    match budgets {
        Ok(budgets) if budgets.kept() == 0 => {
            lines.push("No PodDisruptionBudget blocks them now.".to_owned());
        }
        Ok(budgets) => {
            lines.extend(budgets.blocking.iter().map(budget_line));
            if !budgets.overlapping.is_empty() {
                lines.push(overlap_line(&budgets.overlapping));
            }
            let kept = budgets.kept().min(counted.attempted);
            lines.push(format!(
                "Expected now: {} evicted, {} kept on the node by PodDisruptionBudgets.",
                pods(counted.attempted - kept),
                pods(kept)
            ));
        }
        Err(gap) => lines.push(format!(
            "Could not read PodDisruptionBudgets ({}): how many of them are evicted is not \
             known, and some may stay on the node.",
            gap_text(gap)
        )),
    }
    lines
}

#[cfg(test)]
#[path = "blast_text_tests.rs"]
mod tests;
