# shellcheck shell=bash
# The version Plug ships: the workspace version, as Cargo reports it.
#
# Call it from inside the checkout.
workspace_version() {
  cargo metadata --no-deps --format-version 1 |
    python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "plug-mcp"))'
}
