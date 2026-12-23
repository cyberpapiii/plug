# MCP conformance

`cargo test --workspace` proves Plug's own handling of both protocol
revisions. That is not official MCP conformance, which needs an independent
client and server. The check below supplies both.

## Run the official suite

```sh
python3 scripts/mcp-reference.py        # corrected reference server
python3 scripts/mcp-reference.py --raw  # original reference server
```

This needs Python 3, Node, npm, patch, Cargo and network access. It downloads
the pinned [TypeScript reference server](https://github.com/modelcontextprotocol/conformance/tree/42652fa94e5797dab97380c765564ecb2d4ccbbe/examples/servers/typescript)
into a temporary directory, verifies its files, and binds it to a random
loopback port. It then runs the ignored test `official_mcp_server_suites`,
which starts a disposable Plug gateway for each revision and points
[`@modelcontextprotocol/conformance@0.2.0`](https://github.com/modelcontextprotocol/conformance)
at it. No installed daemon is used. The test prints where it writes the
results.

The example's `test_streaming_elicitation` sends two JSON messages in a
single application/json response. [The fixture patch](../../scripts/mcp-reference-sse.patch)
gives it SSE framing, a progress field and the request's progress token.
The official runner and assertions remain unchanged. The corrected run
passes 72/72 and 114/114. The original responses pass 72/72 and 113/114, so
`--raw` exits with a failure. Retire the patch when the upstream example
passes both suites on its own.

To check a disposable endpoint you started yourself:

```sh
npx --yes @modelcontextprotocol/conformance@0.2.0 server --suite active \
  --url http://127.0.0.1:3000/mcp --spec-version 2026-07-28
```

## Current four-way protocol matrix

| Downstream | Upstream | Current evidence | Product posture |
| --- | --- | --- | --- |
| Legacy | Legacy | Broad local regression coverage, official server suite | Supported compatibility path |
| Legacy | Modern | Every `tools/call` is rejected before upstream effect | Dormant, fail closed; no cross-era call adapter |
| Modern | Legacy | Ordinary tools and local task wrapping proven locally | Partial adapter, opt-in |
| Modern | Modern | Discovery, sessionless catalogs, ordinary tools, and MRTR proven locally, official server suite | Native path, opt-in |

A proven tools call does not prove OAuth, resources, prompts, subscriptions,
tasks, or every transport in the same protocol pair. No installed Claude,
Cursor, or Codex version is marked modern-capable here: a version string does
not prove which protocol a real connection negotiated.

The suite's client runner expects a command that accepts the scenario server
URL appended by the suite. Plug has no such adapter, so its upstream side has
no official client result.

The August 2026 inventory of evidence and installed peers is in
[the archive](../archive/mcp-compatibility-inventory.tsv).
