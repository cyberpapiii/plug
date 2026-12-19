#!/usr/bin/env bash
# Run the CI lanes a change actually needs, locally, before pushing.
#
#   scripts/dev.sh                 branch commits and working tree, with tests
#   scripts/dev.sh --quick         formatting, lint and architecture checks
#   scripts/dev.sh --base main     committed changes against a base ref
#   scripts/dev.sh --all           force Rust and app lanes
#   scripts/dev.sh --unsigned      skip signing and signed app fixtures (CI)
#   scripts/dev.sh --e2e           also build and run browser OAuth tests
#   scripts/dev.sh --list          print the selected lanes and exit
#
# Browser setup: npm ci && npx playwright install chromium webkit
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

quick=false
unsigned=false
all=false
want_e2e=false
list_only=false
base=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --unsigned) unsigned=true ;;
    --quick) quick=true ;;
    --all) all=true ;;
    --e2e) want_e2e=true ;;
    --list) list_only=true ;;
    --base)
      base="${2:?--base needs a ref}"
      shift
      ;;
    -h | --help)
      sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
  shift
done

if [[ "$quick" == true && "$want_e2e" == true ]]; then
  echo "--quick excludes tests. Run --e2e separately." >&2
  exit 2
fi

if [[ "$all" == true ]]; then
  rust=true
  app=true
  e2e=true
else
  if [[ -n "$base" ]]; then
    lanes="$(./scripts/classify-changes.sh "$base" HEAD)"
  else
    lanes="$(./scripts/classify-changes.sh --working-tree)"
  fi
  eval "$lanes"
fi

# The e2e lane is opt-in even when the classifier selects it.
if [[ "$e2e" == true && "$want_e2e" == false && "$quick" == false ]]; then
  echo "Browser OAuth checks apply. Include them with --e2e." >&2
fi
e2e="$want_e2e"

if [[ "$list_only" == true ]]; then
  printf 'rust=%s app=%s e2e=%s\n' "$rust" "$app" "$e2e"
  exit 0
fi

if [[ "$rust" == false && "$app" == false && "$e2e" == false ]]; then
  echo "No local checks selected."
  exit 0
fi

failed=()

step() {
  local label="$1"
  shift
  local start
  start=$(date +%s)
  printf '\n\033[1m== %s\033[0m\n' "$label"
  if "$@"; then
    printf '\033[32mok\033[0m  %s (%ss)\n' "$label" "$(($(date +%s) - start))"
  else
    printf '\033[31mFAIL\033[0m %s (%ss)\n' "$label" "$(($(date +%s) - start))"
    failed+=("$label")
  fi
}

if [[ "$rust" == true ]]; then
  step "cargo fmt" cargo fmt --check
  step "cargo clippy" env -u RUSTFLAGS cargo clippy --workspace --all-targets -- -D warnings
  [[ "$quick" == true ]] || step "cargo test" cargo test --workspace
fi

if [[ "$app" == true ]]; then
  step "PlugApp architecture" ./scripts/check-app-architecture.sh
  if [[ "$quick" == false ]]; then
    if [[ "$unsigned" == true ]]; then
      step "PlugApp and PlugIPC tests (signed fixtures excluded)" ./scripts/test-app.sh --unsigned
    else
      step "PlugApp and PlugIPC tests" ./scripts/test-app.sh
    fi
  fi
fi

browser_tests() {
  if [[ ! -x node_modules/.bin/playwright ]]; then
    echo "Run npm ci && npx playwright install chromium webkit first." >&2
    return 1
  fi
  cargo build --locked -p plug-mcp -p plug-test-harness --bins || return 1
  # The browser fixture verifies the installed bundle on every restart.
  # Keep dev-install from swapping that bundle during the suite.
  if [[ "$OSTYPE" == darwin* ]]; then
    # shellcheck source=scripts/lib/app-build.sh
    source "$repo_root/scripts/lib/app-build.sh" || return 1
    lock_app_build || return 1
  fi
  npm run test:e2e
}

if [[ "$e2e" == true ]]; then
  step "browser OAuth" browser_tests
fi


if ((${#failed[@]} > 0)); then
  printf '\n\033[31m%d lane(s) failed:\033[0m %s\n' "${#failed[@]}" "${failed[*]}"
  exit 1
fi

printf '\n\033[32mAll selected lanes passed.\033[0m\n'
