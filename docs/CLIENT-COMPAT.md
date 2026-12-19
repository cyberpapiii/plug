# Client Compatibility Reference

This is the definitive reference for every AI client's MCP behavior, quirks, and requirements. `plug` must handle ALL of these correctly.

## Link individual servers

In **Add Client**, choose **All of Plug** or **Pick servers**. Change a linked
app from its client page with **Gets → Change**. Selecting individual servers
replaces that app's combined entry. A native connector with the same name
stays in place and the Plug entry gets a `plug-` prefix.

```sh
plug link cursor --yes --server mail --server docs
plug link cursor --yes --transport http --server mail
plug link cursor --yes
```

The last command restores the combined link. Let the client reread its
settings when its current work is done. For manual setup, copy **Server
address** from its page, or run `plug connect --server mail` over stdio.
Use the exact configured name. After a rename, relink each named entry.

A named endpoint like `/mcp/mail` lists only the selected server's tools,
without prefixes or Plug search. The same allow list, blocks, activity,
health, concurrency limits and upstream sign-in apply. The named surface
supports direct tools and authorized watches. Use the combined endpoint
for prompts, resources, tasks and gateway-wide event sources.

Each remote OAuth address needs its own approval. A named token cannot be
used at another address, even on the same host. A shared bearer works at
every address. A named link controls presentation and does not replace
access rules. Neither link type requires modern mode.

## Current Naming Contract

The combined endpoint uses the following names.

- most servers use `ServerName__tool_name`
- the `workspace` server is decomposed into sub-service prefixes such as `Gmail__...` and `GoogleDocs__...`

Treat this as current truth when reasoning about client display behavior.

## Icon Display Contract

The combined endpoint advertises Plug's own icon in top-level `initialize.serverInfo.icons` because clients connect to Plug as the parent MCP server. Upstream server icons are source metadata, not replacements for Plug's top-level identity.

Plug advertises PNG icons first (`16x16` through `512x512`) and keeps the SVG as a final fallback. These top-level Plug icons are embedded as `data:` URIs so clients do not need to fetch Plug branding from GitHub during initialize. This matches the practical client compatibility shape of the MCP spec: clients that render icons must support PNG/JPEG, while SVG support is optional.

For clients that render MCP item icons, Plug forwards source-specific icons on routed tools/resources/prompts:

- explicit upstream item `icons` win
- otherwise the upstream server's normalized HTTPS `serverInfo.icons` are used as a fallback
- unsafe schemes, untrusted SVG, invalid sizes, and oversized inline `data:` icons are dropped before forwarding
- server-level `data:` icons stay in upstream inventory instead of being copied onto every routed item

Operator JSON also exposes the normalized upstream metadata so clients or diagnostics can show which routed tools came from which branded upstream server.

Claude Desktop is linked through its normal MCP configuration and `plug connect`. Its UI may choose whether to render runtime MCP `serverInfo.icons`; Plug's macOS app packaging is separate from that protocol metadata.

Codex Desktop currently documents MCP server configuration but does not document rendering MCP icon metadata. Treat Plug's `icons` fields as correct metadata for clients that support them, not as a guarantee that Codex Desktop will show the image in its current MCP panel.

## Install and link once

On macOS, install one signed `Plug.app` from the website/GitHub DMG or the
Homebrew Cask, then open it once. Plug.app owns the GUI, `plug` command,
background daemon, client links, and updates. Client configurations should
invoke `plug connect`; they should not point at a separately installed binary.
Headless macOS is unsupported because first-use ServiceManagement and Keychain
consent need a logged-in GUI session.

For Linux and source builds, see the [operator guide](OPERATOR-GUIDE.md).

---

## Client Matrix

