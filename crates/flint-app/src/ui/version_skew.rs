//! Kubernetes versions already read by the clusters' feeds.

use std::collections::BTreeMap;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::*;

/// A major and minor version, ignoring patch and vendor builds.
pub(super) type MajorMinor = (u32, u32);

fn major_minor(version: &str) -> Option<MajorMinor> {
    let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Filter clusters by the Kubernetes version read from them. The summary counts by the same
/// rule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum VersionFilter {
    #[default]
    All,
    Minor(MajorMinor),
    /// No readable version yet.
    Unread,
}

impl VersionFilter {
    /// The one group a cluster whose feed read `version` is in.
    fn of(version: Option<&str>) -> Self {
        version
            .and_then(major_minor)
            .map_or(Self::Unread, Self::Minor)
    }

    pub(super) fn matches(self, version: Option<&str>) -> bool {
        self == Self::All || self == Self::of(version)
    }

    /// `all`, `unread` or the version, as [`super::registry::FilterHomeVersion`] names it.
    pub(super) fn id(self) -> String {
        match self {
            Self::All => "all".to_owned(),
            Self::Minor((major, minor)) => format!("{major}.{minor}"),
            Self::Unread => "unread".to_owned(),
        }
    }

    pub(super) fn from_id(id: &str) -> Option<Self> {
        match id {
            "all" => Some(Self::All),
            "unread" => Some(Self::Unread),
            version => major_minor(version).map(Self::Minor),
        }
    }

    pub(super) fn label(self) -> String {
        match self {
            Self::All => "All versions".to_owned(),
            Self::Minor(_) => format!("Kubernetes {}", self.id()),
            Self::Unread => "Version not read yet".to_owned(),
        }
    }
}

/// How the clusters' versions differ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Skew {
    /// How many clusters run each version, newest first; never empty.
    pub versions: Vec<(MajorMinor, usize)>,
    /// The context and shown name of each cluster behind the newest version, by shown name.
    pub behind: Vec<(String, String)>,
    /// Clusters with no readable version yet.
    pub unread: usize,
}

/// Newest major.minor first. Only compares clusters with a readable version, and names those
/// behind the newest one seen. Each cluster is its context, its shown name and its version.
pub(super) fn summary<'a>(
    clusters: impl IntoIterator<Item = (&'a str, &'a str, Option<&'a str>)>,
) -> Option<Skew> {
    let mut groups = BTreeMap::new();
    let mut unread = 0;
    for (cluster, shown, version) in clusters {
        match VersionFilter::of(version) {
            VersionFilter::Minor(key) => groups
                .entry(key)
                .or_insert_with(Vec::new)
                .push((cluster.to_owned(), shown.to_owned())),
            VersionFilter::All | VersionFilter::Unread => unread += 1,
        }
    }
    let newest = *groups.last_key_value()?.0;
    let versions = groups
        .iter()
        .rev()
        .map(|(key, clusters)| (*key, clusters.len()))
        .collect();
    let mut behind: Vec<_> = groups
        .into_iter()
        .filter(|(key, _)| *key != newest)
        .flat_map(|(_, clusters)| clusters)
        .collect();
    behind.sort_unstable_by(|a, b| (&a.1, &a.0).cmp(&(&b.1, &b.0)));
    Some(Skew {
        versions,
        behind,
        unread,
    })
}

impl Skew {
    /// "Behind 1.37:", before the clusters' names.
    pub(super) fn behind_label(&self) -> String {
        let (major, minor) = self.versions[0].0;
        format!("Behind {major}.{minor}:")
    }

    pub(super) fn unread_label(&self) -> String {
        format!("{} not read yet", self.unread)
    }

    pub(super) fn line(&self) -> String {
        let counts: Vec<String> = self
            .versions
            .iter()
            .map(|((major, minor), count)| format!("{major}.{minor} ({count})"))
            .collect();
        let mut parts = vec![format!("Kubernetes {}", counts.join(", "))];
        if !self.behind.is_empty() {
            let names: Vec<&str> = self
                .behind
                .iter()
                .map(|(_, shown)| shown.as_str())
                .collect();
            parts.push(format!("{} {}", self.behind_label(), names.join(", ")));
        }
        if self.unread > 0 {
            parts.push(self.unread_label());
        }
        parts.join(" · ")
    }
}

/// The versions as plain text, for a screen with no cluster filter.
pub(super) fn render(skew: &Skew, theme: &Theme) -> impl IntoElement + use<> {
    let line = skew.line();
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
    use super::{VersionFilter, summary};

    fn line(clusters: &[(&str, Option<&str>)]) -> Option<String> {
        summary(
            clusters
                .iter()
                .map(|&(shown, version)| ("context", shown, version)),
        )
        .map(|skew| skew.line())
    }

    #[test]
    fn compares_numbers_and_groups_patch_and_vendor_builds() {
        assert_eq!(
            line(&[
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
            line(&[("a", Some("v1.35.0")), ("b", Some("1.35.2"))]).as_deref(),
            Some("Kubernetes 1.35 (2)")
        );
    }

    #[test]
    fn hides_the_line_until_a_version_is_read() {
        assert_eq!(line(&[]), None);
        assert_eq!(line(&[("a", None), ("b", Some("v1"))]), None);
    }

    // Each count is the number of clusters its filter keeps.
    #[test]
    fn every_count_matches_its_filter() {
        let versions = [
            Some("v1.37.1"),
            Some("1.37.0-eks"),
            Some("v1.35.2"),
            Some("unknown"),
            None,
        ];
        let skew = summary(versions.map(|version| ("a", "a", version))).unwrap();
        let kept = |filter: VersionFilter| versions.iter().filter(|v| filter.matches(**v)).count();
        for &(version, count) in &skew.versions {
            assert_eq!(kept(VersionFilter::Minor(version)), count);
        }
        assert_eq!(kept(VersionFilter::Unread), skew.unread);
        assert_eq!(kept(VersionFilter::All), versions.len());
    }

    #[test]
    fn a_filter_is_found_by_its_id() {
        for filter in [
            VersionFilter::All,
            VersionFilter::Unread,
            VersionFilter::Minor((1, 37)),
        ] {
            assert_eq!(VersionFilter::from_id(&filter.id()), Some(filter));
        }
        assert_eq!(VersionFilter::from_id("newest"), None);
    }
}
