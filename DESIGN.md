# scrapperv1 — Hybrid Lightpanda + GraphQL Facebook Marketplace Scraper

| Field | Value |
|-------|-------|
| **Author** | TBD |
| **Date** | 2026-06-03 |
| **Status** | Draft (review revision 10) |
| **Workspace** | `/home/blessed/Desktop/scrapperv1` (greenfield) |
| **Reference** | `/home/blessed/Desktop/fast/fb-lightpanda-scraper122` |

---

## Overview

**scrapperv1** is a Rust CLI that scrapes Facebook Marketplace search results at high **sustained** throughput by splitting work into two phases:

1. **Bootstrap (Lightpanda + CDP, 5–30s):** One browser session navigates the search URL, intercepts the first Marketplace search GraphQL request, and extracts a replayable template (`doc_id`, `friendly_name`, `variables` skeleton), session anti-CSRF tokens (`fb_dtsg`, `lsd`), cookies, and the initial pagination cursor.
2. **Harvest (pure HTTP, minutes):** A `reqwest`-based **cursor chain** replays `POST https://www.facebook.com/api/graphql` with optional **pipeline depth 2–4** (prefetch next page while parsing current), `DashMap` deduplication, atomic checkpoints, and JSON/CSV export compatible with the Node reference output.

The reference Node scraper (`scrape.js`) achieves ~**900–1,300 unique listings per 5+ minute run** (e.g. 921 `diamond_ring`, **1260** `gold`) using **3 parallel browsers** and DOM scroll extraction (~**3–4 listings/sec sustained**). scrapperv1 v1.0 success criterion: **≥10× reference sustained rate** on a fixed test URL with default settings (~**30–40 listings/sec**). **50–200 listings/sec** is a **stretch goal** contingent on spike-validated page size and GraphQL latency (see Capacity Model).

---

## Background & Motivation

### Current state (reference: `fb-lightpanda-scraper122`)

| Component | Role | Key files |
|-----------|------|-----------|
| Config | Env + `.env` loader, paths, scrape tuning | `config.js` |
| Lightpanda session | WS connect, cookies, UA | `lp.js` |
| Scraper | DOM scroll + `page.evaluate(extractCards)` | `scrape.js` |
| Enrichment | ScrapeCreators per-item API (8 concurrent) | `enrich.js` |
| Viewer | HTTP UI spawning scrape/enrich | `viewer.js` |

**Reference scrape loop** (`scrape.js`):

- CLI modes: query+location **or** full Marketplace search URL (`scrape.js:11–45`).
- `NUM_BROWSERS` parallel sessions (`config.js:55`, `scrape.js:268–396`).
- Per-browser scroll until `MIN_RUN_MS` (default 5 min) then `SETTLE_MS` no-growth stop (`scrape.js:314–368`).
- Dedup via `Map` keyed by listing `id` (`scrape.js:167–186`).
- Checkpoint every `CHECKPOINT_EVERY` scrolls via `atomicWrite` tmp+rename (`scrape.js:197–231`, `363–367`).
- Output: `leads-{location}-{query}-{timestamp}.json` + `.csv` in **cwd** (`scrape.js:213`, `config.js:85–88`).

**Pain points motivating Rust hybrid:**

| Pain point | Reference behavior | scrapperv1 response |
|------------|-------------------|---------------------|
| Throughput ceiling | Browser scroll + DOM parse; 3 browsers ≈ 3–4 listings/sec | Sequential/pipelined GraphQL cursor chain (not 48× same-cursor POSTs) |
| Cost / complexity | 3× Lightpanda sessions × 5 min each | 1× Lightpanda session × ~15s bootstrap |
| Fragile DOM | `extractCards()` heuristics (`scrape.js:60–162`) | Structured GraphQL JSON parsing |
| Enrichment latency | `enrich.js` = 1 API credit × N listings | Defer; optional `creation_time` from GraphQL in **extended** tier |
| Operational model | `node scrape.js` local CLI | Same: `scrape` binary, cwd-relative outputs |

There is **no GraphQL code** in the reference repo; bootstrap capture is net-new. **PR1b + PR3 spike deliverables gate PR5+** (see Spike Deliverable).

---

## Goals & Non-Goals

### Goals

- **G1:** Local CLI binary with **documented parity** to `node scrape.js` (see CLI Parity Matrix); intentional divergences called out.
- **G2:** Two-phase pipeline: bootstrap → HTTP harvest (default full run).
- **G3:** **Sustained** listings/sec over full run; adaptive **request rate** + pipeline depth; backoff on HTTP 429.
- **G4:** Config/env parity with reference `config.js` plus HTTP-specific vars.
- **G5:** Output **base tier** compatible with scrape-only `leads-*.json` / `.csv`; **extended tier** for optional GraphQL fields (see Output Compatibility).
- **G6:** Graceful shutdown with checkpoint flush (**SIGINT**, **SIGTERM**, **SIGHUP**).
- **G7:** `creation_time` / `creation_ts` from GraphQL when available (extended tier; not from `enrich.js` in v1).
- **G8:** `--bootstrap-only`, `--http-only` (replay from saved bootstrap artifact).

### Non-Goals (v1)

- **NG1:** DOM scroll fallback if GraphQL capture fails (hard-fail).
- **NG2:** ScrapeCreators / `enrich.js` port.
- **NG3:** `viewer.js` HTTP UI.
- **NG4:** VPS-first deployment.
- **NG5:** Multi-account rotation, proxy pools, captcha solving.
- **NG6:** Real-time streaming sink; file export only.
- **NG7:** Node CDP bridge / Alt C IPC (project blocked on Rust CDP until spike passes; no silent two-runtime escape hatch).

---

