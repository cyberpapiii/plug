#!/usr/bin/env bash
# A squash changes the commit ID. Reuse CI only for the same parent and
# complete tracked tree. Any miss or API error leaves normal CI in charge.
set -euo pipefail

base="$1"
head="$2"
[[ "$(git show -s --format=%P "$head")" == "$base" ]]
# PR caches are scoped to their refs. Seed shared dependencies on main.
git diff --quiet "$base" "$head" -- Cargo.lock package-lock.json 'rust-toolchain*' .cargo
tree="$(git rev-parse "$head^{tree}")"
repo="repos/$GITHUB_REPOSITORY"

# A PR run's head_commit describes the branch tip, not the merge checkout.
# Use it only to shortlist a recent run from this repo, never as proof.
candidate="$(gh api "$repo/actions/workflows/ci.yml/runs?event=pull_request&per_page=30" |
  jq -er --arg tree "$tree" '
    first(.workflow_runs[] | select(.head_repository.id == .repository.id
      and .head_commit.tree_id == $tree)) |
    select(.conclusion == "success" and (.created_at | fromdateiso8601) > now - 86400) |
    [.id, .head_sha] | @tsv')"
read -r run tip <<< "$candidate"
[[ "$run" =~ ^[0-9]+$ && "$tip" =~ ^[0-9a-f]{40}$ ]]

# Read the SHA GitHub supplied to checkout from the successful classifier.
merge="$(gh api "$repo/actions/runs/$run/jobs" | jq -er '
  .jobs | map(select(.conclusion == "success")) |
  select(any(.name == "CI complete")) |
  .[] | select(.name == "Classify changes") | .steps[] |
  select(.conclusion == "success") |
  .name | capture("^Classify checkout (?<sha>[0-9a-f]{40})$").sha')"
[[ "$merge" =~ ^[0-9a-f]{40}$ ]]
gh api "$repo/git/commits/$merge" | jq -e --arg base "$base" --arg tree "$tree" --arg tip "$tip" '
  [.parents[].sha] == [$base, $tip] and .tree.sha == $tree' >/dev/null

echo "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$run"
