# Language & Dependency Selection — scrapperBB (Marketplace Monitor)

**Date:** July 2026  
**Scope:** the language, HTTP/CDP/JSON/storage/scheduling/dashboard/notification choices for turning `scrapperv1` from a one-shot Facebook Marketplace scraper into a long-running local *monitor* (poll ~every 3 min, keep items ≤ 3 days old, single operator, single machine, 127.0.0.1).  
**Method:** eight parallel background research agents, one per dimension, each verified against crates.io / npm / PyPI / pkg.go.dev and grounded in the actual repo (`Cargo.toml`, `src/pipeline/*`, `src/session/*`, `src/web/*`, `src/parse/*`, `DESIGN.md`).

---

## Executive summary — the verdict

**Keep Rust and keep almost every dependency you already have.** For a greenfield build of a 3-minute-poll monitor, Python (`curl_cffi` + Playwright) or Go (`utls` + `chromedp`/`rod`) would be more natural picks — the workload is I/O-bound, idle > 99 % of the time, and the two things that decide it (fingerprint fit and browser-driver ecosystem) are stronger there than in Rust. But you already have ~14k lines of working Rust, and rewriting to shave memory you don't need and throughput you'll never use would waste the scarce resource: solo-maintainer time. Two things do need to change: (1) add a **durable dedup/state store** — the current in-memory `DashMap` is inadequate for a monitor; (2) restructure the CLI-per-run into a **persistent tokio daemon** with per-tick timeouts, supervised by systemd. Everything else is either already right (`axum`+SSE, `reqwest`+curl-UA, `chromiumoxide`+`Target.createTarget`, `SharedLimiter`, 0600 atomic secret writes) or is ceremony that can be retired (the planned `simd-json` swap).

**Load reality check.** ~480 requests/day = ~2.2 KB/s of JSON to parse and one HTTPS handshake every 3 minutes. **Raw throughput and parse speed are near-zero-weight criteria for this project.** The decisive axes are, in order: correctness of the persisted-query replay (fingerprint fit), maintainability by one person over years, ecosystem health of the CDP driver, and crash-safety of the monitor's state. Every recommendation below is weighted by that reality — do not oversell performance.

---

## Ranked language comparison (for THIS workload, not in general)

| Rank | Language | Score / fit | The 10-word "why" |
|---|---|---|---|
| 1 (greenfield) | **Python** | Best in class | `curl_cffi` + `Playwright` are the reference tools; JSON native. |
| 2 (greenfield) | **Go** | Very close 2nd | `utls` + `chromedp`/`rod`, static binary, cleanest rate-limit shape. |
| 3 (greenfield) | **Node/TS** | Solid | Best browser driver (Puppeteer), fingerprint story fragmented. |
| 4 (greenfield) | **Rust** | Justifiable but weakest | Weakest browser/JSON/velocity; strongest type-safety, single binary. |
| — (given repo) | **Rust — keep** | Correct decision | ~14k LOC already working; rewrite cost > any greenfield gain. |

Why Rust ranks 4th on a fresh page: for THIS job Rust's strengths (throughput, latency, footprint) score ~zero — the browser process dominates memory identically in every language, and 480 req/day is not a throughput regime. Its weaknesses (browser-driver ecosystem, `serde_json` ergonomics on drifting schemas, single-maintainer impersonation crates, slow release builds) are exactly the axes that matter. But you are not on a fresh page; you have working Rust. Keep it and close the one real gap (durable state) rather than chase a 3× developer-velocity win by rewriting a working daemon.

---

## Recommended dependency stack