## Key Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| KD1 | **Sustained throughput** as success metric (not peak burst) | FB rate-limits burst; `listings_added / elapsed` matches operator value |
| KD2 | **Hard-fail on bootstrap GraphQL capture** | DOM fallback hides template drift; spike must prove replay before PR5+ |
| KD3 | **Single Lightpanda session for bootstrap** | One cursor chain; reference’s 3 browsers are for DOM coverage only |
| KD4 | **Speed-first: no ScrapeCreators in v1** | Per-listing API cannot scale with harvest rate |
| KD5 | **Local CLI binary** | Matches `node scrape.js`; cwd-relative `./leads-*` outputs |
| KD6 | **`simd-json` with owned buffer copy** | Parse perf after copy; `serde_json` fallback for debug/tests (see Parsing) |
| KD7 | **`DashMap<String, Listing>` dedup** | Concurrent inserts safe only for **one cursor chain** + merge |
| KD8 | **Atomic checkpoint via tmp + rename** | `scrape.js:197–201` |
| KD9 | **Save bootstrap artifact to disk** | `--http-only` without re-burning Lightpanda |
| KD10 | **Cursor chain + pipeline depth 2–4** (not 48 parallel same-cursor) | FB pagination requires `end_cursor` from page *N* for page *N+1* |
| KD11 | **`SCRAPE_HTTP_CONCURRENCY` = pipeline depth** (default **2**, clamp **1–4**) | **Net-new** env (not in reference `config.js`); name suggests concurrency but means in-flight **distinct** cursor requests only |
| KD12 | **Mixed-case JSON export** (`camelCase` + explicit renames) | Reference uses `origPrice`/`scrapedAt` (camelCase) and `creation_time`/`creation_ts` (snake_case, from `enrich.js`) |
| KD13 | **Fail-fast exit 3 on login/checkpoint** (intentional divergence) | Reference warns and continues (`scrape.js:292–294`); Rust aborts before useless harvest |
| KD14 | **Global `SCRAPE_HARD_CAP`** (default **1000**, same env key) | **Global unique listing IDs**; reference `1000` is **per-browser scroll iterations** (`scrape.js:315`), not a listing cap—1260+ unique on `gold` comes from long `MIN_RUN_MS` + 3 browsers + global dedup `Map` |

---

## Spike Deliverable & Replay Contract (gates PR5+)

**Nothing in PR5+ merges until PR3 produces committed, redacted fixtures under `tests/fixtures/graphql/`:**

| Artifact | Requirement |
|----------|-------------|
| `request_post.txt` | Redacted `application/x-www-form-urlencoded` body from `Network.requestWillBeSent` |
| `response_page1.json` | Redacted first-page GraphQL JSON |
| `replay_proof.md` | Manual `curl` replay of page 2+ using captured `doc_id`, tokens, and `end_cursor` succeeds |
| `capture_meta.json` | `doc_id`, `friendly_name`, `cursor_json_path`, `spin_field_paths`, `listing_json_paths`, page size |
| `spin_regeneration.md` | Worked examples for `__req`/`__spin_*` on pages 2–3 (PR3) |

**Minimum viable replay field set (frozen at spike):**

| Field | Required at bootstrap | Per-page refresh |
|-------|----------------------|------------------|
| `doc_id` | ✓ captured | static |
| `variables` skeleton | ✓ captured | cursor/`after` only |
| `fb_dtsg`, `lsd` | ✓ captured | refresh if response signals rotation |
| Cookies (`c_user`, `xs`, …) | ✓ captured | jar from responses |
| `__req`, `__s`, `__hsi`, `__rev` | ✓ captured | **regenerate each request** (see Rotating Fields) |
| `__spin_r`, `__spin_t` | ✓ captured | **from previous response** or bootstrap body |
| `x-fb-friendly-name`, `x-fb-lsd` headers | ✓ captured | mirror POST |

**CDP crate evaluation:** **PR1b** (not PR3)—connect to Lightpanda WS, `Page.navigate` about:blank, exit 0. PR3 builds on chosen crate.

---

## Proposed Design

### High-level architecture

```mermaid
flowchart TB
  subgraph CLI["CLI (scrape binary)"]
    ARGS[Parse args / env]
    ORCH[Orchestrator]
  end

  subgraph Phase1["Phase 1: Bootstrap (~5-30s)"]
    LP[session::LightpandaConnector]
    CDP[bootstrap::cdp::Client]
    CAP[bootstrap::capture::GraphqlCapture]
    FIX[tests/fixtures/graphql spike only]
    ART[(bootstrap-loc-query-ts.json)]
  end

  subgraph Phase2["Phase 2: HTTP Harvest — cursor chain"]
    RATE[rate::AdaptiveLimiter]
    PAG[pipeline::CursorChain]
    PREFETCH[optional depth 2-4 prefetch]
    POOL[http::Client]
    PARSE[parse::GraphqlResponse]
    DEDUP[(DashMap dedup)]
    EXP[export::Writer]
    CKPT[checkpoint atomic write]
  end

  ARGS --> ORCH
  ORCH --> LP --> CDP --> CAP
  CAP -.->|PR3 spike once| FIX
  CAP --> ART
  ART -->|--http-only| PAG
  CAP -->|SessionBundle| PAG
  PAG --> RATE
  PAG --> PREFETCH --> POOL
  POOL --> PARSE --> DEDUP
  DEDUP --> CKPT --> EXP
```

### End-to-end sequence

```mermaid
sequenceDiagram
  participant U as Operator
  participant CLI as scrape CLI
  participant LP as Lightpanda WS
  participant FB as facebook.com
  participant HTTP as reqwest client

  U->>CLI: scrape "<search URL>"
  CLI->>LP: connect + cookies + UA
  CLI->>LP: CDP Network.enable
  CLI->>LP: Page.navigate(search URL)
  FB-->>LP: POST /api/graphql page 1
  LP-->>CLI: capture + parse end_cursor
  CLI->>CLI: write bootstrap artifact + fixtures
  loop cursor chain until done
    Note over CLI,HTTP: At most pipeline_depth in-flight; each uses unique cursor
    CLI->>HTTP: POST /api/graphql(cursor=N)
    HTTP->>FB: request
    FB-->>HTTP: page N + end_cursor for N+1
    HTTP->>CLI: parse, dedup, update spin tokens, maybe checkpoint
  end
  CLI->>U: ./leads-{loc}-{query}-{ts}.json/.csv
```

### Pagination Model (critical)

