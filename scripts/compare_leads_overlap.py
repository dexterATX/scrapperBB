#!/usr/bin/env python3
"""Compare two leads-*.json exports (Node vs Rust). Informational only — not a v1 pass/fail gate."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path


def listing_ids(path: Path) -> set[str]:
    data = json.loads(path.read_text(encoding="utf-8"))
    listings = data.get("listings")
    if not isinstance(listings, list):
        raise SystemExit(f"{path}: missing listings array")
    ids: set[str] = set()
    for row in listings:
        if isinstance(row, dict) and row.get("id"):
            ids.add(str(row["id"]))
    return ids


def main() -> int:
    p = argparse.ArgumentParser(description="Jaccard overlap between two leads JSON files")
    p.add_argument("node_leads", type=Path, help="Reference / Node export (first label)")
    p.add_argument("rust_leads", type=Path, help="scrapperv1 export (second label)")
    p.add_argument("--sample", type=int, default=20, help="Max ids to print per asymmetric set")
    args = p.parse_args()

    node = listing_ids(args.node_leads)
    rust = listing_ids(args.rust_leads)
    inter = node & rust
    union = node | rust
    jaccard = len(inter) / len(union) if union else 0.0
    node_only = sorted(node - rust)[: args.sample]
    rust_only = sorted(rust - node)[: args.sample]

    print(f"|ids_node|={len(node)} |ids_rust|={len(rust)}")
    print(f"|intersection|={len(inter)} |union|={len(union)} jaccard={jaccard:.4f}")
    print(f"node_only (sample {len(node_only)}): {node_only}")
    print(f"rust_only (sample {len(rust_only)}): {rust_only}")
    return 0


if __name__ == "__main__":
    sys.exit(main())