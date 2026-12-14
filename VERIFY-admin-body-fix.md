# Verification record — admin HTTP route bugs (discovered via live E2E)

**Status:** Two bugs found during post-delivery live verification, both fixed
in the working repo, all gates green. **Not part of the Prompt 02
deliverable** (see "Scope" below).

Both bugs share one root pattern: the `managed_api` tests exercise the admin
**store** directly (in-process), never the HTTP admin route bodies/paths, so
the HTTP surfaces of these routes were untested.

## Bug 1 — admin POST routes never read their body
**Symptom:** `POST /v1/admin/tenants {"name":...}` returned
`{"error":{"code":"invalid_request","message":"name is required"}}`;
`POST /v1/admin/keys {"tenant_id":...}` returned `"tenant_id is required"`,
even with a valid JSON body + correct `Content-Type`.

**Root cause:** In `src/admin.rs`, `handle()` reads a request body only for
POST routes listed in `control_body_limit()`. That table listed the customer
mutation routes but **omitted** `/v1/admin/tenants` and `/v1/admin/keys`, so
those POSTs fell through to the generic `/v1/*` arm that reads **no body** →
`Head.body` empty → `parse_json` returned `{}` → the handlers' `name` /
`tenant_id` checks always failed. Tests missed it because they create
tenants/keys via `store.create_key(...)` directly.

**Fix** (`src/admin.rs`, `control_body_limit()`): added the two routes to the
existing body-reading table (bounded at `max_request_bytes`, like the other
`/v1` POSTs). No new route, no contract change.

## Bug 2 — rotate/revoke/suspend always 404 (id extraction)
**Symptom:** `POST /v1/admin/keys/<id>/rotate` (and `/revoke`, `/suspend`)
returned `404 not_found` with `key id must look like \`key_<hex>\` (got
\`keys/<id>\`)`.

**Root cause:** `admin_dispatch` matches on `head.rest()` — the path after
`/v1/admin/` — so for rotate the `key` arg is `keys/<id>/rotate`.
`admin_rotate_key`/`admin_revoke_key`/`admin_suspend_key` did
`key.strip_suffix("/<action>")`, which left the `keys/` prefix in the id, so
the store's id-format validation always rejected it. Tests missed it because
`key_rotation_...` calls `w.store.rotate_key(...)` directly (in-process),
never over HTTP.

**Fix** (`src/scrape_api/handlers.rs`, three handlers): after stripping the
action, also `.trim_start_matches("keys/")` to recover the bare key id.
Restores the documented behavior in `docs/pages/api-keys.md` (rotate → 200
with new key, suspend/revoke → 200 with updated key). These routes
deliberately take **no body** (`require_empty_body`), so they remain correctly
absent from `control_body_limit`.

**Note (non-defect):** because these routes don't read a body, the
`require_empty_body` guard is inert — a client-sent body is silently ignored
and the mutation still succeeds. This is tolerant, functionally-correct
behavior (the documented 200 outcome is satisfied); the guard is left in place
as a defensive marker.

## Audit coverage — rest of the HTTP surface (no further bugs)
After fixing the two `/v1/admin/*` bugs, the rest of the HTTP route surface was
audited for the same "tested in-process, broken over HTTP" gap class:

- **Control routes** (`/control/jobs/:id`, `/control/jobs/:id/cancel`,
  `/control/artifacts/:id`, `/artifacts/:id`, `/artifacts/:id/verify`):
  extraction uses the correct `path_id(route, prefix, suffix)` helper
  (strip prefix then suffix), and they are **exercised over HTTP** in
  `tests/control_plane.rs`, `tests/remote_crawl.rs`,
  `tests/artifact_download.rs`, `tests/remote_export.rs` → no bug.
- **Customer `/v1/*` routes** (`/v1/scrape`, `/v1/crawl`, `/v1/map`,
  `/v1/jobs`, `/v1/jobs/:id/cancel`): exercised over HTTP in
  `tests/managed_api.rs` (POST `/v1/scrape` with body; job-cancel conflict)
  → covered.

The two `/v1/admin/*` bugs were the only instances of the gap.

## Evidence (all run this session, post-fix)
- `cargo fmt --all -- --check` → clean
- `cargo clippy --locked --all-targets --all-features -- -D warnings` → exit 0
- `cargo test --locked --all-features --config 'profile.dev.package.harvest.debug=0'`
  → **exit 0**, all binaries 0 failed (incl. `managed_api` 18/18), run after
  **both** fixes
- Live E2E (real `harvest serve` engine + real Python `HarvestClient`):
  - tenant + key created over HTTP ✓
  - `client.scrape()` returned the page; marker `HARVEST-SDK-E2E-MARKER` present ✓
  - `client.usage()` read the scrape back from the append-only ledger
    (1 request, 1 unit, `ledger_head` seq 1 + hash) ✓
- Live key-mutation routes (after Bug 2 fix):
  - rotate → 200, new `api_key` + new active `key.id` ✓
  - suspend → 200, `key.status: suspended` ✓
  - revoke → 200, `key.status: revoked` ✓
- Edge cases (live): malformed JSON to admin POST → `400 invalid_json`;
  empty body → `400 "name is required"` ✓

## Scope
The Prompt 02 deliverable `Web-Scraper-Prompt02.zip` (25 files, SHA
`7e0c4c20df483595a1e75cd4d41592eaea06162be53df6740f71bec647c4a25a`) contains
**no `src/` entries** — it is the "new and changed files" artifact (SDKs,
docs, Makefile, CI, tests/tools). `src/admin.rs` and
`src/scrape_api/handlers.rs` are core engine source and were never part of
that deliverable, so these fixes do **not** alter the delivered zip. They live
only in the working repo `/home/user/Web-Scraper`.