Facebook Marketplace search pagination is **cursor-based**: page *N+1* requires `page_info.end_cursor` (or equivalent) from page *N*. **48 parallel POSTs with the same or stale cursor duplicate data and trigger anti-abuse signals**—they do not multiply throughput.

**v1 model:**

| Mode | Description | Default |
|------|-------------|---------|
| **Single-flight chain** | One request in flight; cursor advances strictly in order | Supported |
| **Pipelined prefetch** | While parsing page *N*, issue request for cursor *N+1* (depth *D*) | **D = 2** (`SCRAPE_HTTP_CONCURRENCY`) |
| **Parallel same-cursor** | N workers hammer identical cursor | **Forbidden** |

**Coordinator (`pipeline::CursorChain`):**

- Maintains `next_cursor: Option<String>` (mutex or single-task ownership).
- At most `pipeline_depth` in-flight HTTP requests; each tagged with monotonic `page_seq`.
- Responses applied **in order**; out-of-order responses buffered until `page_seq` contiguous (max buffer = `pipeline_depth`; stall timeout → cancel in-flight, exit **4** or **5**).
- `AdaptiveLimiter` throttles **requests/sec** and reduces `pipeline_depth` on 429 (floor 1).
- Config load: `SCRAPE_HTTP_CONCURRENCY` default **2**, clamp **1–4** (values >4 warn and set 4).

**Throughput bound (sequential):**

```
listings_per_sec ≈ listings_per_page / (p50_latency + parse_time)
```

Example: 24 listings/page, 200ms p50 latency → ~**120 listings/sec** theoretical ceiling before FB rate limits—not `48 ×` single-page latency.

### Crate layout

```
scrapperv1/
├── Cargo.toml
├── .env.example
├── README.md
├── tests/
│   └── fixtures/graphql/     # PR3 spike outputs (redacted)
└── src/
    ├── main.rs
    ├── lib.rs
    ├── config/
    ├── session/
    ├── bootstrap/
    ├── http/
    ├── pipeline/
    │   ├── cursor_chain.rs     # ordered cursor + optional prefetch
    │   └── orchestrator.rs
    ├── parse/
    ├── export/
    ├── observability/
    └── rate/
```

### Phase 1: Bootstrap detail

#### Lightpanda connection (parity with `lp.js`)

```40:64:/home/blessed/Desktop/fast/fb-lightpanda-scraper122/lp.js
export async function newSession(opts = {}) {
  // ... 1200ms connect retry, setUserAgent, setCookie
}
```

Rust `session::lightpanda`: WS from `LIGHTPANDA_WS` / `TOKEN_PATH` (`config.js:34–43`); **PR1b** validates CDP crate; 1200ms retry (`lp.js:53–54`); cookie map/array (`lp.js:10–27`); `UA` (`config.js:48–50`).

#### GraphQL capture (`bootstrap::capture`)

1. `Network.enable` before navigation.
2. On `Network.requestWillBeSent`: filter `POST` + `/api/graphql` + marketplace signals (`query`, location id, `commerce_search`, etc.); tie-break: first response whose body contains marketplace listing edges; ambiguous multiple matches → exit **4**.
3. Correlate `requestId` → wait `Network.loadingFinished` (or `responseReceived`) before `Network.getResponseBody` (timeout/retry per PR1b Lightpanda CDP subset).
4. Parse body → `end_cursor`, listings, spin token fields; freeze `listing_json_paths` in `capture_meta.json` (aligned with `extractCards` semantics, `scrape.js:151–159`).

**Bootstrap artifact** (operator run): `./bootstrap-{location}-{query}-{ts}.json` in cwd or `OUTPUT_DIR` (mirrors `makeBaseName`, `config.js:85–88`). Spike fixtures live only under `tests/fixtures/graphql/` (PR3).

#### Page 1 handoff (bootstrap → harvest)

**Artifact vs sibling files:** The bootstrap JSON (`bootstrap-*.json`) holds **live** replay material (`sessionBundle.endCursor`, spin tokens, `fbDtsg`, cookies, numeric `docId`). The sibling `response_page1.json` beside it is a **redacted audit export** (placeholders for cursor, spin, listing ids). Harvest validates consistency where both sides are live, skips comparing redacted page-1 fields, and never seeds placeholders from the sibling into replay state — `sessionBundle` is authoritative for `--http-only`.

1. Parse listings from bootstrap `response_page1` into `DashMap` dedup (same merge rules as HTTP pages).
2. Seed `CursorChain` with `end_cursor` from page 1 — **do not** re-POST page 1 on harvest start.
3. HTTP harvest begins at cursor for **page 2**; idempotent guard if replay hash matches captured template.

**Bootstrap artifact schema (`bootstrapVersion: 1`):**

| Field | Type | Notes |
|-------|------|-------|
| `bootstrapVersion` | `u32` | `1` |
| `replayContractVersion` | `string` | Breaking-change policy at spike |
| `capturedAt` | ISO8601 | |
| `searchUrl` | string | |
| `docId`, `friendlyName` | string | From spike |
| `cursorJsonPath` | string | Slash-style JSON pointer from parser (leading `/`, e.g. `/data/marketplace_search/feed_units/page_info`) |
| `spinFieldPaths`, `listingJsonPaths` | string[] | Dot-separated JSON pointers into GraphQL response bodies |
| `postTemplateRedacted` | object | `method`, `url`, `headers`, `body` (secrets redacted; `doc_id` → `REDACTED_DOC_ID`) |
| `sessionBundle` | object | `fbDtsg`, `lsd`, `cookies`, `endCursor`, optional `spinR` / `spinT` (camelCase serde) |
| `page1ListingCount` | `u32` | Must be > 0 at validate time |

#### Failure modes

Bootstrap-phase rows; full cross-phase table in **CLI Exit Codes** (includes harvest exit **5**).

| Condition | Exit code | Behavior vs reference |
|-----------|-----------|------------------------|
| Usage / missing args | 1 | Same as `scrape.js:14–21` |
| No WS / token | 2 | Hard-fail (`lp.js:41–42`) |
| Login/checkpoint URL at bootstrap | **3** | **Intentional divergence:** reference **warns and continues** (`scrape.js:292–294`); Rust **fail-fast** |
| GraphQL capture timeout | 4 | Hard-fail (no DOM fallback) |
| Ambiguous multiple templates | 4 | Log candidates, fail |
| Success bootstrap-only | 0 | Write artifact |

