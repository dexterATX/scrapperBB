#!/usr/bin/env bash
# Create annotated git tags for scrapperv1 milestones (idempotent).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

tag() {
  local name="$1" sha="$2" msg="$3"
  if git rev-parse "$name" >/dev/null 2>&1; then
    echo "exists: $name"
  else
    git tag -a "$name" "$sha" -m "$msg"
    echo "tagged: $name -> $sha"
  fi
}

tag sv1-pr01     dbe56d6 "PR1: project skeleton & config parity"
tag sv1-pr01b    c28ecf9 "PR1b: CDP crate smoke test (Lightpanda connect)"
tag sv1-pr02     08a6315 "PR2: session cookies, SessionBundle"
tag sv1-pr03     e5a30d5 "PR3: bootstrap GraphQL capture, --bootstrap-only"
tag sv1-pr04     9b13397 "PR4: bootstrap artifact I/O (complete)"
tag sv1-pr05-07  14ff626 "PR5-7: HTTP harvest, GraphQL replay, cursor chain"
tag sv1-pr08     24d0dec "PR8: pipeline overlap, adaptive RPS"
tag sv1-pr09     56496e7 "PR9: atomic leads export, checkpoints, signals"
tag sv1-pr10     d02f986 "PR10: full scrape orchestration, CLI parity"
tag sv1-pr11     71d60df "PR11: ops runbook, overlap compare, benchmarks"
tag sv1-web      acf3567 "Post-PR11: scrape-web operator UI"
tag sv1-current  acf3567 "Current main (CLI + web UI)"
tag sv1-v0.1.0   acf3567 "Cargo 0.1.0 release point"

echo ""
echo "Tags:"
git tag -l 'sv1-*' | sort
