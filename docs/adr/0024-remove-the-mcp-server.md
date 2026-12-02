# Remove the MCP server

**Status:** accepted, 2026-12-02 (#1017). Supersedes [ADR-0009](./0009-read-only-mcp-server.md) and
[ADR-0013](./0013-agent-trust-model.md).

Flint drops its MCP server and the Expose to AI surface around it. Flint's focus is multi-cluster management,
watching and alerting. The server was the largest AI feature, nothing on that path depends on it, and it carried a
separate crate, release jobs, an end-to-end suite and a security surface of its own. Agents that need cluster access
can use `kubectl` directly, with the credentials and RBAC you already give it.

## Removed

- The `flint-mcp` crate (library and the `flint-mcp` binary) and the `rmcp` dependency.
- The `flint mcp` subcommand, its help text and the AppImage pass-through (`./Flint.AppImage mcp`).
- The static `flint-mcp` Linux release archives: the `build-mcp-linux` release job,
  `scripts/package-mcp-linux.sh`, `smoke-mcp-linux.sh`, `test-mcp-linux.sh`, their SBOM and attestation entries, and
  the DMG check that ran `mcp`.
- **Expose to AI:** the per-cluster toggle, the scope dialog and pickers, the sidebar AI badges, the "Cluster
  changed" exposure badge, and the palette commands Expose Cluster to AI, Hide Cluster from AI, Edit AI Scope and
  Show Agent Activity.
- The `ai_exposed_clusters` setting and its `namespaces` and `kinds` scope fields.
- The agent activity log (`flint_core::activity`, `agent-activity.jsonl`, `activity.key`), its file watch and its
  dock tab.
- The MCP end-to-end suites and the CI jobs and path filters that ran them.

## Kept

- **Investigate with agent** on alerts still copies a plain-text prompt for any agent. It no longer names Flint's MCP
  tools: it asks the agent to only read the cluster, for example with `kubectl get`, `describe` and `logs`. It is no
  longer gated by exposure or scope. The identifier check on hostile names stays, and every value in the prompt is
  still labelled as data.
- `flint_core::redact` stays. Logging and the app's Secret masking use it.
- The key-file code the activity log used moved to `flint_core::keyfile` (`DigestKey`), which the proxy route
  identity and recording identities use.

## Considered Options

- **Keep the server and freeze it:** no new work, but the crate, release archives, e2e suite and security review
  stay on every release for a feature outside Flint's focus.
- **Keep Expose to AI as a setting for other tools:** nothing else reads it, so it would be a toggle with no effect.

## Consequences

- No migration. An `ai_exposed_clusters` key left in `settings.toml` is ignored as an unknown key, and
  `agent-activity.jsonl` and `activity.key` in the config directory are no longer read or written.
- Releases no longer build or upload `flint-mcp` assets. An agent registration that runs `flint mcp` stops working.
- The automation state's sidebar cluster entry loses its `ai` field, and the dock tab field `activity` is renamed
  `listing` (rows of port-forward and Helm release tabs).
- The unscheduled log analysis design ([ADR-0011](./0011-ai-log-analysis-through-local-cli.md)) keeps its own
  opt-in. Its CLI flags that load no MCP servers are about the local CLI's configuration, not Flint's.
