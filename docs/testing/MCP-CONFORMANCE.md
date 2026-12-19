# MCP compatibility and conformance evidence

This inventory separates behavior that Plug proves in its own test suite from
behavior that has been exercised against an independent MCP implementation.
It deliberately does not describe local integration tests as official MCP
conformance.

The machine-readable inventory is
[`mcp-compatibility-inventory.tsv`](mcp-compatibility-inventory.tsv). Its status
terms mean:

- `proven-local`: a checked-in Plug test exercises the named behavior.
- `dormant`: Plug intentionally suppresses the path because it cannot yet
  translate it faithfully.
- `unavailable-external`: the required external peer or adapter was not
  available, so no result exists.
- `observed-peer`: an installed program and version were observed, but its MCP
  protocol support was not inferred from that version.

These labels are scoped to each row's surface. A proven tools call does not
prove OAuth, resources, prompts, subscriptions, tasks, or every transport in
the same protocol pair.

## Reproducing the evidence

Run the inventory check, which is fast and makes no network calls:

```sh
scripts/check-mcp-conformance.sh inventory
```

Run the focused repository tests behind the `proven-local` rows:

```sh
scripts/check-mcp-conformance.sh local
```

`local` first lists the relevant Cargo test targets and fails if any configured
selector matches zero tests. It also verifies that every `proven-local`
inventory evidence selector maps to the local run. The selector guard has a
fast deterministic check that does not compile or run the Rust suite:

```sh
scripts/check-mcp-conformance.sh self-test
```

The external conformance modes are intentionally not part of the default
repository gates. They never start, install, configure, or stop Plug. An
operator must separately start a disposable HTTP endpoint with the intended
configuration and explicitly supply its URL:

```sh
PLUG_MCP_CONFORMANCE_URL=http://127.0.0.1:3000/mcp \
  scripts/check-mcp-conformance.sh official-legacy-server

PLUG_MCP_CONFORMANCE_URL=http://127.0.0.1:3000/mcp \
  scripts/check-mcp-conformance.sh official-modern-server
```

Both modes pin `@modelcontextprotocol/conformance@0.2.0` and run the active
server checks for the selected revision. Explicit external runs may download
the runner through npx.

Results are written outside the repository by default and their location is
printed. Set `PLUG_MCP_CONFORMANCE_RESULTS_DIR` to choose a durable directory.
The operator must preserve the suite version, command, Plug commit, endpoint
configuration, and generated `checks.json` files before changing an
`unavailable-external` inventory row.

## Current four-way protocol matrix

| Downstream | Upstream | Current evidence | Product posture |
| --- | --- | --- | --- |
| Legacy | Legacy | Broad local regression coverage | Supported compatibility path |
| Legacy | Modern | Every `tools/call` is rejected before upstream effect | Dormant, fail closed; no cross-era call adapter |
| Modern | Legacy | Ordinary tools and local task wrapping proven locally | Partial adapter, opt-in |
| Modern | Modern | Discovery, sessionless catalogs, ordinary tools, and MRTR proven locally | Native path, opt-in, see server evidence below |

No installed Claude, Cursor, or Codex version is marked modern-capable here.
Installed-version strings do not prove which protocol a real connection
requested or negotiated. That claim requires a captured connection or an
independent conformance run.

The same boundary applies upstream. A non-secret read of the installed Plug
configuration on 2026-08-04 found 13 configured peers, all using the default
legacy protocol mode:

| Transport | Configured peer names |
| --- | --- |
| stdio | `figma`, `imcp`, `oura`, `slack` |
| HTTP | `context7`, `exa`, `imessage`, `krisp`, `notion`, `supabase`, `svelte`, `todoist`, `workspace` |

This proves configuration presence only. It does not prove that a peer was
reachable or which version a live connection negotiated.

## External-suite boundary

The official MCP project publishes
[`@modelcontextprotocol/conformance`](https://github.com/modelcontextprotocol/conformance).
Its server runner can test an already-running HTTP endpoint. Its client runner
expects a command that accepts the scenario server URL appended by the suite.
Plug does not yet expose that client-adapter contract, so upstream-facing
official client conformance remains explicitly unavailable rather than being
papered over with a custom local mock.

## Disposable two-revision server check

Run `scripts/check-mcp-conformance.sh reference` with Python 3, Node, npm,
patch and Cargo. This downloads the pinned [TypeScript reference server](https://github.com/modelcontextprotocol/conformance/tree/42652fa94e5797dab97380c765564ecb2d4ccbbe/examples/servers/typescript)
into a temporary directory, verifies its files, and binds it to a random
loopback port. The two gateways are disposable. No installed daemon is used.

The example's `test_streaming_elicitation` sends two JSON messages in a
single application/json response. [The fixture patch](../../scripts/mcp-reference-sse.patch)
gives it SSE framing, a progress field and the request's progress token.
The official runner and assertions remain unchanged. The corrected run
passed 72/72 and 114/114. Use `scripts/check-mcp-conformance.sh reference-raw`
to compare the original responses (72/72 and 113/114). The raw command
propagates the failing exit status. Retire the patch when the upstream
example passes both suites on its own.