**HTTP-phase:** auth → exit **3**; transient 5xx → per-request retries then dedicated 5xx budget → exit **5**; other failures → error budget → exit **4** (see CLI Exit Codes).

### Phase 2: HTTP harvest detail

#### Rotating POST field regeneration

| Field group | Strategy |
|-------------|----------|
| `__req`, `__s` | Increment/generate per request using algorithm captured in spike (`replay_proof.md`) |
| `__hsi`, `__rev` | Prefer values from **previous GraphQL response** body/headers; bootstrap values as seed |
| `__spin_r`, `__spin_t` | Parse from previous response JSON path stored in `spinFieldPaths`; fail harvest if missing after page 1 |
| `fb_dtsg`, `lsd` | Bootstrap snapshot; refresh if response includes new tokens |
| `variables.cursor` / `after` | Set from `CursorChain.next_cursor` only |

**Mid-harvest failure signature:** HTTP 200 with `errors` containing login/checkpoint messaging, or repeated empty `edges` + `extensions.is_final` false → treat as **session expired** (exit 3, flush checkpoint).

**Acceptance test (PR5):** 10 sequential replays from saved artifact against live FB (manual `#[ignore]`) must return 10 distinct cursors without auth errors.

#### GraphQL replay (`http::graphql`)

Replay captured POST with: updated cursor, regenerated spin/request fields, fresh cookie header from jar.

#### Termination conditions

| Rule | Default | Notes |
|------|---------|-------|
| `end_cursor == null` or empty `edges` | stop | Natural end |
| Unique listings ≥ `SCRAPE_HARD_CAP` | **1000** (global) | Same env key as reference; reference uses key for **scroll iterations**/browser (KD14) |
| Pages ≥ `SCRAPE_MAX_PAGES` | unset (no limit) | **New** env; maps to positional “max scrolls” **page** cap |
| `SCRAPE_SETTLE_MS` after `SCRAPE_MIN_RUN_MS` | MIN_RUN_MS=0 | **v1:** ignored unless both env vars >0; then continue paging until `MIN_RUN_MS` elapsed **and** no new unique IDs for `SETTLE_MS` |
| Consecutive non-auth errors ≥ `SCRAPE_HTTP_ERROR_BUDGET` | 10 | **Excludes** auth/session-invalid (→ exit **3** immediately, no counter increment). Sub-budget failures **continue** harvest. Counters **reset after each successful page** (fetch + ingest). |
| Consecutive 5xx after per-request retries | `SCRAPE_HTTP_5XX_BUDGET` (default **5**) | Exit **5** before global budget if 5xx-only threshold hit. Sub-budget 5xx **continue** harvest. Counters **reset after each successful page**. |

**Partial page failure:** Page 2+ `fetch_page` advances replay state before ingest. Ingest failure after a successful fetch leaves cursor/spin ahead of deduped listings; re-bootstrap to recover (no state rollback in v1).

#### `SCRAPE_HARD_CAP` semantics (resolved OQ3)

| Aspect | Reference | scrapperv1 |
|--------|-----------|------------|
| Scope | Per browser **scroll iterations** (`scrape.js:315`: `scrollIndex < HARD_CAP`) | **Global unique listing IDs** |
| Dedup scope | **Global** `Map` across all browsers (`scrape.js:167–186`, `396–398`) | **Global** `DashMap` single cursor chain |
| Default | 1000 scrolls/browser | **1000** unique listings (same env key, different meaning) |
| Effective ceiling | 3 browsers × up to 1000 scrolls each + 5 min `MIN_RUN_MS`; dedup → **900–1300+** unique (`gold` **1260**) | One chain; cap = unique listings |

Operators expecting ~1k-scale runs keep `SCRAPE_HARD_CAP=1000`. For reference-scale **volume** experiments use `SCRAPE_HARD_CAP=3000` or `SCRAPE_MAX_PAGES`.

#### Parallel price-bucket harvest (throughput)

A single cursor chain is latency-bound and sequential (cursor N+1 depends on response N), so it cannot fetch pages in parallel. `SCRAPE_PRICE_BUCKETS` evolves the one-chain model (KD3 keeps **single bootstrap per slice**) into **N concurrent chains** over disjoint `minPrice`/`maxPrice` slices, sharing one global rate limiter (`SharedLimiter`, so `SCRAPE_HTTP_MAX_RPS` stays a combined budget) and one `DashMap` dedup (so `SCRAPE_HARD_CAP` is a global cap). Slices are bootstrapped in memory (`run_bootstrap_capture_in_memory`, no shared `response_page1.json`) and merged into one `leads-*` export by a time-based checkpoint coordinator. Trade-off: ~Nx throughput on the same result set vs. K up-front bootstrap sessions and materially higher rate-limit/ban risk on one account (aggressive profile).

#### Adaptive rate limiting (`rate::adaptive`)

```rust
pub struct AdaptiveLimiter {
    pub pipeline_depth: AtomicU32,      // 1..4, default 2
    pub max_requests_per_sec: f64,        // primary throttle knob
    pub backoff_until_ms: AtomicU64,    // epoch millis; not std::sync::atomic::AtomicInstant
}
```

- On **429**: halve `max_requests_per_sec`, set `pipeline_depth = 1`, exponential backoff (500ms base, 60s cap).
- On sustained success: slowly raise `max_requests_per_sec` toward ceiling.

#### Parsing (`parse::graphql`)

Extract listings using `listing_json_paths` from `capture_meta.json` (frozen at spike). Map to `Listing` with URL construction parity (`https://www.facebook.com` + path, `scrape.js:157`). Fallbacks for missing title/price/image documented in PR6 fixture tests.

**`simd-json` pattern:** copy `response.bytes()` into `mut Vec<u8>`, parse with `simd_json::from_slice(&mut buf)`. Use **`serde_json`** in unit/golden tests and when `RUST_LOG=debug` forces owned DOM. PR6 adds criterion bench gate before mandating simd on hot path.