| Dimension | Recommended pick | Currently in `Cargo.toml` | Keep / change | One-line reason |
|---|---|---|---|---|
| Language | Rust (2021, current) | Rust 2021 | **Keep** | Working codebase; rewrite ROI negative at this volume. |
| Headless browser / CDP | `chromiumoxide` 0.9.1 + Lightpanda for the 24/7 workload, **real Chromium for the bootstrap capture** | chromiumoxide 0.9 + Lightpanda | **Keep + refine** | Your `Target.createTarget` workaround is correct; run the *occasional* bootstrap against real Chrome for template fidelity. |
| HTTP client | `reqwest` 0.12 (rustls-tls) with the current `curl/8.5.0` UA | reqwest 0.12 rustls-tls | **Keep** | The fix works because it's fingerprint-*consistent*, not evasion; heavier impersonators trade one problem for a worse one. |
| HTTP fallback plan (only if the curl-UA path breaks) | `impit` (Apify-backed) → `wreq` → `curl_cffi` Python sidecar, in that order | — | **Document** | Ordered by lowest risk to this codebase; do not adopt preemptively. |
| Async runtime | `tokio` 1 (`rt-multi-thread`) | tokio 1 rt-multi-thread | **Keep** | Every I/O dep in `Cargo.toml` requires tokio; multi-thread absorbs the synchronous fs writes in the checkpoint/cookie paths. |
| Rate limiting | Current hand-rolled `SharedLimiter` | src/pipeline/limiter.rs | **Keep + 2 small fixes** | `governor` cannot mutate quota at runtime (breaks PR8 adaptive plan) and loses FIFO fairness across price buckets. |
| Cancellation / graceful drain | `tokio-util::sync::CancellationToken` `select!`'d against the limiter sleep | AtomicBool polled between pages | **Small change** | Cuts SIGINT-to-stop latency from "up to one request" to instant. |
| JSON parser | `serde_json` 1 (Value + frozen dot-paths) | serde_json 1 | **Keep — retire KD6** | At 480 req/day, simd-json swap saves < 1 CPU-second/day for real ceremony. |
| Storage / dedup / TTL (NEW) | **`rusqlite` 0.38 with `bundled` feature, WAL mode** | (none — in-memory DashMap only) | **Add** | Monitor needs restart-surviving dedup + at-least-once emission + 3-day TTL — one table, three SQL statements. |
| Concurrent map (intra-run) | `DashMap` 6 | DashMap 6 | **Keep as scratch** | Still useful for concurrent price-bucket harvests; just not the source of truth. |
| Scheduler | **In-process `tokio::time::interval(180s)` + ±30s jitter + `tokio::time::timeout(360s)` per tick** | (cron-per-invocation model implied) | **Change** | Warm CDP session + cookies make per-tick cold starts expensive; hybrid daemon + systemd is strictly better. |
| Supervisor / boot survival | systemd user unit with `Restart=on-failure` + `loginctl enable-linger`; launchd/NSSM on mac/win | (none) | **Add** | Turns "restart on crash and boot" into six lines of INI. |
| Packaging | Static `x86_64-unknown-linux-musl` build; `cargo-zigbuild` 0.23.0 only if cross-building; no Docker | — | **Add note** | `cross` is stale on crates.io (0.2.5, Feb 2023); zigbuild is the maintained option. |
| Logging | `tracing` + `tracing-subscriber` (compact, EnvFilter) to stderr → journald | tracing pulled transitively via tower-http | **Promote to direct dep** | Journald handles rotation/retention; costs nothing since tracing is already in the tree. |
| Metrics / health | Atomic counters + `/healthz` on the existing axum server (503 if `now - last_success > 10 min`) | (none) | **Add** | Skip Prometheus for one daemon; staleness check is the highest-value signal a solo op can have. |
| Dashboard framework | `axum` 0.8 + `tower-http/fs` — already serves 127.0.0.1 dashboard with SSE live updates | axum 0.8, tower-http 0.6 | **Keep** | Tokio-team maintained, SSE in core; every alternative is a lateral move. |
| Notifications (NEW) | **Telegram bot OR Discord webhook** as a bare `reqwest` JSON POST; `notify-rust` 4.12 as local fallback | (none) | **Add** | Zero new dependencies for the phone-reaching alert (reqwest is already in the tree). |
| Secrets on disk | Already 0600 + atomic tmp/rename (`save_cookies_json`, `bootstrap-*.json`) | src/session/cookies.rs, src/bootstrap/artifact.rs | **Keep + wrap in 0700 dir** | Add a `~/.config/scrapperbb/` dir at 0700; keep secrets out of env vars and out of git. |

---

## Top changes ranked by impact / effort

1. **Add durable state via SQLite (rusqlite 0.38, WAL) — high impact, medium effort.**  
   The current tool loses everything on restart, so it can neither dedup across polls nor emit only *new* listings — the core monitor semantics. One table, one upsert-with-`RETURNING` (dedup + "is new" in one statement), one `DELETE WHERE age > 3d`, plus a `notified_at` column so a crash between commit and notify never silently swallows a lead (at-least-once emission). Replace `DashMap` as source of truth; keep it as intra-run scratch.
2. **Convert to a persistent daemon with per-tick timeout + systemd — high impact, low effort.**  
   `tokio::time::interval(180s)` + `MissedTickBehavior::Delay` + `tokio::time::timeout(360s)` around each tick + a ~10-line user systemd unit with `Restart=on-failure` + `loginctl enable-linger`. Cheap; converts "runs when I remember" into "runs untended for weeks." The per-tick timeout is the single most important line — closes the "process alive but hung" failure mode that in-process schedulers famously suffer.
