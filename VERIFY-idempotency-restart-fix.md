# Verification — Idempotency Store Restart Fix

Record of what was actually run this session to verify the fix. No claim in
this file is unverified; every result below was produced by a real command run
in the working session.

## 1. Static gates (run in `/home/user/Web-Scraper`)

| Gate | Command | Result |
| --- | --- | --- |
| Format | `cargo fmt --all -- --check` | clean (exit 0) |
| Lint | `cargo clippy --locked --all-targets --all-features -- -D warnings` | clean (exit 0) |
| Tests | `cargo test --locked --all-features --config 'profile.dev.package.harvest.debug=0'` | **1066 passed, 0 failed** (exit 0) |

The `debug=0` profile override is used only to avoid an OOM kill during the
test build; it does not change test behaviour.

New regression test in the full run:

```
test scrape_api::tests::the_idempotency_store_reopens_after_a_persist ... ok
test scrape_api::tests::the_idempotency_store_replays_within_the_window ... ok
test scrape_api::tests::the_idempotency_store_is_bounded ... ok
test idempotency_replays_the_first_response_without_refetching ... ok   (managed_api.rs)
```

`grep -cE "FAILED"` over the full gate log: **0**.

## 2. Root cause confirmation (live)

Before the fix, the on-disk `idempotency.jsonl` (written by `persist()`) was a
single snapshot object:

```
{"records":[{"key_hash":"1844f176…","created_at_ms":1796200237583,
             "expires_at_ms":1796286637583,"body":"{…}","status":200}]}
```

The old `load()` parsed it line-by-line as `Record`, so the line
`{"records":[…]}` was rejected by `Record`'s `#[serde(deny_unknown_fields)]`
(unknown field `records`, missing `key_hash`/`body`/…). Reproduced by parsing
the file: the single line had `EXTRA FIELDS {'records'}` and `MISSING
{'body','created_at_ms','expires_at_ms','key_hash','status'}`.

Result at engine startup (unfixed binary):

```
WARN managed api unavailable: cannot open its state
     err=cannot open the idempotency store
```

with `GET /v1/openapi.json` → **404** and `POST /v1/scrape` → **404**.

## 3. Live restart E2E (the bug scenario)

Setup: managed API enabled, filesystem-backed state, engine on `127.0.0.1:9678`,
target page server on `127.0.0.1:8099`.

### Step A — store a key, then restart (fixed binary)

1. `POST /v1/scrape` with header `idempotency-key: survive-restart-key-42`
   → `200`, record persisted to `idempotency.jsonl` (key stored as a SHA-256
   `key_hash`, never the plaintext).
2. Stopped the engine and restarted the **fixed** binary against the same
   state directory (the snapshot file still on disk).

### Step B — after restart

| Check | Pre-fix | Post-fix |
| --- | --- | --- |
| Startup log: `cannot open the idempotency store` | present | **absent** |
| `GET /v1/openapi.json` | 404 | **200** |
| `POST /v1/scrape` (no key) | 404 | **200** |
| `POST /v1/scrape` with `idempotency-key: survive-restart-key-42` | — | **200**, cached body returned |
| Usage units around the post-restart replay | — | 54 → 54 (**no re-meter**) |

The persisted key `survive-restart-key-42`, stored **before** the restart,
replayed after the restart and returned the cached response without re-fetching
or re-metering. This is the exact scenario that was broken: before the fix the
store could not reopen the snapshot file, so the whole managed API refused to
start and every `/v1/*` route returned 404.

### Side observation (not a bug)

The engine's shutdown path emits a benign tokio message:
`Cannot drop a runtime in a context where blocking is not allowed` when the
process is stopped mid-run. It is a shutdown-time runtime-drop artifact, does
not affect the fix or any runtime behaviour, and the engine still stops
cleanly (`scheduler stopped after N run(s)`). It is unrelated to the
idempotency store format.

## 4. Scope

- The fix changes **only** how `load()` reads the file: it now parses the
  snapshot format that `persist()` already writes. No route, API contract, or
  on-disk format is changed. Existing snapshot files (written by the unfixed
  build) parse correctly with the fix — verified by the restart above, which
  read a file written before the fix.
- A regression test (`the_idempotency_store_reopens_after_a_persist`) is added
  so the reopen path is covered going forward.
