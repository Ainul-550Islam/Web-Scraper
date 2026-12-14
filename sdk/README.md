# Harvest client SDKs

Two thin, dependency-free clients for the **Harvest managed scrape API**
(`/v1/*`) — the API-key-authenticated surface documented in
[`docs/openapi.json`](../docs/openapi.json) and
[`docs/api/26-managed-scrape-api.md`](../docs/api/26-managed-scrape-api.md).

Both clients implement the same surface and behaviour:

- `scrape`, `submit_job`/`submitJob`, `list_jobs`/`listJobs`,
  `get_job`/`getJob`, `cancel_job`/`cancelJob`, `usage`, `openapi`
- two auth header styles: `Authorization: Bearer <key>` (default) and
  `X-API-Key: <key>`
- an `idempotency_key`/`idempotencyKey` on scrape and job submission, sent as
  the `idempotency-key` header and in the body
- one bounded retry on `429`, honouring `Retry-After`
- typed errors (`Unauthorized`, `Forbidden`, `NotFound`, `Conflict`,
  `RateLimited`, `QuotaExceeded`, `ValidationFailed`, `ServerError`)

The api key is held in memory only and never appears in an exception message,
a log line, or a URL.

## Python — `harvest-client`

Requires Python **3.9+**. No runtime dependencies (standard library only).

```bash
pip install ./sdk/python          # or add sdk/python to your path
```

```python
from harvest_client import HarvestClient

client = HarvestClient("https://api.example.test", "hv1_...")  # bearer by default
client = HarvestClient("https://api.example.test", "hv1_...", auth_style="x-api-key")

scrape = client.scrape("https://example.test/page", format="markdown",
                       idempotency_key="my-key-1")
job = client.submit_job("https://example.test/page",
                        schedule={"interval_minutes": 10, "repeat": 3})
```

## TypeScript — `harvest-client`

ESM, no runtime dependencies (uses the global `fetch`). Requires Node 18+.

```bash
npm install ./sdk/typescript
```

```ts
import { HarvestClient } from "harvest-client";

const client = new HarvestClient("https://api.example.test", "hv1_...");
const scrape = await client.scrape("https://example.test/page", {
  format: "markdown",
  idempotencyKey: "my-key-1",
});
const job = await client.submitJob("https://example.test/page", {
  schedule: { interval_minutes: 10, repeat: 3 },
});
```

## Types are generated

The wire models (`sdk/python/harvest_client/models.py`,
`sdk/typescript/src/types.ts`) are **not** hand-written. They are generated
from `docs/openapi.json` by `tools/gen_sdk_types.py`, which is the single
source of truth:

```bash
python3 tools/gen_sdk_types.py            # regenerate both files
python3 tools/gen_sdk_types.py --check    # fail if the committed files drift
```

`make sdk-check` runs the drift check; `make sdk-test` runs both test suites.

Full install/usage, auth options, idempotency, error mapping and retry
behaviour: **[docs/sdk.md](../docs/sdk.md)**.
