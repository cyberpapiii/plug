# shellcheck shell=bash
# shellcheck source=scripts/lib/version.sh
source "$(dirname "${BASH_SOURCE[0]}")/version.sh"

# Both app scripts regenerate the same project. Hold the lock through Xcode
# and signing so two agent sessions cannot race on build.db or the bundle.
lock_app_build() {
  mkdir -p PlugApp/.build
  exec 9>PlugApp/.build/app.lock
  python3 - <<'PY'
import fcntl
try:
    fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    print("Waiting for another Plug.app build in this checkout…", flush=True)
    fcntl.flock(9, fcntl.LOCK_EX)
PY
}

# Build the daemon that goes into the app, and generate the Xcode project.
# Sets `version` and `daemon`, which the caller passes to xcodebuild.
#
# Xcode changes SDKROOT and compiler variables. Building here keeps Cargo's
# dependency fingerprints compatible with terminal builds and tests.
prepare_app_build() {
  local profile="$1" directory="$1" target
  [[ "$profile" != dev ]] || directory=debug
  version="$(workspace_version)"
  target="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
  daemon="$target/$directory/plug"
  echo "Building Plug $version ($profile)"
  cargo build --locked --profile "$profile" -p plug-mcp
  [[ -x "$daemon" ]] || { echo "Missing executable: $daemon" >&2; return 1; }
  xcodegen generate --spec PlugApp/project.yml --quiet
}
