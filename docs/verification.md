# Verification harness

How this repository produces **proof** that its claims hold, from real runs
rather than hand-written reports. Two layers:

- **CI workflows** (`.github/workflows/`) run automatically and continuously.
- **`make verify-local`** runs the same gates on your machine and writes raw,
  unfiltered evidence you can read yourself.

Nothing in this document states a result. Every claim is a command you can
run; the numbers, if any, come from the run output, never from this file.

## What each CI workflow proves — and what it does not

### `.github/workflows/ci.yml` — main pipeline (runs on push/PR)

Existing jobs (unchanged): `fmt`, `web`, `clippy`, `test-default`,
`test-all`, `features`, `sdk`, `release`, `security`.

**Proves**

- Formatting, clippy (`-D warnings`), the default-feature and all-feature
  test suites, each optional feature in isolation, the web console's
  typecheck/lint/test/build, the client SDKs, the release build + CLI smoke,
  and the Rust advisory audit.
- `test-all` runs the live Redis + Postgres suite against real services
  (redis on `127.0.0.1:6399`, postgres on `127.0.0.1:5432`,
  `harvest`/`harvest`/`harvest`).

**New jobs**

- **`docker`** — lints the `Dockerfile` with `hadolint` (config in
  `.hadolint.yaml`), then proves the shipped container image builds and the
  binary inside it runs (`--version`) and the container's `HEALTHCHECK`
  reports healthy. It does **not** push the image to a registry or exercise a
  production deployment.
- **`k8s`** — proves every `deploy/k8s/*.yaml` is a valid Kubernetes object
  against the live schema (`kubeconform -strict`). It does **not** apply the
  manifests to a cluster, test rollout, scheduling, or service discovery.
- **`tls-services`** — proves the TLS-gated hardening tests
  (`src/hardening_tests.rs`) pass against **TLS-only** Redis and Postgres.
  `tools/ci/tls_services.sh` generates a throwaway CA + server certificate at
  run time (never committed), points `SSL_CERT_FILE` at the CA, and prints
  the exact env vars the gated tests consume. It proves the engine verifies
  the server certificate against a trusted CA and rejects a wrong hostname.
  The emitted Postgres DSN uses `sslmode=require` (not `verify-full`):
  tokio-postgres 0.7.x's DSN parser accepts only `disable|prefer|require`
  and rejects `verify-full` as an invalid value, while the rustls backend
  still verifies the cert chain against `SSL_CERT_FILE` and the hostname
  regardless of mode — so `require` is equivalent here and is what the
  gated test expects.
  It does **not** test a production CA, mTLS client certs, or a real
  certificate authority.

**Does not prove (main pipeline)**

- Cross-platform (Windows/macOS) builds and runtime — see `portability.yml`.
- Release binary publishing — see `release.yml`.
- Real production Redis/Postgres credentials, replication, or failover.
- Real-browser (Chromium) automation; web tests run in jsdom.

### `.github/workflows/portability.yml` — cross-platform (scheduled + manual)

**Proves** — on `windows-latest` and `macos-latest`, with `fail-fast: false`:
`cargo build --release`, `cargo test --all-targets` (default features),
`./target/release/harvest --version`, and
`harvest validate --config config.example.json`.

**Does not prove**

- It runs on a schedule and on demand, **not** on every push, so a Windows/macOS
  regression is caught weekly rather than immediately.
- Platform-specific filesystem behavior (symlink/reparse-point races) is only
  partially covered by the shared suite; it is not a full OS-specific audit.
- It does not publish binaries — see `release.yml`.

This is a **separate workflow** on purpose: a cross-platform failure must not
turn the main `ci.yml` pipeline red.

### `.github/workflows/release.yml` — release binaries (on `v*` tags)

**Proves** — when a `v*` tag is pushed, release binaries build for
`x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `aarch64-apple-darwin`,
and `x86_64-apple-darwin`; each is packaged with `LICENSE`, `README.md`, and
`config.example.json` as `.tar.gz`/`.zip`; a `SHA256SUMS` file is generated and
uploaded alongside the archives to the GitHub Release.

**Does not prove**

- It does not run the full test suite (that is `ci.yml`'s job); it builds and
  packages from the already-tested tree.
- It does not sign or attest the binaries; attestation is a separate concern.
- This is the **only** job anywhere with `contents: write` permission.

## Local verification with `make verify-local`

Runs the real gates on your machine and writes raw evidence:

```bash
make verify-local
```

This calls `tools/verify_local.sh`, which:

1. Records `git rev-parse HEAD`, the UTC date, OS, and `rustc`/`cargo`/`node`/
   `npm`/`docker` versions.
2. Starts **plain** Redis + Postgres via `ops/docker-compose.verify.yml`
   (same ports/credentials as CI: `6399`, `5432`, `harvest`/`harvest`) **and**
   **TLS-only** Redis + Postgres via `tools/ci/tls_services.sh` (on distinct
   ports so they never collide).
3. Runs, capturing the **raw stdout+stderr** of each step:
   `cargo fmt --check`, `cargo clippy -D warnings`,
   `cargo build --release`, `cargo test --all-targets --all-features` (with
   the live-service env vars, plain and TLS), web `typecheck`/`lint`/`test`/
   `build`, `npm run e2e:buyer`, `hadolint Dockerfile` (when installed),
   `docker build`, and `docker run --version`.
4. Tears the services down on exit.
5. Exits **non-zero** if any step failed.

Prerequisites: `git`, `cargo`, `node`, `npm`, `docker` (with the Compose v2
plugin), and `openssl`.

## Reading the evidence folder

All evidence is written to:

```
evidence/verification-<UTC date>/
```

(If a run already exists for that UTC date, a `-HHMMSS` suffix is added.)

Inside:

- `env-info.txt` — the recorded revision, date, OS, and toolchain versions.
- `<step>.log` — one file per step, containing the **verbatim** stdout+stderr
  of that step plus a start/exit marker. Output is never filtered or edited.
- `exit-codes.tsv` — a two-column table (`step<TAB>exit_code`) for every step.
- `tls-services.env` — the exact env vars the TLS services printed.
- `compose-up.log`, `tls-up.log` — service startup logs.

A step's `exit_code` of `0` means it succeeded; anything else is a failure.
The script's final exit code is non-zero if **any** recorded step failed.

## Things still unproven by any automation

Copied from `REVIEW_BN.md` and `docs/release-status.md`. These are limits of
the automated harness, not gaps in the documentation — they require a
production or manual environment.

1. **Live production Redis/Postgres integration** with real database/queue
   credentials, replication, and failover. CI uses throwaway test services.
2. **Production TLS** with a real certificate authority, mTLS client
   certificates, certificate rotation, and a real private CA. CI uses a
   throwaway self-signed CA generated at run time.
3. **A real Kubernetes cluster** — manifests are schema-validated, not
   applied. Rollout, scheduling, service discovery, and ingress behavior in a
   live cluster are untested.
4. **Real browser (Chromium) automation.** Web tests run in jsdom; the buyer
   E2E exercises the HTTP/API/CLI path, not a real end-user browser.
5. **Real source sites, proxy fleets, and production DNS/firewall behavior.**
   Tests use deterministic loopback mock sites.
6. **Total process RSS cap.** `max_response_bytes` and the concurrency product
   bound response-body budget; DOM/parser and other runtime allocations are
   not included in that cap.
7. **Backup/restore, persistent volume quota, and rollout/rollback** procedures.
8. **Attestation** is HMAC (shared-key) only; no asymmetric signing is
   automated.

These limits are deliberate scope, documented so a buyer knows exactly where
automated proof ends.
