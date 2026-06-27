---
name: rust-reviewer
description: >-
  Rust-focused code review for scrapperv1. Use when the user runs /rust-reviewer,
  asks for a Rust review, or before live Facebook GraphQL replay. Checks cursor/__req
  replay, CDP bootstrap cookies, redaction, harvest errors, unwraps, and DESIGN.md alignment.
---

# Rust Reviewer (scrapperv1)

Read-only review. Do not modify source unless the user asks to implement fixes.

## Scope

Repository: hybrid Lightpanda CDP bootstrap + GraphQL HTTP harvest (`DESIGN.md` rev 10).

Priority checks:

1. **Replay correctness** — `GraphqlReplayState::from_artifact`, page-1 ingest vs `apply_response`, `__req`/spin/cursor, fixture vs live paths
2. **Bootstrap** — cookie snapshot timing, `response_page1.json` sibling, redaction before disk write
3. **HTTP harvest** — Set-Cookie jar, 5xx retry vs DESIGN budget, `classify_graphql_auth`, exit codes 2–5
4. **Safety** — `unwrap`/`expect` outside tests, secret leakage in artifacts/logs
5. **Config** — `SCRAPE_*` env vars actually wired (e.g. `http_max_rps`)

## Workflow

1. Collect context:
   ```bash
   cd <repo-root>
   git status --porcelain
   git diff HEAD  # or user-specified ref
   ```
   Include untracked `src/http/`, `src/pipeline/`, `src/parse/` when present.

2. Read `DESIGN.md` sections: exit codes, page-1 handoff, harvest precedence, PR gates.

3. Read changed files and call sites; run if helpful:
   ```bash
   cargo test --lib
   cargo clippy --all-targets -- -D warnings
   ```

4. Write structured findings to `/tmp/grok-rust-review-<id>.md`:

   ```markdown
   ## Summary
   (2-4 sentences)

   ## Issues
   ### Issue N -- Severity: bug|suggestion|nit
   - File: path:LINE
   - Description: ...
   - Suggestion: ...
   - Status: open
   ```

5. Report to user: severity counts, top bugs, path to review file.

## Rules

- Cite real line numbers from current files (not diff hunk numbers).
- Skip linter-only nits and pre-existing issues outside the change set unless they block live replay.
- Flag fixture CLI paths that pass unit tests but fail operator examples (e.g. redacted `endCursor` + `--http-only`).