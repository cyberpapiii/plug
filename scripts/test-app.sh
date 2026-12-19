#!/usr/bin/env bash
# Build Plug.app and run its app and PlugIPC suites in one Xcode test action.
#
# One implementation, two callers: the CI `Test (Plug.app)` job and the local
# `scripts/dev.sh` gate. This exists because the correct invocation used to live
# only in ci.yml, and a plain `xcodebuild test` run by hand fails five fixture
# tests with an unhelpful `NSCocoaErrorDomain Code=259`. The unit suite compares
# the host bundle version against the embedded daemon, so the build has to carry
# the workspace version the way a release build does. Nobody should have to know
# that to run the tests.
#
# Usage:
#   scripts/test-app.sh              signed local build, every test
#   scripts/test-app.sh --unsigned   no code signing, signed fixtures skipped
#
# --unsigned is what CI passes. `UnifiedReconciliationFixtureTests` needs a
# Developer ID host bundle and an embedded SMAppService, which an ephemeral
# runner cannot provide, so signing and those fixtures are one condition rather
# than two flags that can be set inconsistently.
#
# The build number defaults to 1 and comes from PLUG_APP_BUILD_NUMBER when set;
# CI passes the run number so its bundles are ordered.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

unsigned=false
while [[ $# -gt 0 ]]; do
  case "$1" in
    --unsigned) unsigned=true ;;
    -h | --help)
      sed -n '2,22p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
  shift
done

if ! command -v xcodegen >/dev/null 2>&1; then
  echo "xcodegen is not installed. brew install xcodegen" >&2
  exit 1
fi

# shellcheck source=scripts/lib/app-build.sh
source "$repo_root/scripts/lib/app-build.sh"
lock_app_build
prepare_app_build dev
build_number="${PLUG_APP_BUILD_NUMBER:-1}"

test_settings=(MARKETING_VERSION="$version" CURRENT_PROJECT_VERSION="$build_number" PLUG_RELEASE_BINARY="$daemon")
skip=()
if [[ "$unsigned" == true ]]; then
  test_settings+=(CODE_SIGNING_ALLOWED=NO)
  skip=(-skip-testing:PlugAppTests/UnifiedReconciliationFixtureTests)
fi

log="$(mktemp -t plug-app-test)"
trap 'rm -f "$log"' EXIT

run_xcodebuild() {
  local label="$1"
  shift
  if ! xcodebuild "$@" >"$log" 2>&1; then
    echo "$label failed:" >&2
    # A crash or a hang fails the run without an `error:` line, so those are
    # matched too; otherwise CI shows a failure with no reason.
    grep -E 'error:|failed \(|\*\* .* FAILED \*\*|[Cc]rashed|Restarting after|encountered an error|Fatal error|recorded an issue' "$log" | head -40 >&2 || true
    # A compiler crash prints a stack dump and no `error:` line.
    grep -E -A25 'Stack dump|Please submit a bug report|error: |fatal error|Segmentation|Abort trap|unable to|cannot ' "$log" | cut -c1-600 | head -80 >&2 || true
    # Some failures match none of those, so the end of the log is shown too.
    grep -vE '^[[:space:]]*$|^Test Case .* (started|passed)' "$log" | tail -40 >&2 || true
    echo "full log: $log" >&2
    trap - EXIT
    exit 1
  fi
}

# The build goes under the hidden `.build`, not Xcode's own folder, so Spotlight
# does not offer the test host as a second Plug.app.
# `${skip[@]+...}` because macOS still ships bash 3.2, where expanding an empty
# array under `set -u` is an error rather than nothing.
run_xcodebuild "test" test \
  -project PlugApp/PlugApp.xcodeproj \
  -scheme PlugApp \
  -destination 'platform=macOS' \
  -derivedDataPath PlugApp/.build/tests \
  ${skip[@]+"${skip[@]}"} \
  "${test_settings[@]}"

# Xcode can succeed when a target disappears from the shared scheme.
for suite in PlugAppTests PlugIPCTests; do
  if ! summary=$(grep -F -A1 "Test Suite '$suite.xctest' passed" "$log" |
    grep -E 'Executed [1-9][0-9]* tests?'); then
    echo "Missing $suite results. Check the PlugApp scheme. Full log: $log" >&2
    trap - EXIT
    exit 1
  fi
  echo "$suite: $summary"
done