| Client | Transport | Tool Limit | Config Format | Config Location |
|--------|-----------|-----------|---------------|-----------------|
| Claude Code | stdio | None (tool search at >10% ctx) | JSON | `.mcp.json` or `~/.claude.json` |
| Claude Desktop | stdio, SSE, Streamable HTTP | None | JSON | `~/Library/Application Support/Claude/claude_desktop_config.json` |
| Cursor | stdio, SSE, Streamable HTTP | **None** (Dynamic Context Discovery) | JSON | `.cursor/mcp.json` or `~/.cursor/mcp.json` |
| Devin | stdio, SSE, Streamable HTTP | None documented (legacy Cascade agent: **100**) | JSON | `~/.config/devin/mcp_config.json` |
| VS Code Copilot | stdio, SSE, Streamable HTTP | **128** | JSON | `.vscode/mcp.json` or `~/Library/Application Support/Code/User/mcp.json` |
| GitHub Copilot CLI | stdio, Streamable HTTP | None documented | JSON | `~/.copilot/mcp-config.json` |
| Pi | stdio, Streamable HTTP (no SSE) | None documented | JSON | `~/.pi/agent/mcp.json` or `.pi/mcp.json` |
| Warp | stdio, Streamable HTTP | None documented | JSON | `~/.warp/.mcp.json` or `.warp/.mcp.json` |
| Kiro | stdio, Streamable HTTP | None documented | JSON | `~/.kiro/settings/mcp.json` or `.kiro/settings/mcp.json` |
| Gemini CLI | stdio, SSE, Streamable HTTP | None documented | JSON | `~/.gemini/settings.json` |
| Codex CLI | stdio, Streamable HTTP | None documented | TOML | `~/.codex/config.toml` |
| Grok Build | stdio, Streamable HTTP | None documented | TOML | `~/.grok/config.toml` |
| OpenCode | SSE, Streamable HTTP | None documented | Config file | Varies |
| Zed | stdio only | None documented | JSON | `settings.json` |
| Factory/Droid | stdio, HTTP | None documented | CLI config | Varies |