#### Dedup & merge — `Listing` (mixed-case export, KD12)

Reference enriched JSON is **mixed case**: camelCase listing fields plus **snake_case** date fields (`enrich.js` uses `creation_time` / `creation_ts`). Use `rename_all = "camelCase"` with explicit renames on the two date fields—**not** pure camelCase.

```rust
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub id: String,
    pub title: Option<String>,
    pub price: Option<String>,
    pub orig_price: Option<String>,  // JSON: "origPrice"
    pub location: Option<String>,
    pub url: String,
    pub image: Option<String>,
    #[serde(rename = "creation_time", skip_serializing_if = "Option::is_none")]
    pub creation_time: Option<String>,
    #[serde(rename = "creation_ts", skip_serializing_if = "Option::is_none")]
    pub creation_ts: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScrapeOutput {
    pub query: String,
    pub location: String,
    pub url: String,
    pub scraped_at: String,
    pub count: usize,
    pub listings: Vec<Listing>,
}
```

**Rust field → JSON key map (mixed reference shape):**

| Rust field | JSON key | Serde rule |
|------------|----------|------------|
| `orig_price` | `origPrice` | `rename_all` |
| `scraped_at` (in `ScrapeOutput`) | `scrapedAt` | `rename_all` |
| `creation_time` | `creation_time` | **`#[serde(rename = "creation_time")]`** (overrides camelCase) |
| `creation_ts` | `creation_ts` | **`#[serde(rename = "creation_ts")]`** (overrides camelCase) |
| `id`, `title`, `price`, `location`, `url`, `image` | same | default / camelCase where applicable |

Golden test (PR6): assert **mixed** keys from `leads-103095296397919-diamond_ring-....json` — e.g. `origPrice` + `creation_time` + `creation_ts` on extended fixture row; must **not** emit `creationTime` / `creationTs`.

#### Checkpoints

- Every `SCRAPE_CHECKPOINT_EVERY` **pages** (default 8), rewrite **current run** `./leads-{location}-{query}-{ts}.json` + `.csv` via tmp+rename (`scrape.js:197–201`, `213`) — **no separate checkpoint filename in v1**.
- **OQ5 resolved:** Reference `CHECKPOINT_EVERY=8` is **scrolls per browser** with 3 browsers (`scrape.js:363`) → up to ~3× wall-clock checkpoint frequency vs single-browser. Optional `SCRAPE_CHECKPOINT_EVERY_LISTINGS` (e.g. 200) for long pages.
- **SIGINT / SIGTERM / SIGHUP** → flush (`scrape.js:263` includes **SIGHUP**).
- **No mid-harvest resume in v1:** partial `leads-*` files are crash artifacts only; recovery = fix cookies + full re-run or `--http-only` from fresh bootstrap artifact.

#### Output Compatibility Tiers (G5 / G7)

| Tier | JSON | CSV | Provenance |
|------|------|-----|------------|
| **Base (scrape parity)** | 7 fields per listing | `id,title,price,origPrice,location,url,image` | `scrape.js` `extractCards` only |
| **Extended** | + `creation_time`, `creation_ts` when any listing has them | Append columns only if ≥1 row has values | GraphQL v1 and/or post-hoc `enrich.js` |

Reference scrape CSV **never** includes `creation_time` (`scrape.js:215`); enriched JSON rows in sample `diamond_ring` file come from **`enrich.js`**, not `extractCards`. Extended-tier JSON keys **must** match `enrich.js` field names so post-hoc `node enrich.js` remains compatible. scrapperv1 extended tier may populate dates without ScrapeCreators when GraphQL provides them.

---

## CLI Exit Codes

Canonical table for **PR10b** README and implementation. Reference `scrape.js` only uses **0** (success/shutdown) and **1** (usage); codes **2–5** are scrapperv1-specific.

| Code | Phase | Condition | Checkpoint flush? |
|------|-------|-----------|-------------------|
| **0** | any | Success; bootstrap-only artifact written | N/A / yes on full run |
| **1** | CLI | Usage / missing required args | No |
| **2** | bootstrap | No Lightpanda WS / token (`lp.js:41–42`) | No |
| **3** | bootstrap / harvest | Login, checkpoint, or session invalid (GraphQL auth errors, HTTP 401/403) | Yes if harvest started |
| **4** | bootstrap / harvest | GraphQL capture timeout; ambiguous template; harvest **error budget** exhausted (`SCRAPE_HTTP_ERROR_BUDGET`) | Yes if harvest started |
| **5** | harvest | Transient **5xx**: per-request retries exhausted and/or dedicated 5xx budget hit before global error budget | Yes |

**Harvest error precedence (auth never counted):**

1. Auth / 401 / 403 / GraphQL login errors → **exit 3** immediately (no budget increment).
2. Per-request transient 5xx → retry ≤3 with jitter.
3. Still 5xx → increment `5xx_counter`; if ≥ `SCRAPE_HTTP_5XX_BUDGET` (default **5**) → **exit 5**.
4. Other parse/transport/ambiguous 4xx → increment `error_counter`; if ≥ `SCRAPE_HTTP_ERROR_BUDGET` (default **10**) → **exit 4**.

Document counters in `README.md` at PR10b.

---

## CLI Parity Matrix

| Feature | Reference (`scrape.js`) | scrapperv1 | Notes |
|---------|-------------------------|------------|-------|
| Mode A: full search URL | `node scrape.js "<url>" [maxScrolls]` | `scrape "<url>" [maxScrolls]` | Positional preserved |
| Mode B: query + location | Builds `.../marketplace/{slug}/search?query=` only (`scrape.js:44`) | Same URL shape **or** `SCRAPE_USE_SEARCH_TEMPLATE=1` | Template adds `daysSinceListed`, `deliveryMethod` (`config.js:75–77`) — **opt-in**; default matches reference simple URL |
| `maxScrolls` positional | Overrides `SCRAPE.HARD_CAP` as **scroll** cap per browser (`scrape.js:47–48`) | Maps to **`SCRAPE_MAX_PAGES`** (GraphQL pages), not listing cap | Breaking semantics documented; `--max-pages` alias |
| `SCRAPE_HARD_CAP` | Per-browser **scroll-iteration** cap (`scrape.js:315`; `config.js:56` runaway safety) | Global **unique listing** cap | Same env name, different scope (KD14) |
| Output path | `./${base}.json` cwd (`scrape.js:213`) | `./${base}.json` default; `OUTPUT_DIR` env override | **New** optional env |
| Signals | SIGINT, SIGTERM, **SIGHUP** (`scrape.js:263`) | Same three | |
| `--bootstrap-only` | — | Supported | New |
| `--http-only` | — | Supported | New |
| Login at bootstrap | Warn, continue | **Exit 3** (fail-fast) | KD13 |

