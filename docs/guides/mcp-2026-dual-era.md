# MCP 2026 dual-era protocol guide

Plug is an MCP `2026-07-28` gateway without forcing every client and
server to upgrade at the same time. The modern path is explicit and opt-in; the
legacy path remains the default because the clients observed on the development
machine still use the earlier lifecycle.

## What dual-era means

Plug negotiates the downstream client and each upstream server independently.
The routing, ownership, task, subscription, and policy engines remain shared.
Only the wire-level lifecycle is adapted at the edges.

Modern downstream negotiation is gated across HTTP, stdio, and
daemon IPC. Existing clients still negotiate the legacy lifecycle by default;
enabling the gate adds the modern option instead of forcing a cutover.

| Downstream client | Upstream server | Behavior |
| --- | --- | --- |
| Legacy | Legacy | Preserve the current `initialize`-based behavior. |
| Legacy | Modern | Ordinary synchronous tools run with empty client capabilities. Unexpected input requests fail without replay or retained state. |
| Modern | Legacy | Translate ordinary supported operations and local task wrapping; suppress modern multi-round continuation. |
| Modern | Modern | Use discovery, modern transport semantics, and secure native synchronous multi-round continuations when policy admits them; task calls into modern upstreams remain suppressed. |

This compatibility layer is not a second copy of Plug. Legacy and modern
clients use the same internal routing and ownership rules, which keeps behavior
consistent and makes legacy support removable later without replacing the core.

## Defaults and installed-client compatibility

Both modern gates default to off:

```toml
modern_upstream_enabled = false

[http]
modern_downstream_enabled = false
```

With those defaults, existing client and server configurations continue using
the legacy lifecycle. No existing server needs a new `protocol` key.

The compatibility audit performed on August 3, 2026 found these installed
clients using legacy-era protocol support:

| Client observed | Version observed | Highest verified protocol |
| --- | --- | --- |
| Claude Code | 2.1.221 | No live `2026-07-28` negotiation proven |
| Claude Desktop | 1.24012.11 | No live `2026-07-28` negotiation proven |
| Cursor | 3.14.7 | No live `2026-07-28` negotiation proven |
| Codex CLI | 0.146.0, RMCP 1.8.0 | No verified `2026-07-28` support |

That is a dated test snapshot, not a permanent compatibility promise. Client
updates may change it. Plug's selected-protocol telemetry should be the source
of truth when evaluating a newer client.

## Configuration reference

| Key | Default | Meaning |
| --- | --- | --- |
| `modern_upstream_enabled` | `false` | Global permission for any upstream to negotiate the modern lifecycle. When false, every per-server modern policy is held to legacy behavior. |
| `http.modern_downstream_enabled` | `false` | Allows modern downstream clients on Plug's HTTP endpoint. It does not force legacy clients to become modern. |
| `servers.<name>.protocol` | `"legacy"` | Selects `legacy`, `auto`, or `modern` for one upstream server. |

The canonical per-server key is `protocol`. The older internal spelling
`protocol_mode` is accepted as a configuration alias, but new configuration
should use `protocol`.

The per-server values are:

- `legacy`: use only the earlier `initialize` lifecycle.
- `auto`: try `server/discover`. RMCP can fall back to legacy initialization
  when discovery is unsupported or times out. Other failures can stop startup.
- `modern`: require `server/discover`; do not fall back to legacy behavior.

Plug pins RMCP exactly to `3.16.0`. That SDK foundation supports
both protocol eras, but Plug still uses explicit gates and tests
because the SDK upgrade alone cannot validate Plug's routing, ownership, OAuth,
task, subscription, and reverse-request behavior.

## Safe activation

