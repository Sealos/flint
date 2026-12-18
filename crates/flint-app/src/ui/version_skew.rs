//! Kubernetes versions already read by the clusters' feeds.

use std::collections::BTreeMap;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::*;

fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Newest major.minor first, ignoring patch and vendor builds. Only compare clusters
/// with a readable version, and name those behind the newest one seen.
pub(super) fn summary<'a>(
    clusters: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Option<String> {
    let mut groups = BTreeMap::new();
    let mut unread = 0;
    for (name, version) in clusters {
        if let Some(key) = version.and_then(major_minor) {
            groups.entry(key).or_insert_with(Vec::new).push(name);
        } else {
            unread += 1;
        }
    }
    let newest = *groups.last_key_value()?.0;
    let mut counts = Vec::new();
    let mut behind = Vec::new();
    for (key, names) in groups.into_iter().rev() {
        let (major, minor) = key;
        counts.push(format!("{major}.{minor} ({})", names.len()));
        if key != newest {
            behind.extend(names);
        }
    }
    let mut parts = vec![format!("Kubernetes {}", counts.join(", "))];
    if !behind.is_empty() {
        behind.sort_unstable();
        parts.push(format!(
            "Behind {}.{}: {}",
            newest.0,
            newest.1,
            behind.join(", ")
        ));
    }
    if unread > 0 {
        parts.push(format!("{unread} not read yet"));
    }
    Some(parts.join(" · "))
}

pub(super) fn render(line: String, theme: &Theme) -> impl IntoElement {
    div()
        .id("kubernetes-versions")
        .aria_label(line.clone())
        .text_sm()
        .text_color(theme.muted_foreground)
        .child(line)
        .test_support()
}

#[cfg(test)]
mod tests {
    use super::summary;

    #[test]
    fn compares_numbers_and_groups_patch_and_vendor_builds() {
        assert_eq!(
            summary([
                ("west", Some("v1.9.4")),
                ("north", Some("1.10.1")),
                ("east", Some("v1.10.0-gke.42")),
                ("south", Some("2.0")),
                ("waiting", None),
                ("unknown", Some("unknown")),
            ])
            .as_deref(),
            Some(
                "Kubernetes 2.0 (1), 1.10 (2), 1.9 (1) · Behind 2.0: east, north, west · 2 not read yet"
            )
        );
    }

    #[test]
    fn shows_one_group_without_a_behind_list() {
        assert_eq!(
            summary([("a", Some("v1.35.0")), ("b", Some("1.35.2"))]).as_deref(),
            Some("Kubernetes 1.35 (2)")
        );
    }

    #[test]
    fn hides_the_line_until_a_version_is_read() {
        assert_eq!(summary([]), None);
        assert_eq!(summary([("a", None), ("b", Some("v1"))]), None);
    }
}