```bash
# Mode A (parity)
scrape "https://www.facebook.com/marketplace/103095296397919/search?query=gold" 200

# Mode B (reference-simple URL)
scrape "dewalt" "largo"
scrape "dewalt" "largo" 200          # → SCRAPE_MAX_PAGES=200

# Mode B with template filters (opt-in)
SCRAPE_USE_SEARCH_TEMPLATE=1 scrape "gold" "103095296397919"

OUTPUT_DIR=./runs scrape "..."
```

---

## API / Interface Changes

### Environment / config parity

| Env var | Reference default | scrapperv1 notes |
|---------|-------------------|------------------|
| `TOKEN_PATH` | `.token` | |
| `COOKIES_PATH` | `cookies.json` | |
| `LIGHTPANDA_WS` | derived | |
| `UA` | Chrome 124 Linux | |
| `SCRAPE_NUM_BROWSERS` | `3` | Ignored (warn once) |
| `SCRAPE_HARD_CAP` | `1000` | **Global** unique listings (KD14) |
| `SCRAPE_MAX_PAGES` | — | **New**; positional `maxScrolls` target |
| `SCRAPE_MIN_RUN_MS` | `300000` | Default **0** |
| `SCRAPE_SETTLE_MS` | `10000` | Optional |
| `SCRAPE_CHECKPOINT_EVERY` | `8` | Pages (not scrolls) |
| `SCRAPE_CHECKPOINT_EVERY_LISTINGS` | — | **New** optional |
| `FB_MARKETPLACE_SEARCH_TEMPLATE` | default URL | Used when `SCRAPE_USE_SEARCH_TEMPLATE=1` |
| `SCRAPE_USE_SEARCH_TEMPLATE` | — | **New**, default `0` |
| `OUTPUT_DIR` | cwd | **New**, default `.` |
| `SCRAPE_HTTP_CONCURRENCY` | — | **Pipeline depth**, default **2** (not 48 parallel cursors) |
| `SCRAPE_HTTP_MAX_RPS` | — | **New**, default `10` req/s, adaptive |
| `SCRAPE_GRAPHQL_PAGE_SIZE` | — | From captured template |
| `SCRAPE_BOOTSTRAP_TIMEOUT_MS` | — | `30000` |
| `SCRAPE_HTTP_ERROR_BUDGET` | — | `10` (non-auth harvest failures) |
| `SCRAPE_HTTP_5XX_BUDGET` | — | **New**, default `5` (exit **5**) |
| `SCRAPE_POLL_MS` | `1000` | **N/A** for HTTP v1 (DOM jiggle only, `scrape.js:326`); ignored with warn-once |
| `RUST_LOG` | — | `info` |
| `SCRAPE_VERBOSE` | — | **New**; `1`/`true`/`YES` — extra stderr (listing sample title/price) |
| `SCRAPE_DEBUG_VALIDATION` | — | **New**; set for page-1 token mismatch debug (values in errors) |
| `SCRAPE_PAGE1_RESPONSE` | — | **New**; path or inline JSON override for page-1 body (recovery/tests) |

---

## Data Model Changes

### Listing / export schema

Base tier matches `scrape.js:151–159`. Extended fields optional. Export JSON uses **mixed-case** per KD12 (camelCase base fields + snake_case `creation_time` / `creation_ts` when extended).

### Bootstrap artifact

See **Page 1 handoff** schema (`bootstrapVersion: 1`). Golden fixtures: `tests/fixtures/leads_base.json` (7 fields, scrape-only shape); extended row sample separate from partial `enrich.js` runs on `diamond_ring`.

---

## Performance & Capacity

### Baseline (reference)

| Metric | Observed |
|--------|----------|
| Listings / run | **~900–1,300** (921 `diamond_ring`, **1260** `gold`) |
| Wall time | ≥ 5 min (`MIN_RUN_MS`) |
| Sustained rate | ~3–4 listings/sec |
| Parallelism | 3 browsers |

### Capacity model

| Parameter | Conservative | Optimistic | Notes |
|-----------|--------------|------------|-------|
| `listings_per_page` | 24 | 24 | From spike / template |
| p50 GraphQL latency | 300ms | 150ms | Sequential chain |
| p99 GraphQL latency | 800ms | 400ms | Throttle on tail |
| Pipeline depth | 1 | 4 | Prefetch only |
| **Implied listings/sec** | **24/0.3 ≈ 80** | **24/0.15×1.3 ≈ 208** | Before FB 429 |
| FB practical cap | — | — | Spike measures; default RPS 10 |

**Targets:**

| Label | Rate | Status |
|-------|------|--------|
| v1.0 success | **≥30 listings/sec sustained** (≥10× reference) | Required |
| Stretch | 50–200 listings/sec | Contingent on spike + account health |

### Dependency choices

```toml
simd-json = "0.14"   # hot path: mut Vec<u8> parse
serde_json = "1"     # tests, debug
```

---

## Session Expiry & HTTP Auth Failures

