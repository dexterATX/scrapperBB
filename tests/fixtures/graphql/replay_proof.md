# GraphQL replay proof (page 2+)

Redacted fixture values from PR3 spike. Replace `REDACTED_*` placeholders with values from a fresh
`scrape --bootstrap-only` run (never commit live tokens).

## Prerequisites

- `doc_id` from `capture_meta.json` / bootstrap artifact
- `fb_dtsg`, `lsd` from bootstrap `sessionBundle` (live capture only)
- `end_cursor` from page 1 (`REDACTED_CURSOR_PAGE1` in fixture)
- Cookies: `c_user`, `xs` (and jar) from operator `cookies.json`

## Page 2 curl (manual)

```bash
DOC_ID="REDACTED_DOC_ID"
FB_DTSG="REDACTED"
LSD="REDACTED"
CURSOR="REDACTED_CURSOR_PAGE1"
COOKIE='c_user=REDACTED; xs=REDACTED'

curl -sS 'https://www.facebook.com/api/graphql' \
  -H 'content-type: application/x-www-form-urlencoded' \
  -H "cookie: ${COOKIE}" \
  -H 'x-fb-friendly-name: MarketplaceSearchQuery' \
  -H "x-fb-lsd: ${LSD}" \
  --data-urlencode "doc_id=${DOC_ID}" \
  --data-urlencode 'variables={"buyLocation":{"latitude":0.0,"longitude":0.0},"query":"dewalt","commerce_search":true,"cursor":"'"${CURSOR}"'"}' \
  --data-urlencode "fb_dtsg=${FB_DTSG}" \
  --data-urlencode "lsd=${LSD}" \
  --data-urlencode '__user=0' \
  --data-urlencode '__a=1' \
  --data-urlencode '__req=2' \
  --data-urlencode '__spin_r=REDACTED_SPIN_R_PAGE2' \
  --data-urlencode '__spin_t=REDACTED_SPIN_T_PAGE2' \
  | jq '.data.marketplace_search.feed_units.page_info.end_cursor'
```

**Success:** HTTP 200, JSON with listing `edges` and a new `end_cursor` distinct from page 1.

**Failure:** `errors` mentioning login/checkpoint → refresh cookies and re-bootstrap (exit 3 policy).