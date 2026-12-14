# Release status — 0.10.0

Plain-language state of this codebase for evaluation purposes. No badges, no
marketing numbers: everything here points at a command you can run.

## What ships

- Rust 2021 crate `harvest` (engine + CLI, single binary), version
  `0.10.0` in `Cargo.toml`/`Cargo.lock`, printed by `harvest --version`.
- React console in `web/` (Vite + TS, strict), served standalone via
  `npm run build && npm run preview` (or any static host); the binary also
  ships a tiny built-in status dashboard at `GET /` (single file, separate
  from the React console).
- Documentation set: README, `docs/api/` (26 files), `docs/pages/`
  (27 files incl. the index), `docs/modules/` (58 files), operational guides
  (search-operations, artifact-integrity, policy-model, health-and-lifecycle,
  bounded-primitives), ADRs, this status, capability matrix, codebase map.
- Deterministic loopback demo: `demo/server.py` + `examples/config.basic.json`.
- CI (GitHub Actions): fmt, clippy `-D`, full test matrix incl. Redis +
  Postgres services, feature-combo builds, web suite + build + smoke +
  buyer E2E, release build + CLI smoke incl. attestation fail-closed check.

## Verification status

The engine and console suites report their own counts; run the commands and
read the output. No test count is reproduced here, because a hard-coded
number is stale the moment a test is added or removed.

| claim | how you confirm |
|---|---|
| engine tests | `cargo test --all-targets --all-features` — the suite prints its own pass/skip counts; live-service opt-in details in [testing.md](testing.md) |
| console unit/contract | `cd web && npm test` (jsdom, fixture-backed) |
| console static gates | `npm run typecheck && npm run lint` |
| built app + live API | `npm run build && npm run smoke` |
| full buyer flow | `npm run e2e:buyer` |
| SDK types are current | `make sdk-check` (`python3 tools/gen_sdk_types.py --check`) |
| SDK suites | `cd sdk/python && python3 -m pytest` and `cd sdk/typescript && npm test` |
| docs integrity | `make links` (`tools/check_links.py .`) — exits non-zero on the first broken link |
| package contents | `cargo package --locked --allow-dirty --list` (include list is explicit in Cargo.toml) |
| Docker/Compose deployment | engine and console images build; all four Compose services start healthy; API auth, Prometheus scrape, Grafana datasource/dashboard verified locally |
| CI + local verification harness | what each CI job proves (and does not), plus `make verify-local` writing raw evidence — see [verification.md](verification.md) |

## Known limits (not gaps in docs — deliberate scope)

- Attestation is HMAC (shared-key) only; no asymmetric signing yet.
- The admin API is read-only except `/alerts/ack`, `/ops/note` and the four
  control-plane mutations (`POST /control/{crawl,export,ai}`,
  `POST /control/jobs/:id/cancel`). Everything else is 405 with an
  explanation, by design, enforced by route-contract tests. The control plane
  is fail-closed on the same bearer token and reuses the engine's own crawl,
  export and AI machinery — there is no second executor.
- Postgres/Redis paths need their servers + `--features postgres|redis`.
- No Kubernetes/operator tooling; single-binary scheduler or per-host
  `worker` processes only.
- The Docker Compose stack was exercised locally using prebuilt engine/console
  images; the live smoke covered health, auth, scrape and dashboard wiring.
  This is not a production deployment. Kubernetes was not deployed, and
  external source crawling/production credentials were not exercised.

## Release engineering hygiene

- `make all` = fmt → lint → test → build → links → smoke.
- No tracked build artifacts (`git ls-files` contains no dist/ or target/).
- Fixtures are captured responses only (ADR 0004) and byte-compared; the
  test suite never edits them.
- Secrets policy: token memory-only in the browser (ADR 0006); API echoes
  redact secrets (`admin_token: null`).
