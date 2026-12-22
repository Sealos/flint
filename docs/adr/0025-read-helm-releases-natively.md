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

- List requests ask for metadata only (`as=PartialObjectMetadataList`, label `owner=helm`), so the list request
  never carries a Secret's data; an answer that is not a metadata list is refused unread. A record is fetched by
  name only once its labels and name say it is one. The list of releases is made from that metadata alone: name,
  namespace, newest revision and its status. A record is fetched only when its release is opened, and a history
  fetches each revision's to show its chart and time: a history row keeps only its status, time and chart name and
  version (#1158).
  The set dashboard's version matrix reads records only for its visible page, and only after an explicit Compare
  versions action (#1346). While it shows only differences, that action also reads the page of the whole list, where
  a difference in versions alone is found (#1446).
- A list that is not all answered within the read's time limit shows the releases found by then and says it is
  incomplete; with none found it says the cluster did not answer in time.
- Sizes are bounded: an error answer's body is never read, a response is read to 8 MiB, a record's JSON to 32 MiB
  as it decompresses, and the JSON is parsed as it streams, keeping only the fields shown. A chart's templates and
  files never sit in memory, and a compression bomb stops at the cap. Records are fetched four at a time, so a
  history holds at most about 32 MiB of answers at once. A release's user-supplied values stay text until shown, and are
  parsed only from 4 MiB or less holding at most 100,000 values.
- A release kept in both drivers is read from its Secrets, in the list and in its panes. Each driver that can't be
  listed across the cluster is read namespace by namespace on its own, and the list says, per driver, what it
  could not read. A list cut short says it is incomplete, and a release's newest revision is never told from one.
- Masking is unchanged: values and the manifest's secrets are masked, a failure reason is held to the rules for a
  server's error text, and errors are Flint's own words.
- Credentials that may not list Secrets across the cluster are read namespace by namespace (the namespaces the cluster
  lists, or the context's own), and the list says it is a limited view. With no Secrets readable at all it says so,
  never that there are no releases.

## Considered Options

- **Keep running `helm`:** needs the binary, its trust checks and a private kubeconfig per run, and a plugin consent
  of its own on clusters that sign in with a command.
- **Full lists of Secrets:** fewer requests, but every list would carry every revision's data at once.
