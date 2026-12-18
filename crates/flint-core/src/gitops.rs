//! Which GitOps controller manages an object, read from the labels and annotations Argo CD and
//! Flux set on what they apply (#211), and, for showing only, the plain Helm release that
//! installed it. Metadata only: no API calls, and sync state, paused syncs and Argo CD's
//! `ignoreDifferences` are not evaluated.

use serde_json::Value;

const ARGO_TRACKING_ID: &str = "argocd.argoproj.io/tracking-id";
const ARGO_INSTANCE: &str = "argocd.argoproj.io/instance";
const APP_INSTANCE: &str = "app.kubernetes.io/instance";
/// What names an Argo CD application whose name cannot be read from its tracking id.
const UNNAMED_APP: &str = "unknown application";
/// What names a Flux Kustomization whose name cannot be read.
const UNNAMED_KUSTOMIZATION: &str = "unknown kustomization";
/// What names a Flux HelmRelease whose name cannot be read.
const UNNAMED_RELEASE: &str = "unknown release";
const FLUX_KUSTOMIZE: (&str, &str) = (
    "kustomize.toolkit.fluxcd.io/name",
    "kustomize.toolkit.fluxcd.io/namespace",
);
const FLUX_HELM: (&str, &str) = (
    "helm.toolkit.fluxcd.io/name",
    "helm.toolkit.fluxcd.io/namespace",
);
/// The annotations Helm 3 sets on everything a release installs. The
/// `app.kubernetes.io/managed-by: Helm` label is not read: charts set it themselves, also when
/// Argo CD renders them with `helm template`, which sets no annotation.
pub const HELM_RELEASE_ANNOTATIONS: (&str, &str) = (
    "meta.helm.sh/release-name",
    "meta.helm.sh/release-namespace",
);

/// The kind of thing that manages an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    ArgoCd,
    FluxKustomization,
    FluxHelmRelease,
    /// The External Secrets Operator, which syncs a Secret from an `ExternalSecret`. It may
    /// overwrite or recreate the Secret, so a change is warned about as it is for GitOps.
    ExternalSecrets,
    /// A plain Helm release. Helm does not put back a change made by hand (only the release's
    /// next upgrade may overwrite it), so it is shown but never warned about: the live readers
    /// that feed write warnings do not return it.
    Helm,
}

/// The controller's object that manages this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedBy {
    pub manager: Manager,
    /// Empty when only the tool is known.
    pub name: String,
    pub namespace: Option<String>,
}

impl std::fmt::Display for ManagedBy {
    /// `Argo CD: web`, `Flux: flux-system/apps`, `Flux HelmRelease: flux-system/web` or
    /// `Helm release: shop/web`; just the tool, such as `Argo CD`, without a name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.manager {
            Manager::ArgoCd => "Argo CD",
            Manager::FluxKustomization => "Flux",
            Manager::FluxHelmRelease => "Flux HelmRelease",
            Manager::ExternalSecrets => "External Secrets",
            Manager::Helm => "Helm release",
        })?;
        if self.name.is_empty() {
            return Ok(());
        }
        f.write_str(": ")?;
        if let Some(namespace) = &self.namespace {
            write!(f, "{namespace}/")?;
        }
        f.write_str(&self.name)
    }
}

/// A value safe to show as a name. Annotations hold any text, and this one is shown to agents on
/// a line of its own, so anything but a plain Kubernetes-style name counts as absent.
fn is_plain_name(value: &str) -> bool {
    (1..=253).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The Helm release that installed an object, as its annotations name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmRelease {
    pub namespace: String,
    pub name: String,
}

impl From<HelmRelease> for ManagedBy {
    fn from(release: HelmRelease) -> Self {
        ManagedBy {
            manager: Manager::Helm,
            name: release.name,
            namespace: Some(release.namespace),
        }
    }
}

/// The Helm release named by an object's `meta.helm.sh` annotations, given a lookup in its
/// annotations. Both must be plain names. Objects a Flux HelmRelease installs carry them too.
pub fn helm_release<'a>(read: impl Fn(&str) -> Option<&'a str>) -> Option<HelmRelease> {
    let (name_key, namespace_key) = HELM_RELEASE_ANNOTATIONS;
    let plain = |key: &str| {
        read(key)
            .filter(|value| is_plain_name(value))
            .map(str::to_owned)
    };
    Some(HelmRelease {
        name: plain(name_key)?,
        namespace: plain(namespace_key)?,
    })
}

/// [`helm_release`] for an object as JSON, from its annotations only.
pub fn helm_release_of(object: &Value) -> Option<HelmRelease> {
    let annotations = object.get("metadata")?.get("annotations")?;
    helm_release(|key| annotations.get(key)?.as_str())
}

