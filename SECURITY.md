# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub:
[Report a vulnerability](https://github.com/Sealos/flint/security/advisories/new) on the
repository's **Security** tab. Do not open a public issue, discussion or pull request for one.

A useful report says:

- what an attacker can do, and what they need first (a crafted kubeconfig, a malicious cluster,
  local access, …);
- the Flint version (`flint --version`) and your operating system;
- steps or a minimal kubeconfig or manifest that shows it, with real credentials removed.

## What to expect

- We confirm we received the report within a few working days.
- We tell you whether we can reproduce it and how we plan to fix it.
- The fix ships in a new release. We publish an advisory once users have had time to update, and
  credit you there unless you ask us not to.

## Supported versions

Flint is not yet at 1.0. Only the latest release gets security fixes; please update before
reporting, and check that the problem is still there.

## Scope

In scope: the Flint app and the `flint` command, their release assets, and how they treat
kubeconfigs, credentials, cluster responses and the writes they send to a cluster.

Out of scope: problems in Kubernetes itself, in a cluster you connect to, or in a third-party
credential plugin that Flint only runs. Please report those to their own projects.
