# Read Helm releases from their records, not through `helm`

**Status:** accepted, 2026-12-03 (#1088). Supersedes the read path of [ADR-0004](./0004-helm-via-cli.md); writes
(upgrade, rollback, uninstall) stay out of scope ([#451](https://github.com/Sealos/flint/issues/451)).

Flint reads Helm releases straight from the records Helm keeps in the cluster: the `sh.helm.release.v1.*` Secrets of
Helm's default driver, and the ConfigMaps of its ConfigMap driver. A record is base64 of gzipped JSON, which the core
decodes itself. The list, a release's details, history, values and manifest need no `helm` on the machine.

## Why

- Watching and alerting want releases on every kept cluster, without a program to find, trust and run per cluster.
- Reads go through the cluster's own read client, on the connection Flint admitted. There is no second credential
  path: no kubeconfig written for a run, no exec plugin run for `helm`, no proxy handed over, and nothing to refuse
  for a SOCKS proxy or an auth provider.

## How

- Lists ask for metadata only (`as=PartialObjectMetadataList`, label `owner=helm`), so a list never carries a
  Secret's data. A record is fetched by name only once its labels and name say it is one.
- Sizes are bounded: a response is read to 8 MiB, a record's JSON to 32 MiB as it decompresses, and the JSON is
  parsed as it streams, keeping only the fields shown. A chart's templates and files never sit in memory, and a
  compression bomb stops at the cap.
- Masking is unchanged: values and the manifest's secrets are masked, a failure reason is held to the rules for a
  server's error text, and errors are Flint's own words.
- Credentials that may not list Secrets across the cluster are read namespace by namespace (the namespaces the cluster
  lists, or the context's own), and the list says it is a limited view. With no Secrets readable at all it says so,
  never that there are no releases.

## Considered Options

- **Keep running `helm`:** needs the binary, its trust checks and a private kubeconfig per run, and a plugin consent
  of its own on clusters that sign in with a command.
- **Full lists of Secrets:** fewer requests, but every list would carry every revision's data.