Remote connectors (Claude Desktop's remote connector, ChatGPT, Grok Bot) reach
Plug at `https://<public_base_url>/mcp` with downstream OAuth instead of
`plug connect`. Claude Desktop and ChatGPT are certified live; Grok Bot is
recognised by name and icon but unproven. Setup is in the
[operator guide](OPERATOR-GUIDE.md).

---

## Lazy Tool Discovery Defaults

`plug` resolves a lazy tool policy per client target. The defaults are intentionally conservative:

| Client | Default lazy mode | Why |
|--------|-------------------|-----|
| Claude Code | `native` | Claude Code has native deferred tool discovery and should receive the normal routed catalog. |
| Cursor | `native` | Cursor has Dynamic Context Discovery and should receive the normal routed catalog. |
| Codex CLI | `native` | Codex has native lazy/deferred tool search semantics and should receive the normal routed catalog. |
| OpenCode | `bridge` | OpenCode currently benefits from a `plug`-owned small bridge surface instead of seeing hundreds of tools eagerly. |
| Claude Desktop | `standard` | No proven lazy/deferred path in `plug`; keep normal full-tool behavior. |
| Devin | `standard` | Keep normal behavior with existing tool-limit filtering. |
| VS Code Copilot | `standard` | Keep normal behavior with existing tool-limit filtering. |
| Grok Build | `standard` | No lazy discovery path is documented; keep normal behavior. |
| Gemini CLI | `standard` | Keep normal behavior and prioritize fast discovery responses. |
| Zed | `standard` | Keep normal behavior. |
| Unknown clients | `standard` | Safe fallback: do not hide tools unless the client target is known or configured. |

Operators can inspect resolved modes with `plug clients` and override them in config:

```toml
[lazy_tools]
mode = "auto" # auto, standard, native, bridge

[lazy_tools.clients]
opencode = "bridge"
"claude-code" = "native"
```

Mode meanings:

- `standard`: expose the normal routed tool catalog, subject to existing client-specific filtering.
- `native`: expose the normal routed tool catalog and rely on the client to perform its own deferred/lazy loading.
- `bridge`: expose only `plug__search_tools` until search loads a bounded ranked set of real routed tools into the session.

Bridge clients initially see one tool:

- `plug__search_tools`

The intended bridge flow is `plug__search_tools` -> direct call to the real routed tool name. Search returns compact ranked matches (`include_schemas: true` also returns definitions), loads those matches into a bounded session working set, evicts the oldest loaded tools when necessary, and emits a targeted `tools/list_changed` notification so the client can refresh the callable tool list.

Deprecated `meta_tool_mode = true` is separate from bridge mode. It keeps the legacy meta-tool contract for compatibility, including `plug__invoke_tool`, but OpenCode/default bridge mode does not expose that wrapper.

---

## Detailed Client Profiles

### Claude Code

**Transport**: stdio via `plug connect`
**Config format**: JSON
```json
// .mcp.json (project-level) or ~/.claude.json (global)
{
  "mcpServers": {
    "plug": {
      "command": "plug",
      "args": ["connect"]
    }
  }
}
```

**Behavior**:
- Supports roots, sampling
- Tool Search: when tool definitions exceed ~10% of context window, Claude Code switches to lazy-loading — it sends tool descriptions only (no schemas) and fetches full schemas on demand
- This is the ideal client for `plug` — it already handles large tool sets gracefully

**plug implications**:
- Default lazy mode: `native`
- Return the normal routed tool catalog; Claude Code manages token efficiency itself
- Support native tool search behavior if Claude Code sends it

---

### Claude Desktop

**Transport**: stdio (local), SSE or Streamable HTTP (remote)
**Config format**: JSON
```json
// ~/Library/Application Support/Claude/claude_desktop_config.json
{
  "mcpServers": {
    "plug": {
      "command": "plug",
      "args": ["connect"]
    }
  }
}
```

**Behavior**:
- Supports resources, prompts, tools, roots
- Can connect to remote MCP servers via HTTP
- SSE may be deprecated in future Claude Desktop versions

**CRITICAL: Remote connector limitations (discovered 2026-03-10)**:
- Remote MCP connector sends `tools/list` once and ignores `nextCursor` — does NOT follow pagination
- Does NOT open SSE stream (GET /mcp), so never receives `tools/list_changed` notifications
- Workaround: set PAGE_SIZE large enough (500+) so all tools fit in a single page
- After config changes (enabling/disabling upstream servers), remote clients must disconnect and reconnect to see updated tool lists
- See: `docs/archive/bug-reports/pagination-cursor-forwarding-and-remote-client-blanking.md`

**plug implications**:
- Standard stdio connection via `plug connect`
- For remote HTTP: ensure all tools fit in one page (PAGE_SIZE >= total tool count)
- Cannot rely on `tools/list_changed` notifications reaching remote Claude Desktop clients

---

### Cursor

**Transport**: stdio, SSE, Streamable HTTP
**Config format**: JSON
```json
// .cursor/mcp.json (project) or ~/.cursor/mcp.json (global)
{
  "mcpServers": {
    "plug": {
      "command": "plug",
      "args": ["connect"]
    }
  }
}
```

**UPDATED (2026-03-03): 40-TOOL LIMIT ELIMINATED**:
- Cursor released "Dynamic Context Discovery" in January 2026
- Users report 80+ tools working without warnings
- 46.9% reduction in agent token usage
- The old 40-tool limit only applies to pre-v2.3 Cursor
- `clientInfo.name`: `cursor-vscode`

**plug implications**:
- No tool limit filtering needed for current Cursor versions
- Still detect Cursor via `clientInfo.name` for any future version-aware behavior
- Keep configurable tool limits as a safety valve
- Default lazy mode: `native`

**Forum reference**: https://forum.cursor.com/t/mcp-server-40-tool-limit-in-cursor-is-this-frustrating-your-workflow/81627

---

### Devin

Formerly Windsurf. The Plug target is `devin`; `windsurf` is still accepted as
an alias.

**Transport**: stdio, SSE, Streamable HTTP
**Config format**: JSON
```json
// ~/.config/devin/mcp_config.json (Devin CLI v3000.3+ and Devin Desktop)
// .devin/mcp_config.json in a project
```

**BEHAVIOR**:
- Devin Desktop's default agent and the Devin CLI publish no tool ceiling.
- Cascade, the desktop app's legacy agent, caps at 100 tools across all
  servers and still introduces itself as `windsurf-client`. It reads the old
  `~/.codeium/windsurf/mcp_config.json`, which Plug imports from but no longer
  writes.

**plug implications**:
- Detect from `clientInfo.name`
- A session that reports `windsurf-client` is filtered to 100 tools when
  `tool_filter_enabled` is on

---

### VS Code Copilot

**Transport**: stdio, SSE, Streamable HTTP
**Config format**: JSON
```json
// .vscode/mcp.json, or mcp.json in the user profile folder
{
  "servers": {
    "plug": {
      "type": "stdio",
      "command": "plug",
      "args": ["connect"]
    }
  }
}
```

The key is `servers`, not `mcpServers`. VS Code also reads Copilot CLI's
`~/.copilot/mcp-config.json`, so linking both shows Plug twice in VS Code.

### GitHub Copilot CLI

**Transport**: stdio, Streamable HTTP
**Config format**: JSON
```json
// ~/.copilot/mcp-config.json
{
  "mcpServers": {
    "plug": {
      "type": "local",
      "command": "plug",
      "args": ["connect"],
      "tools": ["*"]
    }
  }
}
```

`type` and `tools` are required. A remote entry uses `"type": "http"` and a
`url`. Checked against GitHub's docs on 2026-10-03.

### Pi, Warp, Kiro

All three take the plain `mcpServers` shape: `command` and `args` for a local
server, `url` for a remote one. Pi has had MCP built in since 0.99.0 and
rejects `"type": "sse"`. Warp starts the servers it finds in its file without
being asked. Checked against each vendor's docs on 2026-10-03.

**BEHAVIOR — 128 TOOL LIMIT**:
- Hard limit of 128 tools
- OAuth 2.1 supported for remote servers
- GA since July 2025
- Auto-discovers tools from other installed extensions
- `Configure Tools` UI allows budget management

**plug implications**:
- Detect and filter to 128
- Support OAuth 2.1 passthrough for remote connections

---

### Gemini CLI

**Transport**: stdio, SSE, AND Streamable HTTP (all three supported)
**Config format**: JSON
**`clientInfo.name`**: `gemini-cli-mcp-client`
```json
// ~/.gemini/settings.json
{
  "mcpServers": {
    "plug": {
      "command": "plug",
      "args": ["connect"]
    }
  }
}
```

**UPDATED (2026-03-03)**: Gemini CLI supports ALL transports — stdio, SSE, and Streamable HTTP — not just "Direct HTTP" as previously documented. Can be configured as either stdio or HTTP.

**CRITICAL BEHAVIORS**:
1. **Calls `list_prompts` FIRST** — before `tools/list`. If `prompts/list` hangs or times out, tools are NEVER discovered. Sequential discovery, not parallel.
2. **Hardcoded 60s timeout** — Gemini CLI has a hardcoded 60-second timeout for MCP discovery that ignores any configured timeout. If all list operations don't complete within 60s, the server is considered unavailable.
3. **Random OAuth callback ports** — if OAuth is used, callback ports are random and may not stay alive, causing `ERR_CONNECTION_REFUSED`

**plug implications**:
- `prompts/list` MUST respond instantly (< 100ms). Return cached or empty.
- `tools/list` MUST also respond quickly. Pre-cache tool lists at startup.
- Gemini can connect via stdio OR HTTP — both paths must work
- Test with Gemini CLI as part of compatibility validation

**Bug reference**: https://github.com/google-gemini/gemini-cli/issues/7324

---

### Codex CLI

**Transport**: stdio (primary), Streamable HTTP
**Config format**: TOML
```toml
# ~/.codex/config.toml
[mcp_servers.plug]
type = "stdio"
command = "plug"
args = ["connect"]
# bearer_token_env_var = "PLUG_TOKEN"  # for HTTP mode
```

**CRITICAL BEHAVIOR**:
- Calls `resources/list` FIRST — before tools/list
- If `resources/list` returns an ERROR (not empty list), Codex marks the entire server as unavailable
- Must return `{"resources": []}` — NOT an error

**Other behaviors**:
- Configurable `startup_timeout_sec` and `tool_timeout_sec`
- Supports elicitation

**plug implications**:
- ALWAYS return `{"resources": []}` for `resources/list` if no upstream servers provide resources
- Never return an error for `resources/list`
- Test with Codex as part of compatibility validation
- Default lazy mode: `native`

---

### Grok Build

xAI's coding agent CLI (`grok`). The Plug target is `grok-build`; `grok` is
accepted as an alias.

**Transport**: stdio, Streamable HTTP
**Config format**: TOML, the same `[mcp_servers.<name>]` shape as Codex CLI
```toml
# ~/.grok/config.toml, or .grok/config.toml in a project (the project file wins)
[mcp_servers.plug]
command = "plug"
args = ["connect"]
```

**Other behaviors**:
- Also reads Claude Code-style `.mcp.json` files, so a project linked for
  Claude Code is already linked for Grok Build
- Tools are namespaced `<server>__<tool>`
- `clientInfo.name` is not documented; detection is fuzzy on `grok`

**Grok Bot**, xAI's desktop agent, is a different client. It attaches MCP
servers over HTTPS on the public internet only, cannot reach localhost, and has
no config file on this Mac, so Plug has no link target for it. It reaches Plug
the way ChatGPT does, through `https://<public_base_url>/mcp` with downstream
OAuth, and Plug recognises it by name.

---

### OpenCode

**Transport**: SSE and Streamable HTTP (auto-negotiation)
**`clientInfo.name`**: `opencode`

**UPDATED (2026-03-03)**: OpenCode now supports Streamable HTTP with auto-negotiation. Legacy SSE support remains for backwards compatibility but is no longer the only option.

**plug implications**:
- Default lazy mode: `bridge`
- OpenCode can connect via Streamable HTTP (preferred) or legacy SSE
- Legacy SSE endpoint (`/sse`) still useful for older OpenCode versions
- Lower priority for legacy SSE implementation since OpenCode now auto-negotiates
- Bridge mode keeps the initial `tools/list` small and lets the agent search for real tools, which loads the ranked matches into its session working set.
- Once loaded, tools appear under the same routed names they use in standard mode, so downstream permission/approval behavior remains as specific as the client allows.

---

### Zed

**Transport**: stdio only
**Config format**: JSON in Zed settings

**BEHAVIOR**:
- No HTTP/SSE support at all
- Cannot connect to remote servers
- Protocol version may lag behind latest spec

**plug implications**:
- Connect via `plug connect` (stdio)
- Standard operation, no special handling

---

### Factory/Droid

**Transport**: stdio (local), HTTP (remote)
**Auth**: OAuth for HTTP, API key for stdio

**BEHAVIOR**:
- Tokens stored in system keyring (global, not per-project)
- Short default timeouts
- Interactive `/mcp` UI for configuration

**plug implications**:
- Standard stdio connection
- Be aware of short timeouts — respond quickly

---

## MCP Feature Support Matrix

This shows which features each client actually supports (not just what the spec defines):

| Feature | Claude Code | Claude Desktop | Cursor | Devin | VS Code | Gemini | Codex | OpenCode | Zed |
|---------|------------|---------------|--------|----------|---------|--------|-------|----------|-----|
| Tools | Yes | Yes | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| Resources | Yes | Yes | Yes | -- | -- | -- | -- | -- | -- |
| Prompts | Yes | Yes | Yes | -- | -- | Yes | -- | -- | Yes |
| Sampling | -- | -- | Yes | -- | Yes | -- | -- | -- | -- |
| Tasks | -- | -- | Yes | -- | Yes | -- | -- | -- | -- |
| Roots | Yes | Yes | Yes | -- | Yes | -- | -- | -- | -- |
| Elicitation | -- | -- | Yes | -- | Yes | -- | Yes | -- | -- |
| Discovery | -- | -- | Yes | Yes | Yes | -- | -- | -- | -- |
| Tool Search | Yes | -- | -- | -- | -- | -- | Native | Bridge | -- |

**plug implications**:
- Tools must work for ALL clients (universal support)
- Resources and Prompts must pass through but gracefully degrade (return empty lists for clients that don't request them)
- Advanced features (sampling, tasks, elicitation) are pass-through only — forward to the client that initiated the request

---

## Client Detection Strategy

Detect client type from `clientInfo.name` in `InitializeRequest` using exact match as primary, fuzzy fallback as secondary (ADR-007 in `docs/archive/DECISIONS.md`):

**Confirmed `clientInfo.name` values** (verified 2026-03-03):

| Client | `clientInfo.name` |
|--------|-------------------|
| Claude Code | `claude-code` |
| Claude Desktop | `claude-ai` |
| Cursor | `cursor-vscode` |
| Devin (Cascade agent) | `windsurf-client` |
| VS Code Copilot | `Visual-Studio-Code` |
| Gemini CLI | `gemini-cli-mcp-client` |
| OpenCode | `opencode` |
| Zed | `Zed` |

Detection is exact match first, then a lowercase fuzzy fallback, in
`plug-core/src/client_detect.rs`. Unknown clients get no tool limit and the
full catalog.

**Source**: Apify MCP Client Capabilities Index, `docs/archive/research/client-validation.md`

---

## Config Auto-Import Locations

`plug setup` scans these on first run:

| Client | Path | Format |
|--------|------|--------|
| Claude Desktop | `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) | JSON |
| Claude Code | `~/.claude.json` or `.mcp.json` in cwd | JSON |
| Cursor | `~/.cursor/mcp.json` | JSON |
| Devin | `~/.config/devin/mcp_config.json`, plus the legacy `~/.codeium/windsurf/mcp_config.json` | JSON |
| VS Code | `~/Library/Application Support/Code/User/mcp.json`, `~/.vscode/mcp.json`, or `.vscode/mcp.json` in cwd | JSON |
| GitHub Copilot CLI | `~/.copilot/mcp-config.json` or `.github/mcp.json` in cwd | JSON |
| Pi | `~/.pi/agent/mcp.json` or `.pi/mcp.json` in cwd | JSON |
| Warp | `~/.warp/.mcp.json` or `.warp/.mcp.json` in cwd | JSON |
| Kiro | `~/.kiro/settings/mcp.json` or `.kiro/settings/mcp.json` in cwd | JSON |
| Codex | `~/.codex/config.toml` | TOML |
| Grok Build | `~/.grok/config.toml` | TOML |
| Gemini | `~/.gemini/settings.json` | JSON |

All of these store MCP server configs in slightly different JSON/TOML schemas. Plug parses each and normalizes into its own TOML format.
