#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STORES="$ROOT_DIR/PlugApp/PlugApp/Stores"

for forbidden in \
  'DaemonServiceManager.shared' \
  'restartDaemon' \
  'launchctl' \
  'Process('
do
  if grep -Fn "$forbidden" "$STORES"/*.swift; then
    echo "error: a store bypasses the installation coordinator with '$forbidden'" >&2
    exit 1
  fi
done

echo "App architecture check passed"
