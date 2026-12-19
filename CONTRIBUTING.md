# Contributing

Read [AGENTS.md](AGENTS.md) for the layout and operating rules. Pick up open
work from [STATUS.md](docs/STATUS.md) or GitHub issues.

## First checkout

Use stable Rust with rustfmt and Clippy (minimum version in `Cargo.toml`).
For Plug.app use a Mac with full Xcode 26 selected, Python 3 and XcodeGen
(`brew install xcodegen`). Shipping needs an authenticated GitHub CLI.

```sh
./scripts/setup-dev.sh     # check tools and enable this clone’s pre-push hook
./scripts/dev.sh --all --quick
```

A clean main checkout has no selected changes. For focused tests while
editing, use `cargo test -p plug-core <filter>` or
`swift test --package-path PlugApp/PlugIPC --filter <filter>`.

## Check a change

```sh
./scripts/dev.sh --list       # preview branch commits plus working changes
./scripts/dev.sh --quick      # selected formatting, lint and app architecture
./scripts/dev.sh              # selected checks and tests
./scripts/dev.sh --all        # force Rust and signed app tests
./scripts/dev.sh --all --unsigned  # CI mode for Macs without signing
```

Unsigned mode excludes signed reconciliation fixtures. Use the default
signed run on the maintainer Mac. Browser OAuth is opt-in even with `--all`.
With Node 24, run `npm ci && npx playwright install chromium webkit` once
and after Playwright updates. `./scripts/dev.sh --e2e` builds both test
binaries and runs Chromium and WebKit in addition to the selected checks.

## Try the app

`./scripts/dev-install.sh` builds an optimized local daemon, signs the bundle
with the team HJF7LN64XX Developer ID and replaces `/Applications/Plug.app`.
The app swaps its own daemon. Leave the running service to the app. Builds
and app tests queue within a checkout. Keep Cargo’s cache for incremental
builds. The installer clears it automatically above 40 GB.

## Ship a change

Review `git status --short` and `git diff HEAD`. Add only intended new files
by exact path. Include an Unreleased changelog entry for user-visible changes.

```sh
./scripts/ship.sh "fix: what changed"
```

This commits **all tracked edits**, pushes through the quick gate, opens a PR
and enables auto-merge. For mixed work, create a feature branch, commit only
the intended paths and run `./scripts/ship.sh` without a message. Follow the
printed PR link to confirm the merge. Fetch the latest main before starting
dependent work. Local branches are yours to keep or remove.

On main, the **Classify changes** summary links to a successful PR run
when its tested merge has the same base and tree. A different base, missing
evidence or dependency lockfile change runs the selected checks on main.
Use **Re-run all jobs** on the main run to force fresh checks.

## Expectations

- Behavior changes come with tests. Protocol, config, auth, routing, IPC, and
  transport changes need focused coverage.
- Plug is a gateway, not a leaf server. Keep capability synthesis,
  namespaced routing, reverse-request routing, and daemon IPC intact; do not
  swap them for SDK defaults.
- A change that can break a documented client (Claude Code, Claude Desktop,
  Cursor, Codex, Zed, Gemini CLI, VS Code Copilot, and the rest in
  `docs/CLIENT-COMPAT.md`) stays backward-compatible behind configuration or
  documents the migration.