/// Which object is being asked about, to compare with what a tracking id names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Identity<'a> {
    /// `None` when the object has no `apiVersion`; the core group is `Some("")`.
    pub group: Option<&'a str>,
    /// Empty when unknown, and then not compared.
    pub kind: &'a str,
    pub namespace: Option<&'a str>,
    pub name: &'a str,
}

impl<'a> Identity<'a> {
    /// Reads it from an object as JSON.
    pub fn of(object: &'a Value) -> Self {
        let metadata = object.get("metadata");
        let text = |value: Option<&'a Value>| value.and_then(Value::as_str);
        Identity {
            group: text(object.get("apiVersion"))
                .map(|version| version.rsplit_once('/').map_or("", |(group, _)| group)),
            kind: text(object.get("kind")).unwrap_or_default(),
            namespace: text(metadata.and_then(|m| m.get("namespace"))),
            name: text(metadata.and_then(|m| m.get("name"))).unwrap_or_default(),
        }
    }
}

/// What an Argo CD tracking id says about the object carrying it.
#[derive(Debug, PartialEq, Eq)]
enum Tracking<'a> {
    /// It names this object, tracked by this application.
    App(&'a str),
    /// It names another object, tracked by this application: copied, as a Deployment's
    /// annotations are to its ReplicaSets, or by a controller into another namespace.
    Copied(&'a str),
    /// Replaced by a redaction mask, so it says nothing.
    Masked,
    Unreadable,
}

/// Whether `value` is a placeholder put in place of a hidden value, not the value itself.
fn is_masked(value: &str) -> bool {
    value == "<redacted>" || value.starts_with("[REDACTED") || value.contains('\u{2022}')
}

/// Reads `<app>:<group>/<kind>:<namespace>/<name>`; a name may hold colons (`shop:reader`). A
/// cluster-scoped object's id may carry a namespace or none, so only a namespaced object's is
/// compared.
fn tracking<'a>(id: &'a str, object: &Identity<'_>) -> Tracking<'a> {
    if is_masked(id) {
        return Tracking::Masked;
    }
    let mut parts = id.splitn(3, ':');
    let (Some(app), Some(group_kind), Some(namespace_name)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Tracking::Unreadable;
    };
    let (Some((group, kind)), Some((namespace, name))) =
        (group_kind.rsplit_once('/'), namespace_name.split_once('/'))
    else {
        return Tracking::Unreadable;
    };
    let same = name == object.name
        && (object.kind.is_empty() || kind == object.kind)
        && object.group.is_none_or(|own| own == group)
        && (namespace.is_empty() || object.namespace.is_none_or(|own| own == namespace));
    if !same {
        Tracking::Copied(app)
    } else if is_plain_name(app) {
        Tracking::App(app)
    } else {
        Tracking::Unreadable
    }
}

/// Who manages `object`, for showing, given a lookup in its labels and annotations: Argo CD by a
/// tracking id naming this object or its instance label, then Flux's Kustomization, then its
/// HelmRelease. Any other readable or unreadable tracking id still counts as Argo CD, so a change
/// is warned about when in doubt; a masked one says nothing. Without any of those, the plain Helm
/// release named by its annotations, looked up in those alone with `annotation`.
pub fn managed_by<'a, 'b>(
    object: &Identity<'_>,
    read: impl Fn(&str) -> Option<&'a str>,
    annotation: impl Fn(&str) -> Option<&'b str>,
) -> Option<ManagedBy> {
    let tracked = read(ARGO_TRACKING_ID).map(|id| tracking(id, object));
    manager_from(tracked, &read).or_else(|| helm_release(annotation).map(ManagedBy::from))
}

/// [`managed_by`] for an object as the API server returned it. Nothing has masked such an object,
/// so an id that looks masked is an unreadable one, and any other marker that is present but
/// cannot be read still counts, as an unknown manager. Plain Helm is never returned: it puts no
/// change back, so a write is not warned about for it.
pub(crate) fn managed_by_live<'a>(
    object: &Identity<'_>,
    read: impl Fn(&str) -> Option<&'a str>,
) -> Option<ManagedBy> {
    let tracked = read(ARGO_TRACKING_ID).map(|id| match tracking(id, object) {
        Tracking::Masked => Tracking::Unreadable,
        other => other,
    });
    manager_from(tracked, &read).or_else(|| unreadable_marker(&read))
}

/// The manager a present marker points to when none could be named. The common instance label
/// is not a marker: alone it says nothing.
fn unreadable_marker<'a>(read: &impl Fn(&str) -> Option<&'a str>) -> Option<ManagedBy> {
    let unnamed = |manager, name: &str| ManagedBy {
        manager,
        name: name.to_owned(),
        namespace: None,
    };
    if read(ARGO_INSTANCE).is_some() {
        return Some(unnamed(Manager::ArgoCd, UNNAMED_APP));
    }
    [
        (
            Manager::FluxKustomization,
            FLUX_KUSTOMIZE,
            UNNAMED_KUSTOMIZATION,
        ),
        (Manager::FluxHelmRelease, FLUX_HELM, UNNAMED_RELEASE),
    ]
    .into_iter()
    .find(|(_, (name_key, namespace_key), _)| {
        read(name_key).is_some() || read(namespace_key).is_some()
    })
    .map(|(manager, _, name)| unnamed(manager, name))
}

