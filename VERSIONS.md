# scrapperv1 — version labels

Canonical repo: `~/work/fb-automation/scrapperv1`  
Predecessor (Node): `~/work/fb-automation/scraper-experiments/fb-lightpanda-scraper122`

---

## Current release

| Label | Git tag | Commit | What you get |
|-------|---------|--------|--------------|
| **sv1-current** | `sv1-current` | `acf3567` | Full CLI + `scrape-web` UI on `:8787` (PR11 + web) |
| **sv1-pr11** | `sv1-pr11` | `71d60df` | CLI-only; ops runbook, overlap compare, benchmarks |
| **sv1-v0.1.0** | `sv1-v0.1.0` | `acf3567` | Same as current (Cargo `0.1.0`) |

```bash
git checkout sv1-pr11          # CLI without web UI
git checkout sv1-current       # latest (main)
```

---

## Official milestones (PR1 → PR11)

Design spec: [DESIGN.md](./DESIGN.md) § PR breakdown.

| Label | Git tag | Commit | Binaries | Capability |
|-------|---------|--------|----------|------------|
| **sv1-pr01** | `sv1-pr01` | `dbe56d6` | — | Project skeleton, config/env parity |
| **sv1-pr01b** | `sv1-pr01b` | `c28ecf9` | — | CDP smoke test (Lightpanda WSS connect) |
| **sv1-pr02** | `sv1-pr02` | `08a6315` | — | Session cookies, `SessionBundle`, CDP UA |
| **sv1-pr03** | `sv1-pr03` | `e5a30d5` | `scrape` | Bootstrap GraphQL capture, `--bootstrap-only`, fixtures |
| **sv1-pr04** | `sv1-pr04` | `9b13397` | `scrape` | Bootstrap artifact I/O, `--bootstrap`, validation |
| **sv1-pr05-07** | `sv1-pr05-07` | `14ff626` | `scrape` | HTTP harvest, GraphQL replay, cursor chain, parser (PR5–7 bundled) |
| **sv1-pr08** | `sv1-pr08` | `24d0dec` | `scrape` | Pipeline overlap, higher default RPS (adaptive throttle) |
| **sv1-pr09** | `sv1-pr09` | `56496e7` | `scrape` | Atomic `leads-*` export, checkpoints, signal flush |
| **sv1-pr10** | `sv1-pr10` | `d02f986` | `scrape` | Full bootstrap → harvest orchestration, CLI parity |
| **sv1-pr11** | `sv1-pr11` | `71d60df` | `scrape` | Ops runbook, Node overlap script, benchmark notes |
| **sv1-web** | `sv1-web` | `acf3567` | `scrape`, `scrape-web` | Local operator dashboard |

> PR5, PR6, PR7 share one merge commit (`14ff626`). PR8 landed in `24d0dec` after Comet page-2 fix (`9167275`).

---

## Legacy folder labels (deleted copies)

These were duplicate working trees on Desktop, removed 2026-06-14. Labels preserved for git history / notes.

### Named copies

| Old folder | Version label | Nearest milestone | Notes |
|------------|---------------|-------------------|-------|
| `Desktop/scrapperv11` | **sv1-legacy-stub-a** | sv1-pr03 (partial) | Bootstrap-only stub, early |
| `Desktop/scrapperv1122` | **sv1-legacy-stub-b** | sv1-pr03 (partial) | reqwest-only experiment |
| `Desktop/scrapperv13` | **sv1-legacy-prod** | sv1-pr10 | Code-identical to canonical `scrapperv1` |
| `Desktop/scrapperv1` | → **canonical** | sv1-current | Moved to `~/work/fb-automation/scrapperv1` |

### `DONT OPEN*` copies (all were `scrapperv1` Cargo package)