| Signal | Detection | Action | Exit |
|--------|-----------|--------|------|
| Login URL at bootstrap | `page.url()` + title (`scrape.js:292`) | Fail-fast | 3 |
| GraphQL `errors` auth | Message regex + code | Flush checkpoint, fail | 3 |
| HTML login interstitial (HTTP 200) | Body starts with `<` + login/checkpoint substring (`classify_harvest_response_auth`) | Flush checkpoint, fail | 3 |
| HTTP 401/403 | status | Flush, suggest re-bootstrap | 3 |
| `xs` / `c_user` invalid | Empty data + auth error | Flush | 3 |
| Session expired mid-harvest | 2× consecutive empty scoped `edges` + `extensions.is_final == false` while cursor present | Flush checkpoint, fail | 3 |
| 429 rate limit | status | Per-request retry (≤3) + harvest continue (cap **32**); not counted toward error/5xx budgets | — (cap → exit **4**) |
| Transient 5xx | status | Retry ≤3 per request; still 5xx increments `5xx_counter` → exit **5** when `SCRAPE_HTTP_5XX_BUDGET` exhausted | 5 |
| Mixed errors (4xx other than auth, parse, etc.) | budget counter | Flush, fail | 4 |

**Resume playbook:** Fix cookies → `scrape --http-only ./bootstrap-....json` (if tokens still valid) or full re-run.

(See **CLI Exit Codes** for full matrix.)

---

## Alternatives Considered

### Alt C: Node bootstrap + Rust HTTP — **Rejected for v1**

No `node -e` bridge in v1 (NG7). If **PR1b** fails both CDP crates, project pauses until Rust CDP works or user explicitly approves Alt C as v1.1 (out of scope here).

---

## Security & Privacy Considerations

| Risk | Severity | Mitigation |
|------|----------|------------|
| Cookie/token leakage | High | Never log secrets; `.gitignore` |
| Account checkpoint | High | Fail-fast exit 3; adaptive RPS |
| High-volume automated access | Medium | See Legal/ToS; operator responsibility |

---

## Observability

Metrics log **pipeline_depth**, **requests_per_sec**, **sustained_listings_per_sec** (not misleading “concurrency=48”):

```
INFO harvest page=42 depth=2 rps=8.5 sustained_listings_per_sec=38.2 total=3841
```

**`sustained_listings_per_sec`** (v1.0 gate): `total_unique_listings_added / harvest_elapsed_secs`, where `harvest_elapsed_secs` is wall time from first HTTP page (page 2) through last page or cap — **excludes** bootstrap phase.

---

## Testing Strategy

| Layer | Scope |
|-------|-------|
| Unit | Config, mixed-case serialize, merge, cursor + listing path extraction from fixtures |
| Golden | `Listing` / `ScrapeOutput` **mixed** keys (`origPrice` + `creation_time` / `creation_ts`) |
| Fixture-first | PR3 commits redacted GraphQL; no live FB in CI |
| Integration `#[ignore]` | Live bootstrap + 3-page harvest; optional Node overlap report (not a hard gate) |
| Bench | PR6 criterion: simd-json vs serde_json on fixture body |
| Replay | 10-page sequential from artifact (manual) |

---

## Operations Runbook

1. **Compare Node vs Rust (overlap, not ≥ count gate):** Same full search URL and filters (including `SCRAPE_USE_SEARCH_TEMPLATE` if used). Run `node scrape.js` (≥5 min) and `scrape`. Report separately:
   - `|ids_node|`, `|ids_rust|`, `|intersection|`, **Jaccard** = `|∩| / |∪|`
   - `node_only` = ids in Node not Rust; `rust_only` = ids in Rust not Node (sample 20 each in log)
   - Large asymmetric deltas → investigate (DOM lazy-load vs GraphQL page size, `SCRAPE_HARD_CAP` / `SCRAPE_MAX_PAGES`, template mismatch)—**not** automatic v1.0 failure
   - **v1.0 hard gates:** E2E on **benchmark profile** below + **sustained_listings_per_sec ≥30** (~10× reference); overlap is informational
2. **Bootstrap debug:** `scrape --bootstrap-only "<url>"` → inspect `bootstrap-*.json` + `tests/fixtures/graphql/`.
3. **Harvest debug:** `scrape --http-only ./bootstrap-....json` with `RUST_LOG=debug`.
4. **429 storm:** Set `SCRAPE_HTTP_MAX_RPS=5`, `SCRAPE_HTTP_CONCURRENCY=1`.
5. **Partial run:** Latest `leads-*` in cwd/`OUTPUT_DIR` is flushed on signals; **no `--resume` in v1** — fix cookies, re-run full scrape or `--http-only` with new bootstrap artifact.

### v1.0 benchmark profile (pinned)

| Setting | Value |
|---------|-------|
| URL | `https://www.facebook.com/marketplace/103095296397919/search?daysSinceListed=1&deliveryMethod=local_pick_up&query=gold&exact=false` |
| Env | Defaults; `SCRAPE_MIN_RUN_MS=0`; run until natural cursor end or `SCRAPE_HARD_CAP=1000` |
| Metric | `sustained_listings_per_sec` ≥ **30** over harvest phase only |
| Node comparison | Same URL; optional overlap/Jaccard (informational) |

---

## Legal / Terms of Use

Automated high-volume access to Facebook may violate Meta Terms of Service. v1 is intended for **authorized, single-operator research** on accounts the operator controls. Document in README: operator assumes legal/compliance risk; no bypass of checkpoints/captchas (NG5).

---

## Rollout Plan

| Stage | Action |
|-------|--------|
| 0 | PR1 + **PR1b** CDP smoke |
| 1 | PR2–4 + **spike fixtures** |
| **Gate** | PR5+ blocked until spike deliverable merged |
| 2 | PR5–9 with **fixed-delay throttle** before adaptive PR8 |
| 3 | PR10a/b CLI + orchestration |
| 4 | PR11 runbook; v1.0 if ≥10× sustained rate on test URL |

---

## Risks

| Risk | Severity | Mitigation |
|------|----------|------------|
| Unproven GraphQL capture | High | Spike deliverable gates PR5+ |
| Cursor model wrong | High | Pagination Model; forbid parallel same-cursor |
| Spin token drift | High | Per-response regeneration + 10-page test |
| Lightpanda + Rust CDP | Medium | PR1b early; **no Node bridge v1** |
| Operator expects per-browser HARD_CAP | Medium | README semantics (KD14) |

---

## Open Questions

