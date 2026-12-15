#!/usr/bin/env bash
# Runs the full checks of this branch on Luxor's CI runners instead of this machine, waits, and prints the failing
# step's log tail. For agents on a shared, memory-tight machine: one command instead of a local full suite.
#
#   scripts/ci-remote.sh                 push this branch, run every workflow below, wait, report
#   scripts/ci-remote.sh ci              GitHub's own CI instead (any workflow file name without .yml)
#   DESKTOP=1 scripts/ci-remote.sh       also the desktop app's tests on a Luxor Mac (ci-luxor.yml input desktop)
#   NO_PUSH=1 scripts/ci-remote.sh       the branch is already pushed
#
# It tests what is pushed, not the working tree: commit first (it warns about uncommitted files). It never force-pushes.
# Exit 0 when every run passed, 1 when one failed or was cancelled, 2 on a setup problem.
# A workflow can be started by hand only once its file is on the default branch (GitHub's rule); before that, open a
# pull request and the same workflows run on it.
set -euo pipefail

DEFAULT_WORKFLOWS=(ci-luxor)
POLL_SECONDS=${POLL_SECONDS:-30}
LOG_LINES=${LOG_LINES:-80}

cd "$(git rev-parse --show-toplevel)"
branch=$(git rev-parse --abbrev-ref HEAD)
if [ "$branch" = HEAD ] || [ "$branch" = main ]; then
  echo "ci-remote: check out a branch other than main first" >&2; exit 2
fi
repo=$(gh repo view --json nameWithOwner --jq .nameWithOwner)
workflows=("$@"); [ ${#workflows[@]} -eq 0 ] && workflows=("${DEFAULT_WORKFLOWS[@]}")

if [ -n "$(git status --porcelain)" ]; then
  echo "ci-remote: warning: uncommitted or untracked files are not tested (only pushed commits are)"
fi
if [ -z "${NO_PUSH:-}" ]; then
  git push --quiet -u origin "HEAD:refs/heads/$branch"
fi
sha=$(git rev-parse HEAD)
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)

ids=()
for wf in "${workflows[@]}"; do
  args=(--ref "$branch")
  if [ -n "${SUITES:-}" ] && grep -q 'suites:' ".github/workflows/$wf.yml" 2>/dev/null; then args+=(-f "suites=$SUITES"); fi
  if [ -n "${DESKTOP:-}" ] && grep -q 'desktop:' ".github/workflows/$wf.yml" 2>/dev/null; then args+=(-f "desktop=true"); fi
  if ! gh workflow run "$wf.yml" -R "$repo" "${args[@]}" >/dev/null; then
    echo "ci-remote: could not start $wf (is .github/workflows/$wf.yml on the default branch yet?)" >&2; exit 2
  fi
  id=""
  for _ in $(seq 1 20); do
    id=$(gh run list -R "$repo" --workflow "$wf.yml" --branch "$branch" --event workflow_dispatch -L 5 \
      --json databaseId,headSha,createdAt --jq "[.[] | select(.headSha == \"$sha\" and .createdAt >= \"$started\")][0].databaseId // empty")
    [ -n "$id" ] && break
    sleep 3
  done
  if [ -z "$id" ]; then echo "ci-remote: $wf started but its run was not found" >&2; exit 2; fi
  echo "ci-remote: $wf -> https://github.com/$repo/actions/runs/$id"
  ids+=("$id")
done

# Waits quietly (one line per finished run), so an agent's context does not fill with progress output.
fail=0
for i in "${!ids[@]}"; do
  id=${ids[$i]}; wf=${workflows[$i]}
  while :; do
    status=$(gh run view "$id" -R "$repo" --json status --jq .status 2>/dev/null || echo unknown)
    [ "$status" = completed ] && break
    sleep "$POLL_SECONDS"
  done
  conclusion=$(gh run view "$id" -R "$repo" --json conclusion --jq .conclusion)
  # Minutes and cost per job: Luxor bills $0.002 per vCPU-minute on Linux (the vCPU count is in the label, e.g. -8c-).
  gh api "repos/$repo/actions/runs/$id/jobs?per_page=100" --jq '.jobs[] | select(.started_at != null and .completed_at != null) |
    [.name, .conclusion, ((.completed_at | fromdate) - (.started_at | fromdate)), (.labels | join(","))] | @tsv' |
  while IFS=$'\t' read -r name concl secs labels; do
    vcpu=$(printf '%s' "$labels" | sed -nE 's/.*-([0-9]+)c-[0-9]+g.*/\1/p'); vcpu=${vcpu:-0}
    per_min=$(awk -v v="$vcpu" 'BEGIN { print v * 0.002 }')
    case "$labels" in *macos*-half*) per_min=0.08 ;; *macos*-full*) per_min=0.16 ;; esac
    awk -v n="$name" -v c="$concl" -v s="$secs" -v p="$per_min" -v l="$labels" 'BEGIN { printf "  %-30s %-10s %5.1f min  %-34s $%.3f\n", n, c, s/60, l, s/60*p }'
  done
  echo "ci-remote: $wf $conclusion (https://github.com/$repo/actions/runs/$id)"
  if [ "$conclusion" != success ]; then
    fail=1
    for job in $(gh api "repos/$repo/actions/runs/$id/jobs?per_page=100" --jq '.jobs[] | select(.conclusion == "failure") | .id'); do
      echo "----- $wf, job $job: last $LOG_LINES lines of the failed step -----"
      gh run view -R "$repo" --job "$job" --log-failed 2>/dev/null | cut -f3- | tail -n "$LOG_LINES" || echo "(no log; open the run link)"
    done
  fi
done
exit $fail
