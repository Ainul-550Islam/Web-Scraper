# Web-Scraper — Complete Patch Bundle

This bundle collects **all code written across every task in this session** into
one place. The source files are the authoritative versions from the live tree,
with every fix applied. No file is duplicated: where the same file was touched
by multiple fixes, the final (most-correct) version is included once.

This is a **patch bundle, not a full project**. Files that were never modified
in any task are not included (e.g. `src/engine.rs`, `src/browser/`, `src/sink.rs`,
`src/export.rs`, `src/sign.rs`). To apply, copy the `src/`, `tests/`, `docs/`,
`sdk/`, and root files over the existing project tree.

## What is included

### Source — `src/`

| File | Task / Fix | What it contains |
|------|-----------|------------------|
| `src/main.rs` | Tenancy-Shutdown Fix 1 | CLI `keys` handlers; `keys create --tenant <name>` name resolution |
| `src/dist.rs` | Tenancy-Shutdown Fix 2 | `mod tests;` declaration (restored) + distributed-mode logic |
| `src/dist/tests.rs` | Tenancy-Shutdown Fix 2 | 8 unit tests for dist pure functions (restored bundle file) |
| `src/scrape_api.rs` | Tenancy-Shutdown Fix 3 / Prompt03 | Managed-API app; `AppInner` Drop → clean shutdown |
| `src/tenancy/store.rs` | Tenancy-Shutdown Fix 1 | `get_tenant_by_name()`; name-idempotent `new_tenant` |
| `src/tenancy/tests.rs` | Tenancy-Shutdown Fix 1 | Regression test `new_tenant_is_idempotent_by_name` |
| `src/admin.rs` | Admin-Route-Fixes | Admin route handlers |
| `src/scrape_api/handlers.rs` | Admin-Route-Fixes / Prompt03 | Route handler bodies |
| `src/scrape_api/idempotency.rs` | Idempotency-Restart-Fix | Idempotency cache with restart persistence |
| `src/scrape_api/tests.rs` | Idempotency-Restart-Fix | Idempotency tests |
| `src/config.rs` | Prompt03 | Config schema (`SinkCfg`, `Job`, webhook bounds, migrate) |
| `src/scrape_api/crawl.rs` | Prompt03 | Managed crawl route |
| `src/scrape_api/crawl/tests.rs` | Prompt03 | Crawl tests |
| `src/scrape_api/jobs.rs` | Prompt03 | Job queue handlers |
| `src/scrape_api/models.rs` | Prompt03 | API models |
| `src/scrape_api/openapi.rs` | Prompt03 | OpenAPI spec generation |
| `src/scrape_api/pricing.rs` | Prompt03 | Pricing logic |
| `src/scrape_api/validate.rs` | Prompt03 | Request validation |

### Tests — `tests/`

| File | Task | What it contains |
|------|------|------------------|
| `tests/managed_crawl.rs` | Prompt03 | Managed crawl integration tests |
| `tests/route_contract.rs` | Prompt03 | Route contract tests |
| `tests/tenancy_security.rs` | Prompt03 | Tenancy security tests |
| `tests/browser_real.rs` | Prompt02 | Real-browser tests |
| `tests/repo_integrity.rs` | Packaging | `every_module_with_a_dir_has_tests` gate + structural checks |

### Docs — `docs/`

| File | Task |
|------|------|
| `docs/capability-matrix.md` | Prompt02 / Packaging |
| `docs/release-status.md` | Prompt04 / Packaging |
| `docs/sdk.md` | Prompt02 / Packaging |
| `docs/codebase-map.md` | Packaging |
| `docs/verification.md` | Prompt04 |
| `docs/api/26-managed-scrape-api.md` | Prompt03 |
| `docs/api/27-managed-crawl-api.md` | Prompt03 |
| `docs/openapi.json` | Prompt03 |

### SDK — `sdk/`

| File | Task |
|------|------|
| `sdk/README.md` | Prompt02 / Packaging |
| `sdk/python/pyproject.toml` | Prompt02 / Packaging |
| `sdk/typescript/package.json` | Prompt02 / Packaging |
| `sdk/typescript/tsconfig.json` | Prompt02 / Packaging |

### Root

| File | Task |
|------|------|
| `Cargo.toml` | Prompt03 / Packaging |
| `config.example.json` | Prompt03 |
| `CHANGELOG.md` | Prompt02 / Prompt03 / Prompt04 |

### Per-fix verification reports — `VERIFY-*.md`

| File | Fix |
|------|-----|
| `VERIFY-tenancy-shutdown-fixes.md` | Tenancy idempotency + shutdown panic + dist test gate |
| `VERIFY-admin-body-fix.md` | Admin route body handling |
| `VERIFY-idempotency-restart-fix.md` | Idempotency restart persistence |

## Verified gates (all green on the delivered tree)

- `cargo fmt --check` → clean
- `cargo clippy --all-features --all-targets -D warnings` → 0 warnings, 0 errors
- `cargo test --all-features -j 1` → all suites green
- `cargo test --test repo_integrity` → 5/5 (incl. `every_module_with_a_dir_has_tests`)
- dist unit tests → 8/8 (standalone execution)
- Redis distributed mode (live) → single-worker + multi-worker, 3/3, no dead-letters
- Sink 8095 / Webhook 8098 delivery (live) → 3/3 each
- Tenancy idempotency + resolution (live) → PASS
- Shutdown panic (live) → SIGTERM clean exit, 0 panics
- Export/attest chain → verify PASS, tamper FAIL

## How to apply

```
# From this bundle root, copy the changed directories over the project:
cp -r src/*        <project>/src/
cp -r tests/*      <project>/tests/
cp -r docs/*       <project>/docs/
cp -r sdk/*        <project>/sdk/
cp Cargo.toml CHANGELOG.md config.example.json <project>/
```

Files here are the authoritative post-fix versions; overwriting the target tree
with them applies all fixes at once.