| # | Question | Status |
|---|----------|--------|
| OQ1 | Exact `friendly_name` | **Closed at spike** — first matching POST after navigate |
| OQ2 | CDP crate | **Closed at PR1b** |
| OQ3 | HARD_CAP semantics | **Resolved** — global, default 1000 (KD14) |
| OQ4 | MIN_RUN_MS parity | **Resolved** — default 0; optional >0 behavior in termination table |
| OQ5 | Checkpoint unit | **Resolved** — pages; optional listing interval |

---

## References

- `/home/blessed/Desktop/fast/fb-lightpanda-scraper122` — `config.js`, `lp.js`, `scrape.js`, `enrich.js`
- Samples: `diamond_ring` (921), `gold` (**1260**)

---

## PR Plan

### PR1: Project skeleton & config parity

- **Files:** `Cargo.toml`, `src/config/*`, `.env.example`
- **Dependencies:** None
- **Acceptance:** Unit tests for env defaults; `make_base_name`; `OUTPUT_DIR`, `SCRAPE_MAX_PAGES`, `SCRAPE_USE_SEARCH_TEMPLATE`

### PR1b: CDP crate smoke test (Lightpanda connect)

- **Files:** `src/bootstrap/cdp.rs` (minimal), `tests/cdp_smoke.rs` `#[ignore]`
- **Dependencies:** PR1
- **Acceptance:** Connect WS, navigate `about:blank`, disconnect; document chosen crate in README

### PR2: Session & cookie loading

- **Files:** `src/session/*`
- **Dependencies:** PR1b
- **Acceptance:** Cookie map/array parity with `lp.js`

### PR3: Bootstrap capture + **fixture commit**

- **Files:** `src/bootstrap/capture.rs`, `tests/fixtures/graphql/*`
- **Dependencies:** PR2
- **Acceptance:** `--bootstrap-only` writes artifact; **redacted** `request_post.txt`, `response_page1.json`, `capture_meta.json`, `replay_proof.md`; valid `doc_id` in meta

### PR4: Bootstrap artifact I/O

- **Files:** `src/bootstrap/artifact.rs`, `src/bootstrap/mod.rs`, `tests/fixtures/bootstrap_artifact_fixture.json`
- **Dependencies:** PR3
- **Acceptance:** `read_json` / `write_json` round-trip; `BootstrapArtifact::validate()` for operator artifacts; `validate_fixture_safe()` for committed redacted fixtures; golden fixture under `tests/fixtures/`

> **Gate:** PR5+ requires PR3 fixtures + manual replay proof in repo.

### PR5: HTTP client & GraphQL POST builder + spin regeneration

- **Files:** `src/http/*`
- **Dependencies:** PR4 + spike gate
- **Acceptance:** Build POST for cursor N; 10 sequential `#[ignore]` replays pass

### PR6: Parser, mixed-case `Listing`, golden shape test

- **Files:** `src/parse/*`
- **Dependencies:** PR5
- **Acceptance:** Golden asserts `origPrice`, `creation_time`, `creation_ts` (not `creationTime`); `enrich.js`-compatible extended keys; simd-json bench vs serde_json

### PR7: Cursor chain paginator + dedup + **fixed-delay throttle**

- **Files:** `src/pipeline/cursor_chain.rs`, stub limiter (200ms min gap)
- **Dependencies:** PR6
- **Acceptance:** `--http-only` completes ≥3 pages on fixture/mock (`tests/fixtures/graphql/response_page*.json` via wiremock or in-process replay); no same-cursor parallel

### PR8: Adaptive rate limiter (RPS + pipeline depth)

- **Files:** `src/rate/adaptive.rs`
- **Dependencies:** PR7
- **Acceptance:** 429 halves RPS and depth; metrics logs

### PR9: Export, checkpoints, SIGHUP shutdown

- **Files:** `src/export/*`
- **Dependencies:** PR7, **PR8**
- **Acceptance:** Atomic write; base/extended CSV; SIGINT/SIGTERM/SIGHUP flush

### PR10a: Orchestration wiring (bootstrap → harvest)

- **Files:** `src/pipeline/orchestrator.rs`
- **Dependencies:** PR9
- **Acceptance:** Full `scrape "<url>"` E2E `#[ignore]`

### PR10b: CLI parity + README env table

- **Files:** `src/main.rs`, `README.md`
- **Dependencies:** PR10a
- **Acceptance checklist:**
  - CLI Parity Matrix behaviors (Mode A/B, positional `maxScrolls`, `OUTPUT_DIR`, SIGHUP)
  - README **CLI Exit Codes** table: **0, 1, 2, 3, 4, 5** with phase + flush column (matches design doc)
  - Document intentional exit **3** vs reference warn-and-continue
  - Unit test or doc test that `main` maps harvest 5xx exhaustion → exit **5**

### PR11: Integration runbook & benchmark notes

- **Files:** `tests/integration_*.rs`, README Operations
- **Dependencies:** PR10b
- **Acceptance:** Overlap/Jaccard compare procedure (informational); v1.0 = sustained rate + E2E (not Rust ≥ Node count)

---

## Revision Summary

| Rev | Date | Changes |
|-----|------|---------|
| 0 | 2026-06-03 | Initial draft |
| 1 | 2026-06-03 | Review response: pagination model (cursor chain + pipeline depth); spike gate + PR1b; mixed-case serde (see rev 2); fail-fast exit 3 documented; CLI parity matrix; HARD_CAP global default 1000; PR reorder; capacity model; spin regeneration; output tiers; auth failure table; simd-json buffer pattern; removed Node bridge; baseline 900–1300; testing/ops/legal sections |
| 2 | 2026-06-03 | Rev 2 review: `#[serde(rename)]` on `creation_time`/`creation_ts`; mixed-case golden test; overlap runbook; **CLI Exit Codes** 0–5 + PR10b checklist; summary regenerated |
| 10 | 2026-06-03 | Rev 10 review pass: auth excluded from error budget; HARD_CAP scroll vs listing semantics; mixed-case export wording; page-1 handoff; bootstrap schema; `SCRAPE_HTTP_5XX_BUDGET`; harvest precedence; checkpoint no-resume v1; benchmark profile; `sustained_listings_per_sec`; CDP capture sequence; pipeline clamp 1–4; `AtomicU64` backoff; spike-only fixtures in diagram |