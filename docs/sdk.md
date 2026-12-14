# Client SDKs

Thin, dependency-free clients for the **Harvest managed scrape API** (`/v1/*`) —
the API-key-authenticated surface served by the engine and published in
[`docs/openapi.json`](openapi.json). The contract, the auth rules and the
error envelopes are the engine's; these clients are a typed convenience over
them, not a second definition of any of it.

| SDK | Package | Runtime | Runtime dependencies |
|---|---|---|---|
| Python | `harvest-client` | Python ≥ 3.9 | none (standard library only) |
| TypeScript | `harvest-client` | Node ≥ 18 (global `fetch`) | none |

Both expose the same surface and behaviour. Install from this repo:

```bash
pip install ./sdk/python
npm install ./sdk/typescript
```

## Authentication

Every `/v1/*` call needs a tenant api key (prefixed `hv1_`, stored by the
engine only as a SHA-256 digest and shown once at creation). Both header
forms are accepted, so a client can use whichever its HTTP layer prefers:

| Style | Header sent |
|---|---|
| `bearer` (default) | `Authorization: Bearer hv1_…` |
| `x-api-key` | `X-API-Key: hv1_…` |

```python
from harvest_client import HarvestClient

client = HarvestClient("https://api.example.test", "hv1_...", auth_style="x-api-key")
```

```ts
import { HarvestClient } from "harvest-client";

const client = new HarvestClient("https://api.example.test", "hv1_...", {
  authStyle: "x-api-key",
});
```

The key is held in memory only. It is never written to a log line, an
exception message, or a URL. A refusal never echoes the presented key.

## Methods

| Method | Endpoint | Notes |
|---|---|---|
| `scrape(url, …)` | `POST /v1/scrape` | one URL → body / extracted / records / screenshot |
| `submit_job(url, …)` / `submitJob` | `POST /v1/jobs` | queues a bounded job (`202`) |
| `list_jobs(limit)` / `listJobs` | `GET /v1/jobs` | this tenant's pending jobs |
| `get_job(id)` / `getJob` | `GET /v1/jobs/:id` | one job, with its finished scrape |
| `cancel_job(id)` / `cancelJob` | `POST /v1/jobs/:id/cancel` | `409` once the job is terminal |
| `usage(…)` | `GET /v1/usage` | per-key / per-day / total metering |
| `openapi()` | `GET /v1/openapi.json` | the published document |

`scrape` accepts the request fields from the contract: `format`
(`html|text|markdown|json|screenshot`), `render` (`none|browser`),
`proxy_region`, `session_key`, `extract`, `screenshot`, `wait` and
`webhook_url`.

```python
scrape = client.scrape(
    "https://example.test/page",
    format="markdown",
    render="none",
    idempotency_key="my-key-1",
)
```

```ts
const scrape = await client.scrape("https://example.test/page", {
  format: "markdown",
  render: "none",
  idempotencyKey: "my-key-1",
});
```

## Idempotency

`POST /v1/scrape` and `POST /v1/jobs` accept an idempotency key. Within the
server's retention window a repeat of the same key returns the **stored**
response instead of re-running — and re-charging — the request.

The key is sent two ways: as the `idempotency-key` header and as the
`idempotency_key` body field. Pass it once:

```python
client.scrape(url, idempotency_key="order-42")
client.submit_job(url, idempotency_key="order-42")
```

```ts
await client.scrape(url, { idempotencyKey: "order-42" });
await client.submitJob(url, { idempotencyKey: "order-42" });
```

`submit_job`/`submitJob` defaults the job schedule to a single run
(`{"interval_minutes": 0, "repeat": 1}`); pass `schedule` to change it.

## Error types

A refusal is always a JSON envelope:

```json
{ "schema": 1, "error": { "code": "…", "message": "…", "retry_after_ms": null } }
```

Both clients map the envelope to a typed error, all subclasses of
`HarvestError` (`HarvestError` in TypeScript). The mapping follows the status
codes and stable codes the engine emits in `src/scrape_api/handlers.rs`:

| Status | Class | Typical `code` |
|---|---|---|
| 400 / 413 | `ValidationFailed` | `invalid_request`, `invalid_url`, `invalid_json`, `request_too_large`, `url_rejected` |
| 401 | `Unauthorized` | `missing_api_key`, `unauthorized` |
| 403 | `Forbidden` | `forbidden`, `domain_not_allowed`, `jobs_disabled`, `robots_disallowed` |
| 404 | `NotFound` | `not_found` |
| 409 | `Conflict` | `job_not_cancellable` (terminal-job cancel), `too_many_keys` |
| 429 | `RateLimited` | `rate_limited`, `concurrency_limited` |
| 429 | `QuotaExceeded` | `quota_exhausted` |
| 5xx | `ServerError` | `internal_error`, `ledger_unreadable` |

```python
from harvest_client import HarvestClient, Conflict

try:
    client.cancel_job("job-1")
except Conflict as exc:
    print(exc.status, exc.code)   # 409 job_not_cancellable
```

```ts
import { HarvestClient, Conflict } from "harvest-client";

try {
  await client.cancelJob("job-1");
} catch (error) {
  if (error instanceof Conflict) {
    console.log(error.status, error.code); // 409 job_not_cancellable
  }
}
```

A `RateLimited`/`QuotaExceeded` carries `retry_after` (seconds), taken from
the `Retry-After` header or the body's `retry_after_ms`.

## Retry behaviour

Exactly **one bounded retry on `429`**, and it honours `Retry-After`:

- if the response carries a `Retry-After` header (delta-seconds or an HTTP
  date), the client waits that long (capped at 30 s) before retrying;
- otherwise it uses the body's `retry_after_ms`;
- if neither is present, the `429` is raised without retrying.

A `429` is refused **before any work happens** (the rate-limit and quota
checks run ahead of the fetch), so retrying it cannot double-charge or
double-fetch. No other status is retried automatically.

## Types are generated

The wire models are not hand-written. `tools/gen_sdk_types.py` reads
`docs/openapi.json` and regenerates both type surfaces from it, so a contract
change cannot leave a client typing the old shape:

```bash
python3 tools/gen_sdk_types.py            # rewrite sdk/python/.../models.py and sdk/typescript/src/types.ts
python3 tools/gen_sdk_types.py --check    # exit non-zero if the committed files drift
```

Both generated files carry a `generated, do not edit` header. `make sdk-check`
runs the drift check and `make sdk-test` runs both SDK test suites; CI runs
both.

## Testing

`sdk/python/tests/test_client.py` and `sdk/typescript/test/client.test.ts`
drive the client against a local `http.server` / Node HTTP fake that returns
the real response envelopes from `tests/managed_api.rs`. They cover auth
header selection, the idempotency header, the bounded `429` retry, `409`
mapping, and the guarantee that the api key never reaches an exception.

```bash
cd sdk/python && python3 -m pytest
cd sdk/typescript && npm test        # vitest
```