3. **Add notifications (Telegram or Discord webhook via bare `reqwest`) — medium impact, near-zero effort.**  
   Reaches your phone; costs zero new dependencies since `reqwest` is already in `Cargo.toml`. Small `Notifier` trait so `notify-rust` desktop can be a secondary. Fires only for rows where `notified_at IS NULL` after each poll, then marks them.
4. **Promote `tracing` + `tracing-subscriber` to a direct dep and add `/healthz` — low effort.**  
   Structured spans per tick (`tick_no`, `duration_ms`, `new_listings`, `outcome`); journald owns rotation. `/healthz` returns 503 when the last successful tick is > 10 min old — trivially driven by an external ping or the systemd watchdog.
5. **Two small `SharedLimiter` corrections — low effort.**  
   (a) Replace `1000 / rps` millisecond math with `Duration::from_secs_f64(1.0 / rps)` (fixes rounding bias). (b) `select!` the shutdown token against the limiter sleep so SIGINT is near-instant instead of waiting out one gap.

**Deliberately NOT on the ranked list:** swap serde_json → sonic-rs/simd-json; adopt governor; switch off axum; adopt keychain; add Prometheus + Grafana; rewrite in Python/Go. None of these produces a user-visible improvement at this cadence, and each adds either maintenance risk or migration cost.

---

## Already optimal — leave alone

- **`chromiumoxide` 0.9.1 + `Target.createTarget` for Lightpanda.** Correct: Lightpanda serves a minimal "STARTUP" session and does not emit the Chrome init-event cascade `new_page` waits on. Just add one refinement — run the occasional bootstrap capture against real headless Chrome for template fidelity, and reserve Lightpanda for the always-on lightweight workload.
- **`reqwest` 0.12 with `curl/8.5.0` UA on the harvest path.** The workaround is not a hack — it's fingerprint *consistency* (a curl UA on a generic-library TLS/HTTP2 fingerprint is internally consistent, so it isn't cross-checked). Adopting a Chrome-impersonation client would re-enter the harder, more brittle regime you already climbed out of. Only switch if you observe the curl path start to fail; ordered fallback: `impit` → `wreq` → `curl_cffi` sidecar.
- **`tokio` `rt-multi-thread` + `SharedLimiter` + `DashMap` in the pipeline.** The runtime choice is forced (every I/O dep requires tokio; `async-std` is discontinued, smol needs compat shims). The multi-thread flavor is correct because the checkpoint/cookie paths do synchronous fs writes that would stall a current-thread reactor. `SharedLimiter` beats `governor` for this exact shape because governor can't mutate quota at runtime and has no ordering guarantees under contention.
- **`serde_json` 1 on the hot path.** At 480 req/day parsing is ~0.5 % of per-request latency; the fastest possible parser saves < 1 CPU-second/day. Retire KD6 (the `bench-simd-json` stub) as "won't do — revisit as `sonic-rs` if volume grows ~100×." The dynamic dot-path + multi-key-fallback design in `src/parse/graphql.rs` is worth far more against a drifting schema than the ~1 ms it costs.
- **`axum` 0.8 + `tower-http` 0.6 dashboard.** Already binds 127.0.0.1, already serves static assets via `ServeDir`, already streams live updates via `Sse`. Tokio-team maintained. Every alternative (actix, poem, rocket) is a lateral move; a Node/Python sidecar fragments a single-runtime Rust daemon for no gain.
- **0600 atomic secret writes** for `cookies.json` and `bootstrap-*.json`. Already correct; just wrap the whole set in a 0700 directory and keep `.gitignore` honest.

---

## Constraints & compliance

The upstream research paper (Facebook internal GraphQL / persisted queries / rotation / 3-min cadence feasibility) is unambiguous, and this recommendation inherits its stance:

- Facebook's internal GraphQL surface is undocumented, `doc_id`-rotating by design, authenticated-only, and rate-limited against exactly this access pattern. Meta's Terms explicitly prohibit "automated means" of collection.
- A 3-minute poll (~480 requests/day) is well-defined technically but is **the pattern most reliably identified as automated** on that surface — behavioral models, TLS/HTTP2 fingerprint checks, and account-level rate budgets all apply. Legal exposure includes trespass-to-chattels and contract theories even after *hiQ*, and higher CFAA exposure than in *hiQ* because the access is authenticated.
- The engineering tradeoffs above are catalogued as *technology selection* — describing capabilities and libraries that exist, and how they compose. They are not detection-evasion, ban-evasion, or account-acquisition guidance. Use only on accounts you control, at cadences your account can sustain politely; expect breakage every time Meta ships a `doc_id` change (days to weeks); do not deploy at scale.

---

## Sources