fn manager_from<'a>(
    tracked: Option<Tracking<'_>>,
    read: impl Fn(&str) -> Option<&'a str>,
) -> Option<ManagedBy> {
    let plain = |key: &str| read(key).filter(|value| is_plain_name(value));
    let argo = |name: &str| ManagedBy {
        manager: Manager::ArgoCd,
        name: name.to_owned(),
        namespace: None,
    };
    if let Some(Tracking::App(app)) = tracked {
        return Some(argo(app));
    }
    if let Some(app) = plain(ARGO_INSTANCE) {
        return Some(argo(app));
    }
    // This common label says nothing alone: it counts only beside a readable-looking id.
    if tracked == Some(Tracking::Unreadable)
        && let Some(app) = plain(APP_INSTANCE)
    {
        return Some(argo(app));
    }
    let flux = [
        (Manager::FluxKustomization, FLUX_KUSTOMIZE),
        (Manager::FluxHelmRelease, FLUX_HELM),
    ]
    .into_iter()
    .find_map(|(manager, (name_key, namespace_key))| {
        Some(ManagedBy {
            manager,
            name: plain(name_key)?.to_owned(),
            namespace: plain(namespace_key).map(str::to_owned),
        })
    });
    flux.or_else(|| match tracked? {
        Tracking::Copied(app) if is_plain_name(app) => Some(argo(app)),
        Tracking::Copied(_) | Tracking::Unreadable => Some(argo(UNNAMED_APP)),
        Tracking::App(_) | Tracking::Masked => None,
    })
}

/// [`managed_by`] for an object as JSON. Reads what it is given: pass it after redaction, so a
/// masked annotation counts as absent.
pub fn managed_by_object(object: &Value) -> Option<ManagedBy> {
    let metadata = object.get("metadata")?;
    managed_by(
        &Identity::of(object),
        |key| label_or_annotation(metadata, key),
        |key| metadata.get("annotations")?.get(key)?.as_str(),
    )
}

/// Where a list row keeps its manager's text, among its labels. A colon is not valid in a label
/// key, so no label of the object can take this place.
pub const ROW_MANAGER_KEY: &str = "flint:managed-by";

/// [`managed_by`] for a Secret as the API server returned it, for showing. A tracking id naming
/// this exact Secret shows the tool only; no text from that annotation is output. Other markers
/// count from its labels. The only annotation text shown is a Helm release's plain names, from
/// annotations a Secret keeps visible. A name the credential redactor would touch is left out.
pub fn managed_by_secret(object: &Value) -> Option<ManagedBy> {
    let metadata = object.get("metadata")?;
    // The operator copies its ExternalSecret's labels, Flux's among them, onto the Secret, so
    // its ownership is read before any label.
    if let Some(synced) = synced_by_external_secret(metadata) {
        return Some(synced);
    }
    let tracked = metadata
        .get("annotations")
        .and_then(|annotations| annotations.get(ARGO_TRACKING_ID))
        .and_then(Value::as_str)
        .is_some_and(|id| names_secret(id, &Identity::of(object)));
    if tracked {
        return Some(ManagedBy {
            manager: Manager::ArgoCd,
            name: String::new(),
            namespace: None,
        });
    }
    let manager = manager_from(None, |key: &str| metadata.get("labels")?.get(key)?.as_str())
        // Shown on Secrets too ([`crate::redact::is_safe_secret_annotation`]).
        .or_else(|| helm_release_of(object).map(ManagedBy::from))?;
    (crate::redact::redact_credentials(&manager.to_string()).count == 0).then_some(manager)
}

/// Whether tracking id `id` is `<app>:/Secret:<namespace>/<name>` for exactly this Secret.
fn names_secret(id: &str, object: &Identity<'_>) -> bool {
    let (Some(""), "Secret", Some(namespace)) = (object.group, object.kind, object.namespace)
    else {
        return false;
    };
    id.strip_suffix(&format!(":/Secret:{namespace}/{}", object.name))
        .is_some_and(is_plain_name)
}

/// The `ExternalSecret` that syncs an object, else [`managed_by_live`] for it as JSON. The
/// operator copies its ExternalSecret's labels onto the Secret, so its owner reference wins.
pub(crate) fn managed_by_live_object(object: &Value) -> Option<ManagedBy> {
    let metadata = object.get("metadata")?;
    synced_by_external_secret(metadata)
        .or_else(|| managed_by_live_metadata(&Identity::of(object), metadata))
}

