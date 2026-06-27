# scrapperv1

Hybrid **Lightpanda + GraphQL** Facebook Marketplace scraper (Rust). See [DESIGN.md](DESIGN.md) for architecture and locked decisions. Version labels: [VERSIONS.md](VERSIONS.md).

## Quick start

```bash
cp .env.example .env
# Set LIGHTPANDA_WS or TOKEN_PATH, COOKIES_PATH=cookies.json

cargo build --release

# Full run: CDP bootstrap → HTTP harvest → leads-*.json/.csv
./target/release/scrape "https://www.facebook.com/marketplace/largo/search?query=dewalt"

# Mode B (query + location slug)
./target/release/scrape dewalt largo

# Cap GraphQL pages (positional or flag; not listing hard cap)
./target/release/scrape --max-pages 50 "https://www.facebook.com/marketplace/largo/search?query=dewalt"

# Split phases
./target/release/scrape --bootstrap-only "https://www.facebook.com/marketplace/largo/search?query=dewalt"
./target/release/scrape --http-only bootstrap-largo-dewalt-....json
```

Outputs land in `OUTPUT_DIR` (default `.`) as `leads-{location}-{query}-{timestamp}.json` and `.csv`.

## Web UI

Local operator dashboard (binds **127.0.0.1** only):

```bash
cargo build --release
./target/release/scrape-web
# Open http://127.0.0.1:8787
```

- **Run** — full scrape, bootstrap-only, or HTTP harvest (streams logs)
- **Jobs** — recent runs and exit codes
- **Artifacts** — download `leads-*` / `bootstrap-*` from `OUTPUT_DIR`

Set `SCRAPE_UI_PORT` (default `8787`) or `SCRAPE_BIN` if `scrape` is not beside `scrape-web` in `target/release/`.

## CDP client (PR1b)