Start downstream. In the existing `[http]` table, set
`modern_downstream_enabled = true`. This gate covers HTTP and stdio.
The client must request the modern protocol on its next connection.
Existing legacy clients can continue to use their configured legacy servers.
See [settings](../SETTINGS.md#opt-into-mcp-2026-07-28) for the exact keys.

To test discovery upstream, choose an idle server used for ordinary synchronous calls.
Keep legacy task and interactive callback workloads on legacy. Set `modern_upstream_enabled = true` at the top of the file
and `protocol = "auto"` in that server's table. Plug watches the settings
file and may replace the affected connection. Leave other servers on legacy.

Validate with `plug config check`. Inspect the selected protocol in
`plug status --output json` after reload. Verify an ordinary read through each
client protocol before changing another upstream. A named server link uses
the same upstream connection and protocol as the combined endpoint.

## Rollback

Rollback is intentionally independent of server credentials and registrations.
Set both gates to false and validate the configuration:

```toml
modern_upstream_enabled = false

[http]
modern_downstream_enabled = false
```

```sh
plug config check
plug status --output json
```

Per-server `protocol` values may remain in the file; the global upstream gate
overrides them. OAuth credentials and client registrations do not need to be
deleted. This makes a rollback reversible instead of turning it into a fresh
setup.

## Practical impact for users

- Existing Claude, Cursor, and Codex connections retain their current behavior
  while the gates are off.
- A single modern server or client can be tested without migrating the other
  direction or the rest of the fleet.
- Modern tasks can continue after an HTTP request disconnects, then be queried
  or cancelled by the same authorized principal.
- Tracing and admitted extension metadata survive more proxy boundaries, making
  failures easier to correlate without trusting arbitrary upstream fields.
- Unsupported capabilities remain hidden, so a client does not begin a flow
  Plug cannot finish.

## Practical impact for agents

- A modern agent receives modern discovery and method semantics rather than a
  rewritten version string over the legacy lifecycle.
- Modern task ownership gives long-running work an explicit lifecycle instead
  of tying it to one HTTP request.
- Native modern-to-modern multi-round tool requests can pause for additional
  input and resume securely.
- Catalog behavior is deterministic and capability advertisement is conservative,
  reducing plans based on features that are not actually usable.
- Legacy agents continue to use the compatible surface they already understand.

## Modern tasks

The modern task path is policy-gated and owner-scoped. Tool access requires the
appropriate tool scope, task operations require task permission, and durable
operations require a stable authenticated identity. Task records are not shared
between principals. Cancellation, expiration, client revocation, and owner
teardown participate in cleanup.

Request disconnect and task cancellation are different events: disconnecting a
request does not silently abandon an accepted durable task, while an authorized
task cancellation is forwarded through the bounded upstream cancellation path.

## Native modern-to-modern multi-round tool requests

Plug supports multi-round tool continuations only when both sides use the modern
protocol. Continuation state is stored server-side and represented to the client
by an integrity-protected token bound to the authenticated principal, original
request, and selected route. It expires, is single-use, has bounded storage, and
is cleaned up on revocation or teardown.

This prevents another client from replaying or redirecting a continuation. It
also avoids treating a changed JSON-RPC request ID as proof of identity.

Mixed-era continuation bridging remains suppressed. A legacy-to-modern or
modern-to-legacy flow is not advertised as supported because Plug cannot yet
guarantee that every pause, reply, cancellation, and retry will complete without
stranding the request.

## Metadata and tracing

The modern adapter preserves admitted namespaced extension metadata, result and
descriptor metadata, supported schema information, and W3C `traceparent`,
`tracestate`, and `baggage` context. Unknown metadata is constrained by size,
nesting, and value-count limits.

Plug-reserved, authorization, credential, secret-shaped, identity, routing, and
continuation-control fields are stripped or rejected. Preserved metadata cannot
change who the caller is, what they may access, where a request routes, or which
continuation it resumes.

MCP Apps/UI metadata may pass through as opaque policy-limited data, but Plug
does not advertise the Apps/UI capability and does not render applications.

## Honest limitations

- Modern downstream negotiation is available behind the same global gate for
  HTTP, stdio, and daemon IPC; real installed clients remain on the legacy path
  until they actually request the modern protocol.
- Modern HTTP supports `subscriptions/listen` for catalog changes. Stdio
  and upstream subscription forwarding remain unavailable.
- Legacy callers can use synchronous tools on modern upstreams, including
  through `plug__invoke_tool`. Mixed-era continuation requests and
  task-plus-modern-upstream calls are also suppressed. Only native synchronous
  modern-to-modern continuation is supported.
- MCP Apps/UI capability advertisement is suppressed even when related metadata
  is preserved.
- Modern synthesized catalogs use private cache scope and zero TTL. A merged
  catalog cannot inherit one upstream’s cache lifetime.
- Both modern gates remain off by default until official or reference
  conformance peers and at least one independent real client and server validate
  the complete lifecycle.

These are deliberate capability boundaries, not silent fallbacks. Plug should
advertise a modern feature only when it can carry the operation through effects,
cancellation, authorization, and cleanup.

## Evidence required before changing the defaults

Default-on should require more than source tests:

- A reference or official MCP `2026-07-28` client and server both complete the
  supported lifecycle through Plug.
- At least one independent modern client and upstream server pass the same
  tests.
- Negotiation logs prove the requested and selected versions in both directions.
- Tools, resources, prompts, tasks, cancellation, OAuth, metadata, and native
  multi-round requests pass without cross-principal leakage or legacy
  regression.
- The operator rehearses the two-gate rollback and verifies the installed
  daemon afterward.

Until those checks pass on a released and installed build, the safe default is
the existing legacy lifecycle.