const ES_GROUP: &str = "external-secrets.io";
const ES_KIND: &str = "ExternalSecret";
/// The `ExternalSecret` that syncs an object, from its own metadata only: the operator's
/// controller owner reference names it. No other field is read, so no Secret value is. A label
/// alone says nothing, as it stays after the ExternalSecret is gone. A name that is not a plain
/// name counts as unknown.
pub fn synced_by_external_secret(metadata: &Value) -> Option<ManagedBy> {
    let owner = metadata
        .get("ownerReferences")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|owner| {
            let text = |key| owner.get(key).and_then(Value::as_str);
            text("kind") == Some(ES_KIND)
                && owner.get("controller").and_then(Value::as_bool) == Some(true)
                && text("apiVersion")
                    .and_then(|version| version.split_once('/'))
                    .is_some_and(|(group, _)| group == ES_GROUP)
        })?;
    let name = owner
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| is_plain_name(name))
        .filter(|name| crate::redact::redact_credentials(name).count == 0);
    Some(ManagedBy {
        manager: Manager::ExternalSecrets,
        name: name.unwrap_or_default().to_owned(),
        namespace: name.and(
            metadata
                .get("namespace")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
    })
}

/// The one reader of a live object's `metadata` (its labels and annotations), so every caller
/// reads the same markers the same way.
pub(crate) fn managed_by_live_metadata(
    identity: &Identity<'_>,
    metadata: &Value,
) -> Option<ManagedBy> {
    managed_by_live(identity, |key| live_label_or_annotation(metadata, key))
}

/// A marker on a live object: an empty label gives way to an annotation of the same key, and a
/// value that is not text is present but empty.
fn live_label_or_annotation<'a>(metadata: &'a Value, key: &str) -> Option<&'a str> {
    let field = |map: &str| {
        let value = metadata.get(map)?.get(key)?;
        Some(value.as_str().unwrap_or_default())
    };
    let label = field("labels");
    label
        .filter(|value| !value.is_empty())
        .or_else(|| field("annotations"))
        .or(label)
}