Bootstrap uses **[chromiumoxide](https://crates.io/crates/chromiumoxide)** (v0.9) for Chrome DevTools Protocol over WebSocket (`wss://` via `async-tungstenite` + `rustls`). It connects to the Lightpanda endpoint from `LIGHTPANDA_WS` or `TOKEN_PATH` (same as reference `config.js` / `lp.js`).

On Lightpanda, page creation uses `Target.createTarget` (via `Browser::execute`), not `Browser::new_page`, because the latter can hang waiting for init events that Lightpanda does not emit the same way as Chrome.

### CDP smoke test

```bash
cargo test --test cdp_smoke -- --ignored --nocapture
```

## CLI exit codes

Reference `scrape.js` only uses **0** (success) and **1** (usage). scrapperv1 adds bootstrap/harvest-specific codes:

| Code | Phase | Condition | Checkpoint flush? |
|------|-------|-----------|-------------------|
| **0** | any | Success | N/A / yes on full run |
| **1** | CLI | Usage / missing args | No |
| **2** | bootstrap | No Lightpanda WS / token | No |
| **3** | bootstrap / harvest | Login, checkpoint, session invalid | Yes if harvest started |
| **4** | bootstrap / harvest | Capture timeout; template ambiguity; harvest error budget | Yes if harvest started |
| **5** | harvest | 5xx budget exhausted (`SCRAPE_HTTP_5XX_BUDGET`) | Yes |

**Intentional divergence (KD13):** reference `scrape.js` warns and continues on login at bootstrap; scrapperv1 **fail-fast exit 3** before a useless harvest.

Harvest error precedence: auth → exit **3** (never counted); transient 5xx → `SCRAPE_HTTP_5XX_BUDGET` (default 5) → exit **5**; other failures → `SCRAPE_HTTP_ERROR_BUDGET` (default 10) → exit **4**.

## Config

Copy `.env.example` to `.env` or export variables.

| Variable | Default | Notes |
|----------|---------|-------|
| `TOKEN_PATH` | `.token` | Lightpanda token file |
| `LIGHTPANDA_WS` | from token | Full `wss://` URL overrides euwest default |
| `COOKIES_PATH` | `cookies.json` | Browser extension export |
| `COOKIES_PERSIST` | `1` | Write refreshed session cookies back to `COOKIES_PATH` (set `0` to disable) |
| `OUTPUT_DIR` | `.` | `leads-*` and `bootstrap-*` artifacts |
| `SCRAPE_HARD_CAP` | `2000` | Global **unique listing** cap (KD14) |
| `SCRAPE_MAX_PAGES` | unset | GraphQL page cap; CLI positional `N` / `--max-pages` overrides |
| `SCRAPE_CHECKPOINT_EVERY` | `8` | Rewrite `leads-*` every N pages |
| `SCRAPE_HTTP_CONCURRENCY` | `2` | Pipeline depth (single chain overlaps parse+fetch only) |
| `SCRAPE_HTTP_MAX_RPS` | `25` | Global request budget (shared across parallel chains) |
| `SCRAPE_PAGE_SIZE` | unset | Override GraphQL `count` per page (best-effort; FB may cap) |
| `SCRAPE_PRICE_BUCKETS` | unset | CSV of dollar edges → parallel price-bucket chains (empty = single chain) |
| `SCRAPE_PARALLEL_MAX` | `4` | Max concurrent harvest slice tasks |
| `SCRAPE_BOOTSTRAP_PARALLEL_MAX` | `1` | Max concurrent Lightpanda bootstraps (sequential avoids CDP timeouts) |
| `SCRAPE_PARALLEL_HTTP_MAX` | `1` | Max in-flight GraphQL POSTs globally (slices interleave, not overlap) |
| `SCRAPE_PARALLEL_STAGGER_MS` | `250` | Per-slice harvest start delay (ms) |
| `SCRAPE_CHECKPOINT_SECS` | `10` | Seconds between merged checkpoints in parallel mode |
| `SCRAPE_HTTP_ERROR_BUDGET` | `10` | Non-auth harvest failures → exit 4 |
| `SCRAPE_HTTP_5XX_BUDGET` | `5` | Harvest 5xx streak → exit 5 |
| `SCRAPE_USE_SEARCH_TEMPLATE` | `0` | Mode B: use `FB_MARKETPLACE_SEARCH_TEMPLATE` |
| `SCRAPE_NUM_BROWSERS` | — | **Ignored** (warn once) |
| `SCRAPE_POLL_MS` | — | **Ignored** for HTTP harvest (warn once) |

Signals **SIGINT**, **SIGTERM**, and **SIGHUP** stop harvest cooperatively and flush the latest `leads-*` checkpoint.

## Faster harvest (parallel price buckets)

A single harvest is a **cursor chain**: page N+1's request needs the `end_cursor` from page N, so pages cannot be fetched in parallel and `SCRAPE_HTTP_CONCURRENCY` only overlaps parsing with the next fetch (effective depth 2). Throughput is roughly `listings_per_page / per_page_latency`.

To go faster, set `SCRAPE_PRICE_BUCKETS` to split one search into disjoint price slices that run as **concurrent cursor chains** and merge into a single deduped `leads-*` export:

```bash
SCRAPE_PRICE_BUCKETS=0,100,300,600 SCRAPE_HTTP_MAX_RPS=40 \
  ./target/release/scrape "https://www.facebook.com/marketplace/largo/search?query=dewalt"
```

- Edges `0,100,300,600` produce 4 chains: `$0-100`, `$100-300`, `$300-600`, `$600+`. Each is bootstrapped separately (the browser captures correct `minPrice`/`maxPrice` filter variables), then all harvest at once.
- The union of buckets reconstitutes the full result set; the shared global dedup removes any boundary overlaps, so you get the same listings, collected ~Nx faster.
- `SCRAPE_HTTP_MAX_RPS` is a **global** budget shared by all chains, so raise it in parallel mode or the chains throttle each other. `SCRAPE_PAGE_SIZE` can also reduce round-trips (best-effort).
- Progress logs report `pages/s` and `~ms/page` per slice, and the final line reports total `listings/s`, so you can see whether latency or the RPS budget is the bottleneck. Merged checkpoints flush every `SCRAPE_CHECKPOINT_SECS`.

### Harvest fingerprint (latency)

Harvest defaults to **`curl/8.5.0`** (not the browser `UA`). Chrome UA on bare reqwest POSTs gets Facebook `__ar` error 1357054 on page 2+; curl replay works. Override with `HARVEST_UA` if FB changes behavior. Use `SCRAPE_DEBUG_HTTP=1` to log the effective outgoing UA once.

WARNING: parallel mode opens K Lightpanda bootstrap sessions (one per bucket). Keep `SCRAPE_BOOTSTRAP_PARALLEL_MAX=1` so bootstraps run sequentially and cookies refresh between slices. Harvest uses `SCRAPE_PARALLEL_HTTP_MAX=1` by default so slices **interleave** GraphQL POSTs instead of firing four concurrent requests on one account (which caused page-2 build failures). Raise `SCRAPE_PARALLEL_HTTP_MAX` only after a clean run with `SCRAPE_DEBUG_HTTP=1`. Restart `scrape-web` after editing `.env` so UI jobs pick up the current file.

**Validate partitioning:** the first parallel run should show the buckets returning *different* counts that sum to roughly the single-chain total. If every bucket returns the full set, Facebook is ignoring `minPrice`/`maxPrice` and you are doing K redundant runs - remove `SCRAPE_PRICE_BUCKETS`.

**Partial export on failure:** parallel mode writes merged `leads-*` checkpoints every `SCRAPE_CHECKPOINT_SECS` and again at shutdown. If one slice hits an auth/error budget and the process exits non-zero, the latest checkpoint on disk still contains listings harvested from the other slices up to that point (best-effort; re-run or inspect `leads-*` before discarding).

## Session & cookies

Facebook rotates session cookies (notably `xs`) during a run, so a `cookies.json` export goes stale within roughly 30 minutes. Earlier the scraper only read `cookies.json` at startup and never wrote refreshed values back, so the next run could start with a logged-out session.

With `COOKIES_PERSIST=1` (the default), the scraper writes the live cookie jar back to `COOKIES_PATH`:

- **After bootstrap:** the jar captured from the browser session (often fresher than your export) is saved immediately.
- **During harvest:** refreshed cookies are persisted at each `leads-*` checkpoint and once more at the end (including on graceful shutdown).

Writes are atomic (temp file + rename) and owner-only (`0o600` on Unix), and only existing cookie values are refreshed — per-cookie metadata such as expiry and flags is preserved. As a safety guard, a logged-out jar (one missing a non-empty `c_user`/`xs`) is never written over a working `cookies.json`.

Operational guidance:

- **Avoid running the scraper and a logged-in Facebook browser tab on the same account at the same time.** Concurrent sessions from different IPs/fingerprints are the most common cause of a real logout.
- For `--http-only` replays, the bootstrap artifact freezes the session at capture time. If it is more than ~25 minutes old, re-export cookies and run a fresh bootstrap. The web UI status panel surfaces a warning when `cookies.json` or the newest bootstrap artifact is stale.

## Operations (PR11)

### Debug bootstrap

```bash
./target/release/scrape --bootstrap-only "https://www.facebook.com/marketplace/largo/search?query=dewalt"
# Inspect: bootstrap-*.json, response_page1.json (sibling)
./target/release/scrape --bootstrap ./bootstrap-largo-dewalt-....json
```

Use a **location** search URL (`/marketplace/<slug>/search?query=...`), not `/marketplace/category/search/`. Tiny DevTools `graphql/` responses (sub‑kB) are usually not the marketplace pagination POST bootstrap needs.

### Debug harvest

```bash
RUST_LOG=debug ./target/release/scrape --http-only ./bootstrap-....json
python3 scripts/replay_proof_page2.py ./bootstrap-....json
```

### Rate limits (429 storms)

```bash
SCRAPE_HTTP_MAX_RPS=5 SCRAPE_HTTP_CONCURRENCY=1 \
  ./target/release/scrape --http-only ./bootstrap-....json
```

### Partial runs

Latest `leads-*` in `OUTPUT_DIR` is rewritten on **SIGINT**, **SIGTERM**, and **SIGHUP**. There is **no `--resume` in v1** — refresh cookies, re-bootstrap, or re-run `--http-only` with a new artifact.

### Compare Node vs Rust (informational)

Same search URL and filters on both stacks (include `SCRAPE_USE_SEARCH_TEMPLATE=1` if the Node run used the template).

```bash
# After node scrape.js and scrapperv1 produce leads-*.json:
python3 scripts/compare_leads_overlap.py ./leads-node-gold-....json ./leads-....json

# Or in Rust tests / tooling:
# scrapperv1::ops::compare_leads_files(node_path, rust_path, 20)
```

Report `|ids_node|`, `|ids_rust|`, `|∩|`, `|∪|`, **Jaccard** = `|∩|/|∪|`, plus samples of `node_only` / `rust_only`. Large asymmetric gaps are for investigation (DOM vs GraphQL page size, caps, template mismatch) — **not** an automatic v1.0 failure.

### v1.0 benchmark profile (hard gates)

| Setting | Value |
|---------|--------|
| URL | `https://www.facebook.com/marketplace/103095296397919/search?daysSinceListed=1&deliveryMethod=local_pick_up&query=gold&exact=false` |
| Env | Defaults; `SCRAPE_MIN_RUN_MS=0`; run until cursor end or `SCRAPE_HARD_CAP` |
| Throughput | `sustained_listings_per_sec` ≥ **30** over harvest phase (listings ÷ harvest seconds) |
| Overlap vs Node | Optional; informational only |

```bash
SCRAPE_USE_SEARCH_TEMPLATE=1 \
  ./target/release/scrape "https://www.facebook.com/marketplace/103095296397919/search?query=gold"

# Ignored integration benchmark (long live run):
cargo test --test integration_benchmark -- --ignored --nocapture
```

Compute throughput from a harvest log: `listings / (wall_seconds)`. Example: 1200 listings in 204s ≈ **5.9/sec** (real run; below the v1 **30** gate on that profile unless optimized further).

### Legal

Automated high-volume Facebook access may violate Meta Terms of Service. Intended for **authorized research** on accounts you control. No checkpoint/captcha bypass (see DESIGN NG5).

## Tests

```bash
cargo test
cargo test --test integration_overlap
cargo test --test integration_full_scrape -- --ignored --nocapture   # live E2E
cargo test --test integration_benchmark -- --ignored --nocapture     # live v1 benchmark profile
```