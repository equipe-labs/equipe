#!/usr/bin/env bash
# The quick-edit lane's graded scenarios on real model calls (crates/core/src/quick_edit/scenarios.rs).
#
# Run it on a hosted team's machine: the model is reached through equipe's gateway with the team's own
# key (~/.equipe-ai.env), so every call is billed to that team and kept in the ledger like any other.
# Use an internal team, never a customer's.
#
#   scripts/quick-edit-eval.sh [runs] [budget-usd] [effort ...]
#
# Each effort level (default: medium) runs all five scenarios `runs` times (default 3) on fresh copies
# of the studio site; the runs stop once they cost `budget-usd` (default 6) for that level. Reports go
# to ~/quick-edit-eval/<time>-<effort>/ (report.md, runs.jsonl).
set -euo pipefail
export PATH="$HOME/.local/bin:$PATH"
runs="${1:-3}"
budget="${2:-6}"
shift $(( $# > 2 ? 2 : $# )) || true
efforts=("$@")
[ ${#efforts[@]} -gt 0 ] || efforts=(medium)
stamp="$(date +%Y%m%d-%H%M%S)"
for effort in "${efforts[@]}"; do
  out="$HOME/quick-edit-eval/$stamp-$effort"
  echo "== effort $effort -> $out"
  EQUIPE_QUICK_EDIT_EFFORT="$effort" equipe quick-edit eval --runs "$runs" --budget "$budget" --out "$out"
done
