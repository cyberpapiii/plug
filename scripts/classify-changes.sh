#!/usr/bin/env bash
# Decide which validation lanes a change set needs.
#
# One implementation, two callers: the CI `classify` job and the local
# `scripts/dev.sh` gate. Keeping it in one file is deliberate. A second copy
# of these rules would drift, and the local gate would start disagreeing with
# the gate that actually blocks a merge.
#
# Usage:
#   scripts/classify-changes.sh <base-ref> [head-ref]
#   scripts/classify-changes.sh --working-tree
#
# Prints three `key=value` lines on stdout:
#   rust=true|false
#   app=true|false
#   e2e=true|false
set -euo pipefail

emit() {
  printf 'rust=%s\napp=%s\ne2e=%s\n' "$1" "$2" "$3"
}

# `${1-...}` and not `${1:-...}`: an explicitly empty first argument is CI
# handing over an unknown base. That must fall through to the fail-safe below
# and run every lane, never to working-tree mode against a clean checkout.
mode="${1---working-tree}"
base=""
head=""

case "$mode" in
  --working-tree)
    # Include commits already made on this branch as well as local edits.
    if git rev-parse --verify -q origin/main >/dev/null; then
      base="$(git merge-base origin/main HEAD)"
    elif git rev-parse --verify -q main >/dev/null; then
      base="$(git merge-base main HEAD)"
    else
      emit true true true
      exit 0
    fi
    ;;
  -h | --help)
    sed -n '2,16p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    base="$mode"
    head="${2:-HEAD}"
    # Fail safe: an unknown base runs every lane rather than skipping one.
    if [[ -z "$base" ]] || ! git cat-file -e "${base}^{commit}" 2>/dev/null; then
      emit true true true
      exit 0
    fi
    ;;
esac

# Read both sides of renames. Capture output before the loop so a failing
# diff cannot look like a clean tree.
if [[ -n "$head" ]]; then
  paths="$(git diff --no-renames --name-only "$base" "$head" --)"
else
  paths="$(git diff --no-renames --name-only "$base" -- && git ls-files --others --exclude-standard)"
fi

rust=false
app=false
e2e=false

while IFS= read -r path; do
  [[ -n "$path" ]] || continue
  case "$path" in
    docs/guides/agent-setup.md) app=true ;;
    docs/assets/plug-icon.svg) rust=true; e2e=true ;;
    docs/assets/plug-icon-*.png) rust=true ;;
    scripts/lib/app-build.sh | scripts/lib/version.sh) rust=true; app=true ;;
    docs/* | *.md) ;;
    # The CLI's service tests read the app's launchd plist.
    PlugApp/PlugApp/Resources/com.plug.daemon.plist)
      rust=true
      app=true
      ;;
    PlugApp/*) app=true ;;
    testdata/*)
      rust=true
      app=true
      ;;
    package.json | package-lock.json | playwright.config.* | tests/e2e/*)
      e2e=true
      ;;
    # What the browser tests run: the sign-in pages, the `plug auth` commands
    # that drive them, and the mock server.
    plug-core/src/downstream_oauth/* | plug-core/src/http/* | plug-core/src/oauth.rs | \
      plug/src/commands/auth* | plug-test-harness/*)
      rust=true
      e2e=true
      ;;
    scripts/check-app-architecture.sh | scripts/test-app.sh) app=true ;;
    .github/workflows/* | scripts/classify-changes.sh | scripts/verified-pr.sh)
      rust=true
      app=true
      e2e=true
      ;;
    *) rust=true ;;
  esac
done <<< "$paths"

emit "$rust" "$app" "$e2e"