fn label_or_annotation<'a>(metadata: &'a Value, key: &str) -> Option<&'a str> {
    let field = |map: &str| metadata.get(map)?.get(key)?.as_str();
    field("labels").or_else(|| field("annotations"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn object(labels: Value, annotations: Value) -> Value {
        json!({"kind": "Deployment", "metadata": {
            "name": "web", "labels": labels, "annotations": annotations,
        }})
    }

    fn shown(object: &Value) -> Option<String> {
        managed_by_object(object).map(|m| m.to_string())
    }

    // covers UP-23
    #[test]
    fn argo_cd_is_read_from_its_tracking_id_and_instance_label() {
        let tracked = object(
            json!({}),
            json!({ARGO_TRACKING_ID: "shop:apps/Deployment:demo/web"}),
        );
        assert_eq!(shown(&tracked).as_deref(), Some("Argo CD: shop"));
        let labelled = object(json!({ARGO_INSTANCE: "shop"}), json!({}));
        assert_eq!(shown(&labelled).as_deref(), Some("Argo CD: shop"));
        let cluster_scoped = json!({"kind": "Namespace", "metadata": {"name": "demo",
            "annotations": {ARGO_TRACKING_ID: "shop:/Namespace:/demo"}}});
        assert_eq!(shown(&cluster_scoped).as_deref(), Some("Argo CD: shop"));
    }

    // covers UP-23: a ReplicaSet carrying its Deployment's tracking id belongs to that application,
    // and the common instance label alone is not Argo CD's.
    #[test]
    fn a_copied_tracking_id_names_its_app_and_a_lone_instance_label_does_not() {
        let copied = json!({"kind": "ReplicaSet", "metadata": {
            "name": "web-5d8",
            "labels": {APP_INSTANCE: "other"},
            "annotations": {ARGO_TRACKING_ID: "shop:apps/Deployment:demo/web"},
        }});
        assert_eq!(shown(&copied).as_deref(), Some("Argo CD: shop"));
        assert_eq!(
            shown(&object(json!({APP_INSTANCE: "shop"}), json!({}))),
            None
        );
    }

    // covers UP-23
    #[test]
    fn an_unreadable_tracking_id_falls_back_to_the_instance_label() {
        let unreadable = object(
            json!({APP_INSTANCE: "shop"}),
            json!({ARGO_TRACKING_ID: "not a tracking id"}),
        );
        assert_eq!(shown(&unreadable).as_deref(), Some("Argo CD: shop"));
    }

    // covers UP-23: an id naming another object still points to Argo CD. Its instance label names
    // the application, and Flux's own labels take precedence over the id alone.
    #[test]
    fn a_tracking_id_for_another_object_still_counts() {
        let id = "shop:apps/Deployment:demo/web";
        let at = |version: &str, namespace: &str, labels: Value| {
            json!({"apiVersion": version, "kind": "Deployment", "metadata": {
                "name": "web", "namespace": namespace, "labels": labels,
                "annotations": {ARGO_TRACKING_ID: id},
            }})
        };
        assert_eq!(
            shown(&at("apps/v1", "demo", json!({}))).as_deref(),
            Some("Argo CD: shop")
        );
        assert_eq!(
            shown(&at("apps/v1", "other", json!({}))).as_deref(),
            Some("Argo CD: shop")
        );
        assert_eq!(
            shown(&at("example.com/v1", "demo", json!({}))).as_deref(),
            Some("Argo CD: shop")
        );
        assert_eq!(
            shown(&at("apps/v1", "other", json!({ARGO_INSTANCE: "cart"}))).as_deref(),
            Some("Argo CD: cart")
        );
        assert_eq!(
            shown(&at("apps/v1", "other", json!({FLUX_KUSTOMIZE.0: "apps"}))).as_deref(),
            Some("Flux: apps")
        );
    }

    // covers UP-23: an id that cannot be read still points to Argo CD, without repeating its text.
    #[test]
    fn a_malformed_tracking_id_is_argo_cd_without_a_name() {
        for id in ["not a tracking id", "a b:apps/Deployment:demo/web"] {
            let malformed = object(json!({}), json!({ARGO_TRACKING_ID: id}));
            assert_eq!(
                shown(&malformed).as_deref(),
                Some("Argo CD: unknown application"),
                "{id}"
            );
        }
        let copied = object(
            json!({}),
            json!({ARGO_TRACKING_ID: "a b:apps/Deployment:demo/other"}),
        );
        assert_eq!(
            shown(&copied).as_deref(),
            Some("Argo CD: unknown application")
        );
    }

    // covers UP-23: Kubernetes allows colons in some names, such as RBAC roles.
    #[test]
    fn a_tracked_name_may_hold_colons() {
        let role = json!({"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
        "metadata": {"name": "shop:reader", "annotations": {
            ARGO_TRACKING_ID: "shop:rbac.authorization.k8s.io/ClusterRole:/shop:reader",
        }}});
        assert_eq!(shown(&role).as_deref(), Some("Argo CD: shop"));
    }

    // covers UP-23: a masked id says nothing, so the common label beside it does not count.
    #[test]
    fn a_masked_tracking_id_does_not_activate_the_instance_label() {
        for masked in [
            "<redacted>",
            "[REDACTED:secret]",
            "\u{2022}\u{2022}\u{2022}",
        ] {
            let secret = object(
                json!({APP_INSTANCE: "shop"}),
                json!({ARGO_TRACKING_ID: masked}),
            );
            assert_eq!(shown(&secret), None, "{masked}");
        }
    }

    // covers UP-23: an object straight from the API server has no masks, so such an id is unreadable.
    #[test]
    fn a_live_object_with_a_masked_looking_id_counts_as_argo_cd() {
        for id in [
            "<redacted>",
            "[REDACTED]:apps/Deployment:demo/web",
            "shop\u{2022}:apps/Deployment:demo/web",
        ] {
            let live = object(json!({}), json!({ARGO_TRACKING_ID: id}));
            assert_eq!(
                managed_by_live_object(&live)
                    .map(|m| m.to_string())
                    .as_deref(),
                Some("Argo CD: unknown application"),
                "{id}"
            );
            assert_eq!(shown(&live), None, "{id}");
        }
        let labelled = object(
            json!({APP_INSTANCE: "shop"}),
            json!({ARGO_TRACKING_ID: "<redacted>"}),
        );
        assert_eq!(
            managed_by_live_object(&labelled)
                .map(|m| m.to_string())
                .as_deref(),
            Some("Argo CD: shop")
        );
    }

    // covers UP-23: other ids read the same either way.
    #[test]
    fn a_live_object_with_a_plain_id_reads_as_usual() {
        let tracked = object(
            json!({}),
            json!({ARGO_TRACKING_ID: "shop:apps/Deployment:demo/web"}),
        );
        assert_eq!(
            managed_by_live_object(&tracked),
            managed_by_object(&tracked)
        );
        let none = object(json!({}), json!({}));
        assert_eq!(managed_by_live_object(&none), None);
    }

    fn live(object: &Value) -> Option<String> {
        managed_by_live_object(object).map(|m| m.to_string())
    }

    // covers UP-51: a marker that is present but cannot be read counts on a live object, and
    // stays out of what is shown from a redacted one.
    #[test]
    fn a_live_marker_that_cannot_be_read_is_an_unknown_manager() {
        for (key, expected) in [
            (ARGO_INSTANCE, "Argo CD: unknown application"),
            (FLUX_KUSTOMIZE.0, "Flux: unknown kustomization"),
            (FLUX_KUSTOMIZE.1, "Flux: unknown kustomization"),
            (FLUX_HELM.0, "Flux HelmRelease: unknown release"),
            (FLUX_HELM.1, "Flux HelmRelease: unknown release"),
        ] {
            for value in [json!("team/shop"), json!("a b"), json!(""), json!(7)] {
                for marked in [
                    object(json!({key: value}), json!({})),
                    object(json!({}), json!({key: value})),
                ] {
                    assert_eq!(live(&marked).as_deref(), Some(expected), "{key}: {value}");
                    assert_eq!(shown(&marked), None, "{key}: {value}");
                }
            }
        }
    }

    // covers UP-51: a readable marker still names the manager beside an unreadable one.
    #[test]
    fn a_readable_marker_wins_over_an_unreadable_one() {
        let both = object(
            json!({ARGO_INSTANCE: "team/shop", FLUX_KUSTOMIZE.0: "apps"}),
            json!({}),
        );
        assert_eq!(live(&both).as_deref(), Some("Flux: apps"));
        let helm = object(
            json!({FLUX_KUSTOMIZE.0: "a b", FLUX_HELM.0: "web"}),
            json!({}),
        );
        assert_eq!(live(&helm).as_deref(), Some("Flux HelmRelease: web"));
    }

    // covers UP-51: an empty label gives way to the annotation of the same key on a live object.
    #[test]
    fn an_empty_live_label_does_not_hide_an_annotation() {
        let marked = object(json!({ARGO_INSTANCE: ""}), json!({ARGO_INSTANCE: "shop"}));
        assert_eq!(live(&marked).as_deref(), Some("Argo CD: shop"));
        assert_eq!(shown(&marked), None, "the shown result reads as before");
        let tracked = object(
            json!({ARGO_TRACKING_ID: ""}),
            json!({ARGO_TRACKING_ID: "shop:apps/Deployment:demo/web"}),
        );
        assert_eq!(live(&tracked).as_deref(), Some("Argo CD: shop"));
    }

    // covers UP-23: the common instance label alone is no marker, whatever it holds.
    #[test]
    fn a_lone_instance_label_gives_no_live_warning() {
        for value in ["shop", "team/shop", ""] {
            let lone = object(json!({APP_INSTANCE: value}), json!({}));
            assert_eq!(live(&lone), None, "{value}");
        }
    }

    fn secret(labels: Value, annotations: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "Secret", "metadata": {
            "name": "web", "namespace": "demo", "labels": labels, "annotations": annotations,
        }})
    }

    fn shown_secret(object: &Value) -> Option<String> {
        managed_by_secret(object).map(|m| m.to_string())
    }

    // covers UP-23: a tracked Secret shows only the tool, and its labels still name a manager.
    #[test]
    fn a_tracked_secret_shows_only_the_tool() {
        let tracked = secret(
            json!({}),
            json!({ARGO_TRACKING_ID: "plain-value:/Secret:demo/web"}),
        );
        assert_eq!(shown_secret(&tracked).as_deref(), Some("Argo CD"));
        let flux = secret(json!({FLUX_KUSTOMIZE.0: "apps"}), json!({}));
        assert_eq!(shown_secret(&flux).as_deref(), Some("Flux: apps"));
    }

    // covers UP-10: no other annotation of a Secret is read, since any of them may copy a value.
    #[test]
    fn a_secret_shows_nothing_from_its_other_annotations() {
        for annotations in [
            json!({ARGO_INSTANCE: "s3cr3t-value"}),
            json!({FLUX_KUSTOMIZE.0: "s3cr3t-value"}),
            json!({ARGO_TRACKING_ID: "s3cr3t-value"}),
            json!({ARGO_TRACKING_ID: "s3cr3t-value:/Secret:demo/other"}),
            json!({ARGO_TRACKING_ID: "s3cr3t-value:apps/Deployment:demo/web"}),
            json!({ARGO_TRACKING_ID: "s3cr3t-value:/Secret:other/web"}),
            json!({ARGO_TRACKING_ID: "s3cr3t-value:example.com/Secret:demo/web"}),
            json!({ARGO_TRACKING_ID: "<redacted>"}),
        ] {
            let labelled = secret(json!({APP_INSTANCE: "shop"}), annotations);
            assert_eq!(
                shown_secret(&labelled),
                None,
                "an annotation value was shown for a Secret"
            );
        }
        let credential = secret(
            json!({}),
            json!({ARGO_TRACKING_ID: "AKIAIOSFODNN7EXAMPLE:/Secret:demo/web"}),
        );
        assert_eq!(shown_secret(&credential).as_deref(), Some("Argo CD"));
    }

    // covers UP-23
    #[test]
    fn flux_is_read_from_its_labels() {
        let kustomized = object(
            json!({FLUX_KUSTOMIZE.0: "apps", FLUX_KUSTOMIZE.1: "flux-system"}),
            json!({}),
        );
        assert_eq!(
            shown(&kustomized).as_deref(),
            Some("Flux: flux-system/apps")
        );
        let released = object(
            json!({FLUX_HELM.0: "web", FLUX_HELM.1: "flux-system"}),
            json!({}),
        );
        assert_eq!(
            shown(&released).as_deref(),
            Some("Flux HelmRelease: flux-system/web")
        );
        let no_namespace = object(json!({FLUX_KUSTOMIZE.0: "apps"}), json!({}));
        assert_eq!(shown(&no_namespace).as_deref(), Some("Flux: apps"));
    }

    // covers UP-10: an annotation holds any text, and the name reaches an agent on its own line.
    #[test]
    fn a_value_that_is_not_a_plain_name_counts_as_absent() {
        for value in ["a\n# injected", "a b", "", "[REDACTED:secret]", "••••"] {
            assert_eq!(
                shown(&object(json!({}), json!({ARGO_INSTANCE: value}))),
                None
            );
            let id = format!("{value}:apps/Deployment:demo/web");
            let got = shown(&object(json!({}), json!({ARGO_TRACKING_ID: id})));
            if is_masked(value) {
                assert_eq!(got, None, "{value}");
            } else {
                assert_eq!(got.as_deref(), Some("Argo CD: unknown application"));
            }
        }
        assert_eq!(shown(&object(json!({}), json!({}))), None);
    }

    fn synced(owners: Value, labels: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "Secret", "metadata": {
            "name": "db", "namespace": "demo", "labels": labels, "ownerReferences": owners,
            "annotations": {"reconcile.external-secrets.io/data-hash": "s3cr3t-value"},
        }})
    }

    const ES_MANAGED_LABEL: &str = "reconcile.external-secrets.io/managed";

    fn es_owner(name: &str, controller: bool) -> Value {
        json!({"apiVersion": "external-secrets.io/v1", "kind": "ExternalSecret",
               "name": name, "uid": "u", "controller": controller})
    }

    // covers UP-132: the controller owner reference names the ExternalSecret; a label alone,
    // another owner, or a non-controller reference says nothing; any annotation is never read.
    #[test]
    fn an_external_secret_is_read_from_its_controller_owner_reference() {
        let owned = synced(json!([es_owner("db-creds", true)]), json!({}));
        assert_eq!(
            shown_secret(&owned).as_deref(),
            Some("External Secrets: demo/db-creds")
        );
        let labelled = synced(json!([]), json!({ES_MANAGED_LABEL: "true"}));
        assert_eq!(shown_secret(&labelled), None);
        assert_eq!(managed_by_live_object(&labelled), None);
        let other_owner = synced(
            json!([{"apiVersion": "example.com/v1", "kind": "ExternalSecret", "name": "x",
                    "controller": true},
                   {"apiVersion": "apps/v1", "kind": "Deployment", "name": "y"}]),
            json!({ES_MANAGED_LABEL: "false"}),
        );
        assert_eq!(shown_secret(&other_owner), None);
        assert_eq!(shown_secret(&synced(json!([]), json!({}))), None);
        let second = synced(
            json!([es_owner("other", false), es_owner("db-creds", true)]),
            json!({}),
        );
        assert_eq!(
            shown_secret(&second).as_deref(),
            Some("External Secrets: demo/db-creds")
        );
        let unreadable = synced(json!([es_owner("a\n# injected", true)]), json!({}));
        assert_eq!(
            shown_secret(&unreadable).as_deref(),
            Some("External Secrets")
        );
    }

    // covers UP-132: the operator copies Flux's labels onto the Secret, so its ownership wins
    // over them in the detail line and in the warning.
    #[test]
    fn an_external_secret_owner_wins_over_gitops_labels() {
        let owners = json!([es_owner("db-creds", true)]);
        let both = synced(
            owners,
            json!({FLUX_KUSTOMIZE.0: "apps", ARGO_INSTANCE: "shop"}),
        );
        let expected = "External Secrets: demo/db-creds";
        assert_eq!(managed_by_live_object(&both).unwrap().to_string(), expected);
        assert_eq!(shown_secret(&both).as_deref(), Some(expected));
        let flux_only = synced(json!([]), json!({FLUX_KUSTOMIZE.0: "apps"}));
        assert_eq!(
            managed_by_live_object(&flux_only).unwrap().to_string(),
            "Flux: apps"
        );
    }

    const HELM_NAME: &str = HELM_RELEASE_ANNOTATIONS.0;
    const HELM_NAMESPACE: &str = HELM_RELEASE_ANNOTATIONS.1;

    // covers UP-164: Helm's annotations name the release; the managed-by label alone says nothing,
    // as charts set it also when Argo CD renders them with `helm template`.
    #[test]
    fn a_plain_helm_release_is_read_from_its_annotations_only() {
        let installed = object(json!({}), json!({HELM_NAME: "web", HELM_NAMESPACE: "shop"}));
        assert_eq!(shown(&installed).as_deref(), Some("Helm release: shop/web"));
        assert_eq!(
            helm_release_of(&installed),
            Some(HelmRelease {
                namespace: "shop".into(),
                name: "web".into()
            })
        );
        let labelled = object(json!({"app.kubernetes.io/managed-by": "Helm"}), json!({}));
        assert_eq!(shown(&labelled), None);
        // As labels, they are not Helm's, so the line and its link never disagree.
        let as_labels = object(json!({HELM_NAME: "web", HELM_NAMESPACE: "shop"}), json!({}));
        assert_eq!(shown(&as_labels), None);
        assert_eq!(helm_release_of(&as_labels), None);
        let mixed = object(
            json!({HELM_NAME: "other"}),
            json!({HELM_NAME: "web", HELM_NAMESPACE: "shop"}),
        );
        assert_eq!(shown(&mixed).as_deref(), Some("Helm release: shop/web"));
    }

    // covers UP-164: both annotations must be plain names, so nothing odd is shown or linked.
    #[test]
    fn a_helm_release_with_a_bad_or_missing_name_is_not_read() {
        for (name, namespace) in [
            ("web", ""),
            ("", "shop"),
            ("a\n# injected", "shop"),
            ("web", "team/shop"),
            ("<redacted>", "shop"),
            ("web", "\u{2022}\u{2022}"),
        ] {
            let odd = object(
                json!({}),
                json!({HELM_NAME: name, HELM_NAMESPACE: namespace}),
            );
            assert_eq!(shown(&odd), None, "{name:?} {namespace:?}");
            assert_eq!(helm_release_of(&odd), None, "{name:?} {namespace:?}");
        }
        let no_namespace = object(json!({}), json!({HELM_NAME: "web"}));
        assert_eq!(shown(&no_namespace), None);
        let not_text = object(json!({}), json!({HELM_NAME: 3, HELM_NAMESPACE: "shop"}));
        assert_eq!(helm_release_of(&not_text), None);
    }

    // covers UP-164: an Argo CD or Flux marker wins over Helm's annotations for the label; a Flux
    // HelmRelease's objects still name their Helm release.
    #[test]
    fn a_gitops_manager_wins_over_a_helm_release() {
        let helm = json!({HELM_NAME: "web", HELM_NAMESPACE: "shop"});
        let mut argo = helm.clone();
        argo[ARGO_TRACKING_ID] = json!("shop:apps/Deployment:demo/web");
        assert_eq!(
            shown(&object(json!({}), argo)).as_deref(),
            Some("Argo CD: shop")
        );
        let flux = object(
            json!({FLUX_HELM.0: "web", FLUX_HELM.1: "flux-system"}),
            helm.clone(),
        );
        assert_eq!(
            shown(&flux).as_deref(),
            Some("Flux HelmRelease: flux-system/web")
        );
        assert_eq!(
            helm_release_of(&flux).map(|r| format!("{}/{}", r.namespace, r.name)),
            Some("shop/web".into())
        );
        let kustomized = object(json!({FLUX_KUSTOMIZE.0: "apps"}), helm);
        assert_eq!(shown(&kustomized).as_deref(), Some("Flux: apps"));
    }

    // covers UP-164: a write is never warned about for plain Helm, which puts no change back;
    // GitOps markers beside it still are.
    #[test]
    fn a_plain_helm_release_gives_no_live_manager() {
        let helm = json!({HELM_NAME: "web", HELM_NAMESPACE: "shop"});
        assert_eq!(live(&object(json!({}), helm.clone())), None);
        assert_eq!(
            managed_by_live_object(&secret(json!({}), helm.clone())),
            None
        );
        let flux = object(json!({FLUX_HELM.0: "web"}), helm);
        assert_eq!(live(&flux).as_deref(), Some("Flux HelmRelease: web"));
    }

    // covers UP-164: a Secret names its Helm release from the annotations it keeps visible; its
    // GitOps labels and an ExternalSecret owner still win.
    #[test]
    fn a_secret_names_its_helm_release() {
        let helm = json!({HELM_NAME: "web", HELM_NAMESPACE: "shop"});
        assert_eq!(
            shown_secret(&secret(json!({}), helm.clone())).as_deref(),
            Some("Helm release: shop/web")
        );
        assert_eq!(
            shown_secret(&secret(json!({FLUX_KUSTOMIZE.0: "apps"}), helm.clone())).as_deref(),
            Some("Flux: apps")
        );
        let mut synced_secret = synced(json!([es_owner("db-creds", true)]), json!({}));
        synced_secret["metadata"]["annotations"] = helm;
        assert_eq!(
            shown_secret(&synced_secret).as_deref(),
            Some("External Secrets: demo/db-creds")
        );
        let odd = secret(json!({}), json!({HELM_NAME: "a b", HELM_NAMESPACE: "shop"}));
        assert_eq!(shown_secret(&odd), None);
    }
}
