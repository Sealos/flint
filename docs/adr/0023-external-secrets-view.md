# External Secrets view, problems and refresh

**Status:** accepted (#937).

Today the External Secrets operator's resources appear only in the generic lists. A failing one is not coloured,
counted or alerted, and nothing groups failures by store. This ADR adds a built-in screen for them, new problem
rules, a refresh action and a "Synced by" line on Secrets. It amends the dashboard's problem list in
[ADR-0017](./0017-cluster-dashboards.md).

## Decision

**Screen**

- An entry under Config & Storage, shown only on clusters that serve the operator's resource types. The generic
  API group lists stay.
- It covers `ExternalSecret`, `ClusterExternalSecret`, `SecretStore` and `ClusterSecretStore`.
- It shows summary counts, a needs-attention list and a stores table. Rows open the existing detail view.
- A cluster set gets one combined screen with a cluster column ([ADR-0014](./0014-cluster-sets-and-combined-views.md)).

**Failing**

- A sync failed, a store is not ready, or a `ClusterExternalSecret` has failing namespaces.
- The target Secret that should exist is missing.
- A periodically refreshed `ExternalSecret` is stale: two refresh intervals missed and at least 5 minutes late.
  Create-once and on-change resources are never stale. There is no setting for this.

**Problems and alerts**

- All of the above appear in the dashboard's problems, in list badges and in notifications. This adds them to the
  problem list of ADR-0017.
- Failures behind a broken store are one problem and one alert for the store, with the affected count. The screen
  still lists each affected resource.
- #933 to #935 (autoscaler problems) add problem kinds through the same plumbing (problem rules, dashboard tiles,
  list badges and alerts). They and this change touch the same code and should be sequenced or rebased on each
  other.

**Actions**

- Refresh one `ExternalSecret`, or all failing and stale ones behind one store in one cluster. Both go through the
  existing review and cluster protection ([ADR-0015](./0015-clusters-are-protected-by-default.md)),
  like any other write.

**Secret views**

- Secret detail gets a "Synced by" line.
- Editing or deleting a managed Secret warns, as it already does for Argo CD and Flux.

## Not included

- Creating resources (#73 covers creation in general).
- `PushSecret` and generators.
- Which Pods use a Secret.
- The operator's version, readiness and update status.
- A "Synced from" column in lists.
- Refresh across a cluster set.
- A staleness setting.
- New MCP tools and AI features.

## Constraints

- No Secret values are read for this feature, shown on the screen or put in alerts. Everything comes from the
  operator's own resources and the existence of the target Secret.
- Built in, with no extension API ([ADR-0007](./0007-no-extension-api-in-v1.md)).
- The MCP server stays at its read-only tools ([ADR-0009](./0009-read-only-mcp-server.md)).

## Consequences

- The screen watches the four kinds only while it is showing, and the problem rules need them watched for the
  dashboard, badges and alerts like the other problem kinds.
- Grouping by store means one broken store never produces a flood of alerts.