| Old folder | Version label | Nearest milestone | Distinguishing features |
|------------|---------------|-------------------|-------------------------|
| `DONT OPEN` | **sv1-legacy-stub-a** | sv1-pr03 | Earliest bootstrap-only copy |
| `DONT OPENdd` | **sv1-legacy-http-exp** | sv1-pr04 | HTTP-only experiment, no axum/clap |
| `DONT OPENdg` | **sv1-legacy-mid-a** | sv1-pr04 | axum + reqwest, mid-build |
| `DONT OPENdgffff` | **sv1-legacy-mid-b** | sv1-pr04 | Variant of mid-a |
| `DONTgg` | **sv1-legacy-ui-bin** | sv1-pr10 | Working copy with `ui` binary |
| `DONT OPENd` | **sv1-legacy-mid-c** | sv1-pr04 | Bootstrap + HTTP, debug toolkit, `runs/` |
| `DONT OPENd23` | **sv1-legacy-mid-c** | sv1-pr04 | Duplicate of mid-c |
| `DONT OPENdh` | **sv1-legacy-mid-c** | sv1-pr04 | Duplicate of mid-c |
| `DONT OPENdEEE` | **sv1-legacy-mid-c** | sv1-pr04 | Duplicate of mid-c |
| `DONT OPENdmmmmmmmmmmmm` | **sv1-legacy-mid-c** | sv1-pr04 | Duplicate + extra run data |
| `DONT OPENd copyc` | **sv1-legacy-working-a** | sv1-pr10 | Produced real `leads-*.csv/json` |
| `DONT OPENd copycworking` | **sv1-legacy-working-a** | sv1-pr10 | Identical to copyc |
| `DONT OPENd copycworking22` | **sv1-legacy-accounts** | sv1-pr10 | + `accounts/`, cookie debug files |
| `DONT OPENd copy` | **sv1-legacy-ops** | sv1-pr11 | **Most ops-heavy:** `deploy/`, `accounts/`, `analysis/`, SQLite |
| `DONT OPENd copycworkingw33333333` | **sv1-legacy-debug** | sv1-pr11 | **Most features:** `debug` + `ui` bins, benches, simd-json |
| `DONT OPENd copycworkingw3333333333333333` | **sv1-legacy-debug** | sv1-pr11 | Identical twin of debug fork |

### Recovery

Deleted copies are not on disk. To recover a labeled version:

1. **Official milestones** — `git checkout <tag>` (see table above).
2. **Ops fork features** (`sv1-legacy-ops`) — not in git; would need backup tarball (`scrapperv1-backup-2026-06-04T21-38-54Z.tar.gz` in this directory).
3. **Debug fork** (`sv1-legacy-debug`) — unique binaries may exist only in dedup log; check backup tarball.

---

## Node predecessor lineage

| Folder (now under `scraper-experiments/`) | Label | Role |
|-------------------------------------------|-------|------|
| `fb-marketplace-finder` | **node-finder** | Python ScrapeCreators price-bucket UI (also `fb-price-finder/`) |
| `fb-lightpanda-scraper` | **node-v0** | Original Node scroll scraper |
| `fb-lightpanda-scraper12` | **node-v1** | Iteration |
| `fb-lightpanda-scraper122` | **node-v2-ref** | Reference implementation cited in DESIGN.md |
| `fb-lightpanda-scraper1222` | **node-v2-alt** | Minor variant |

Rust `scrapperv1` replaces the Node DOM-scroll path with Lightpanda bootstrap + GraphQL HTTP harvest.

---

## Quick reference

```
sv1-pr01 … sv1-pr04   → bootstrap phase only
sv1-pr05-07 … sv1-pr09 → harvest + export
sv1-pr10 … sv1-pr11   → production CLI
sv1-web / sv1-current → + operator web UI

sv1-legacy-stub-*     → early experiments (deleted)
sv1-legacy-mid-*      → PR4-era copies (deleted)
sv1-legacy-working-*  → first successful exports (deleted)
sv1-legacy-ops        → deploy/SQLite fork (deleted; see backup tar)
sv1-legacy-debug      → debug/ui/bench fork (deleted)
```
