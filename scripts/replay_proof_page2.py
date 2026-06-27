#!/usr/bin/env python3
"""Step-1 replay proof: POST page-2 GraphQL from a bootstrap artifact + cookies.json.

Usage:
  python3 scripts/replay_proof_page2.py bootstrap-largo-dewalt-....json
  python3 scripts/replay_proof_page2.py bootstrap-largo-dewalt-....json --write-curl replay-proof.sh

Writes curl to a gitignored shell script when --write-curl is set (contains secrets).
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import urllib.parse
from pathlib import Path


def load_json(path: Path) -> dict:
    return json.loads(path.read_text())


def cookie_header(cookies_json: Path, bundle_cookies: dict) -> str:
    jar = {c["name"]: c["value"] for c in load_json(cookies_json)}
    jar.update(bundle_cookies)
    priority = ["c_user", "xs", "fr", "datr", "sb", "wd", "locale", "presence", "ps_l", "ps_n"]
    parts = []
    for name in priority:
        if name in jar and jar[name]:
            parts.append(f"{name}={jar[name]}")
    for name, value in sorted(jar.items()):
        if name not in priority and value:
            parts.append(f"{name}={value}")
    return "; ".join(parts)


def advance_req(base: str, offset: int) -> str:
    alphabet = "0123456789abcdefghijklmnopqrstuvwxyz"
    if base and all(c in alphabet for c in base) and any(c.isalpha() for c in base):
        n = 0
        for c in base:
            n = n * 36 + alphabet.index(c)
        n += offset
        if n == 0:
            return "0"
        out = []
        while n:
            out.append(alphabet[n % 36])
            n //= 36
        return "".join(reversed(out))
    if base and base.isdigit():
        return str(int(base) + offset)
    return str(1 + offset)


def advance_s(base: str, offset: int) -> str:
    parts = base.split(":")
    if len(parts) == 3:
        return ":".join(advance_req(p, offset) for p in parts)
    return base


def build_post_body(artifact: dict) -> str:
    sb = artifact["sessionBundle"]
    raw = sb.get("bootstrapPostBody") or artifact["postTemplateRedacted"]["body"]
    fields = dict(urllib.parse.parse_qsl(raw, keep_blank_values=True))
    cursor = sb["endCursor"]
    fields["doc_id"] = artifact["docId"]
    fields["fb_dtsg"] = sb["fbDtsg"]
    fields["lsd"] = sb["lsd"]
    fields["__user"] = sb["cookies"].get("c_user", fields.get("__user", ""))
    bootstrap_req = sb.get("bootstrapReq") or fields.get("__req", "1")
    fields["__req"] = advance_req(str(bootstrap_req), 1)
    bootstrap_s = sb.get("bootstrapS") or fields.get("__s", "")
    if bootstrap_s:
        fields["__s"] = advance_s(str(bootstrap_s), 1)
    if sb.get("spinR"):
        fields["__spin_r"] = sb["spinR"]
    if sb.get("spinT"):
        fields["__spin_t"] = sb["spinT"]
    variables = json.loads(fields["variables"])
    variables["cursor"] = cursor
    variables.pop("after", None)
    fields["variables"] = json.dumps(variables, separators=(",", ":"))
    return urllib.parse.urlencode(fields)


def build_headers(artifact: dict, lsd: str) -> list[tuple[str, str]]:
    sb = artifact["sessionBundle"]
    headers: dict[str, str] = {}
    for k, v in sb.get("replayHeaders", {}).items():
        if k.lower() != "cookie":
            headers[k] = v
    for k, v in artifact["postTemplateRedacted"].get("headers", {}).items():
        if v != "REDACTED" and k.lower() != "cookie":
            headers.setdefault(k, v)
    headers["x-fb-lsd"] = lsd
    headers.setdefault("x-fb-friendly-name", artifact["friendlyName"])
    headers.setdefault("content-type", "application/x-www-form-urlencoded")
    headers.setdefault("accept", "*/*")
    headers.setdefault("origin", "https://www.facebook.com")
    headers.setdefault("referer", artifact["searchUrl"])
    return list(headers.items())


def classify(body: str) -> str:
    text = body.strip()
    for prefix in ("for (;;);", "for(;;);"):
        if text.startswith(prefix):
            text = text[len(prefix) :].strip()
    if text.startswith("<"):
        return "html (login or error page)"
    try:
        data = json.loads(text)
    except json.JSONDecodeError:
        return f"non-json ({text[:80]}…)"
    if data.get("__ar") or data.get("errorSummary"):
        return f"facebook __ar: {data.get('errorSummary', data.get('error'))}"
    errors = data.get("errors")
    if isinstance(errors, list) and errors:
        msg = errors[0].get("message", str(errors[0]))[:120]
        return f"graphql errors: {msg}"
    edges = (
        data.get("data", {})
        .get("marketplace_search", {})
        .get("feed_units", {})
        .get("edges")
    )
    if isinstance(edges, list) and edges:
        pi = (
            data.get("data", {})
            .get("marketplace_search", {})
            .get("feed_units", {})
            .get("page_info", {})
        )
        nc = pi.get("end_cursor") if isinstance(pi, dict) else None
        return f"success: {len(edges)} listings, has_next={pi.get('has_next_page') if isinstance(pi, dict) else '?'}"
    return "json ok but no listing edges (check friendly_name / variables)"


def write_curl_script(path: Path, url: str, headers: list[tuple[str, str]], body: str, cookie: str) -> None:
    lines = ["#!/usr/bin/env bash", "set -euo pipefail", f"curl -sS '{url}' \\"]
    lines.append(f"  -H 'cookie: {cookie}' \\")
    for k, v in headers:
        safe = v.replace("'", "'\"'\"'")
        lines.append(f"  -H '{k}: {safe}' \\")
    escaped = body.replace("'", "'\"'\"'")
    lines.append(f"  --data-raw '{escaped}'")
    path.write_text("\n".join(lines) + "\n")
    path.chmod(0o700)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifact", type=Path, help="bootstrap-*.json from --bootstrap-only")
    parser.add_argument(
        "--cookies",
        type=Path,
        default=Path("cookies.json"),
        help="Chrome-export cookies (default: cookies.json)",
    )
    parser.add_argument(
        "--write-curl",
        type=Path,
        default=None,
        help="Write executable curl script (gitignored; contains secrets)",
    )
    args = parser.parse_args()

    artifact = load_json(args.artifact)
    sb = artifact["sessionBundle"]
    body = build_post_body(artifact)
    headers = build_headers(artifact, sb["lsd"])
    cookie = cookie_header(args.cookies, sb.get("cookies", {}))
    url = artifact["postTemplateRedacted"]["url"]

    print(f"artifact: {args.artifact}")
    print(f"friendlyName: {artifact['friendlyName']}")
    print(f"docId: {artifact['docId']}")
    print(f"bootstrapReq: {sb.get('bootstrapReq')} -> __req in POST: {dict(urllib.parse.parse_qsl(body)).get('__req')}")
    print(f"page1ListingCount: {artifact.get('page1ListingCount')}")
    print(f"POST bytes: {len(body)}")
    print()

    if args.write_curl:
        write_curl_script(args.write_curl, url, headers, body, cookie)
        print(f"wrote {args.write_curl} (run: ./{args.write_curl.name})")
        return 0

    cmd = ["curl", "-sS", url, "-H", f"cookie: {cookie}"]
    for k, v in headers:
        cmd.extend(["-H", f"{k}: {v}"])
    cmd.extend(["--data-raw", body])
    result = subprocess.run(cmd, capture_output=True, text=True)
    if result.returncode != 0:
        print(f"curl failed: {result.stderr}", file=sys.stderr)
        return 1
    summary = classify(result.stdout)
    print(f"page-2 response: {summary}")
    if summary.startswith("success"):
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())