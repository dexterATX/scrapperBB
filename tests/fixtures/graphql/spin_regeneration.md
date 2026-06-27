# Spin / request field regeneration (pages 2–3)

Documented algorithm for harvest replay (PR5). Fixture uses redacted placeholders only.

## Fields

| Field | Bootstrap (page 1) | Page 2 | Page 3 |
|-------|-------------------|--------|--------|
| `__req` | `1` (from POST) | increment: `2` | `3` |
| `__s` | `REDACTED` (seed) | new session fragment per FB pattern | new |
| `__hsi` | `REDACTED` | prefer prior response `extensions` if present | same |
| `__rev` | `REDACTED` | prefer prior response | same |
| `__spin_r` | `REDACTED_SPIN_R` (page 1 body) | parse from page 2 response `extensions.__spin_r` | from page 3 response |
| `__spin_t` | `REDACTED_SPIN_T` | parse from page 2 response `extensions.__spin_t` | from page 3 response |

## Worked example (fixture chain)

1. **Page 1 (bootstrap):** Capture yields `__spin_r=REDACTED_SPIN_R`, `__spin_t=REDACTED_SPIN_T`, `end_cursor=REDACTED_CURSOR_PAGE1`.
2. **Page 2 POST:** Set `__req=2`, `variables.cursor=REDACTED_CURSOR_PAGE1`, `__spin_r/t` from page 1 response extensions (or regenerated per live FB).
3. **Page 2 response:** Suppose body contains `extensions.__spin_r=REDACTED_SPIN_R_P2` and `end_cursor=REDACTED_CURSOR_PAGE2`.
4. **Page 3 POST:** Set `__req=3`, `variables.cursor=REDACTED_CURSOR_PAGE2`, `__spin_r=REDACTED_SPIN_R_P2`, `__spin_t` from page 2 extensions.

Harvest must fail (exit 3) if `__spin_r` / `__spin_t` are missing after page 1 when extensions omit them on a live response.