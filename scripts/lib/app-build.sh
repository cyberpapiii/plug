# shellcheck shell=bash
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

# Xcode changes SDKROOT and compiler variables. Building here keeps Cargo's
# dependency fingerprints compatible with terminal builds and tests.
prepare_app_build() {
  local profile="$1" metadata directory
  metadata="$(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
data = json.load(sys.stdin)
print(next(p["version"] for p in data["packages"] if p["name"] == "plug-mcp"))
print(data["target_directory"])')"
  version="${metadata%%$'\n'*}"
  # GitHub restores dependencies built inside Xcode. Leave the override
  # empty there so the existing bundle phase can reuse that cache.
  if [[ "$profile" == dev && "${GITHUB_ACTIONS:-}" == true ]]; then
    daemon=""
  else
    directory="$profile"
    [[ "$profile" != dev ]] || directory=debug
    daemon="${metadata#*$'\n'}/$directory/plug"
    echo "Building Plug $version ($profile)"
    cargo build --locked --profile "$profile" -p plug-mcp
    [[ -x "$daemon" ]] || { echo "Missing executable: $daemon" >&2; return 1; }
  fi
  xcodegen generate --spec PlugApp/project.yml --quiet
}

# Sourced by the scripts that build. Cargo never deletes what it built for
# older versions of the source, so the target directory only grows: it reached 159 GB.
# When it passes the limit this clears it, and the build that follows takes
# a few minutes longer once.

trim_build_cache() {
  local limit_gb=40 used_kb dir="${CARGO_TARGET_DIR:-target}"
  [[ -d "$dir" ]] || return 0
  used_kb="$(du -sk "$dir" 2>/dev/null | cut -f1)"
  if ((${used_kb:-0} > limit_gb * 1024 * 1024)); then
    echo "build cache: $dir is over ${limit_gb} GB, clearing it"
    cargo clean --quiet
  fi
}