**Language / greenfield alternatives:** [rquest](https://github.com/penumbra-x/rquest) · [rquest-deprecated notice (Feb 2025)](https://github.com/0x676e67/rquest-deprecated) · [wreq](https://github.com/0x676e67/wreq) · [curl_cffi (lexiforest)](https://github.com/lexiforest/curl_cffi) · [curl-impersonate](https://github.com/lexiforest/curl-impersonate) · [refraction-networking/utls](https://github.com/refraction-networking/utls) · [azuretls-client](https://github.com/Noooste/azuretls-client)

**HTTP / TLS / fingerprint:** [reqwest releases](https://github.com/seanmonstar/reqwest/releases) · [apify/impit](https://github.com/apify/impit) · [impit on PyPI](https://pypi.org/project/impit/) · [curl-cffi on PyPI](https://pypi.org/project/curl-cffi/) · [undici issue #1983 (TLS fingerprint in Node)](https://github.com/nodejs/undici/issues/1983) · [HTTP Toolkit — TLS fingerprinting in Node](https://httptoolkit.com/blog/tls-fingerprinting-node-js/)

**Browser / CDP / Lightpanda:** [chromiumoxide on crates.io](https://crates.io/crates/chromiumoxide) · [Lightpanda GitHub](https://github.com/lightpanda-io/browser) · [Lightpanda CDP architecture (DeepWiki)](https://deepwiki.com/lightpanda-io/browser/5.1.1-cdp-architecture-and-integration) · [Lightpanda issue #283 (createTarget friction)](https://github.com/lightpanda-io/browser/issues/283) · [Lightpanda issue #1892 (multiclient)](https://github.com/lightpanda-io/browser/issues/1892) · [chromey (renamed spider_chrome)](https://github.com/spider-rs/spider_chrome) · [Puppeteer connect docs](https://pptr.dev/api/puppeteer.browser.wsendpoint) · [nodriver PyPI](https://pypi.org/project/nodriver/)

**Async / rate limiting:** [governor 0.10.4](https://crates.io/crates/governor) · [governor Quota (no runtime mutation)](https://docs.rs/governor/latest/governor/struct.Quota.html) · [async-std discontinued notice](https://crates.io/crates/async-std) · [golang.org/x/time/rate](https://pkg.go.dev/golang.org/x/time/rate) · [aiolimiter](https://pypi.org/project/aiolimiter/) · [bottleneck maintenance issue #207](https://github.com/SGrondin/bottleneck/issues/207)

**JSON:** [sonic-rs (ByteDance/CloudWeGo)](https://github.com/cloudwego/sonic-rs) · [simd-json](https://github.com/simd-lite/simd-json) · [RUSTSEC-2019-0008](https://rustsec.org/advisories/RUSTSEC-2019-0008.html) · [RUSTSEC-2023-0087](https://rustsec.org/advisories/RUSTSEC-2023-0087.html)

**Storage / dedup:** [rusqlite on docs.rs](https://docs.rs/rusqlite) · [sled 0.34.7 (Sep 2021, effectively dormant)](https://crates.io/crates/sled) · [redb 4.1](https://docs.rs/redb) · [native_db 0.8.2](https://github.com/vincent-herlemont/native_db) · [duckdb-rs](https://github.com/duckdb/duckdb-rs) · [SQLx 0.9.0 release discussion](https://github.com/launchbadge/sqlx/discussions/4271)

**Scheduling / daemon / packaging:** [tokio-cron-scheduler 0.15.1](https://crates.io/crates/tokio-cron-scheduler) · [tracing 0.1.44](https://crates.io/crates/tracing) · [tracing-subscriber 0.3.23](https://crates.io/crates/tracing-subscriber) · [metrics 0.24.6](https://crates.io/crates/metrics) · [cross-rs release cadence discussion #1290](https://github.com/cross-rs/cross/discussions/1290) · [cargo-zigbuild 0.23.0](https://crates.io/crates/cargo-zigbuild) · [keyring 4.1.5](https://crates.io/crates/keyring)

**Dashboard / notifications:** [axum 0.8 announcement (tokio.rs)](https://tokio.rs/blog/2025-01-01-announcing-axum-0-8-0) · [axum on crates.io](https://crates.io/crates/axum) · [actix-web 4.12.1](https://crates.io/crates/actix-web) · [poem 3.1](https://crates.io/crates/poem) · [rocket 0.5.1 release notes](https://rocket.rs/news/2023-11-17-version-0.5/) · [notify-rust](https://crates.io/crates/notify-rust) · [lettre](https://github.com/lettre/lettre) · [teloxide](https://github.com/teloxide/teloxide) · [frankenstein](https://github.com/ayrat555/frankenstein)
