# Managed crawl API — `POST /v1/crawl` and `POST /v1/map`

Two tenant-facing endpoints that extend the managed scrape surface with
**bounded crawling** and **synchronous URL discovery**. Neither is a second
engine: both reuse the same fetch/extract/meter path a single `POST /v1/scrape`
uses, the same rate limiter, the same append-only usage ledger, the same
`JobRegistry`, and the same webhook delivery. A crawl is a *job* (accepted now,
results read later); a map is a *one-shot request* (answered inline).

* `POST /v1/crawl` — start a bounded crawl from one start URL, answer `202`
  with a job id, and read progress/results through the existing
  `GET /v1/jobs/:id`.
* `POST /v1/map` — synchronously fetch one start URL and return the discovered
  URL frontier (links, sitemap entries, `robots.txt` sitemaps) without fetching
  page bodies. Answered `200` inline.

## Authentication

Identical to every other tenant route (see the [managed scrape API](./26-managed-scrape-api.md)
for the full auth table). Both endpoints submit under the existing **`scrape`**
scope — there is no new scope:

| Endpoint | Credential | Scope required |
|---|---|---|
| `POST /v1/crawl` | `Authorization: Bearer hv_live_…` | `scrape` |
| `POST /v1/map` | `Authorization: Bearer hv_live_…` | `scrape` |

* Missing/unknown key → `401`. Revoked/expired → `401`. Suspended → `403`.
* A key without `scrape` → `403 insufficient_scope`.
* Reading/cancelling the crawl job uses the existing `jobs_read` /
  `jobs_write` scopes and the existing `GET /v1/jobs/:id` /
  `POST /v1/jobs/:id/cancel` routes.
* A job owned by another tenant is a `404`, never a `403`.

## Canonical envelope

Same as the scrape surface: every response carries `schema: 1` and the
ledger head under `chain`. Errors use the one error shape (`code`, `message`,
`details`, `retry_after_ms`). A request whose bounds exceed the key's ceiling
is rejected with `400` in the same error style as `POST /v1/scrape` — it is
**never silently clamped**.

## `POST /v1/crawl`

Start a bounded crawl. The start URL is SSRF-checked and the request's bounds
are validated **before** a job is created, so a request that would exceed the
operator's ceilings never enters the queue.

```
POST /v1/crawl
authorization: Bearer hv_live_…
content-type: application/json
idempotency-key: <optional, 8..128 of [A-Za-z0-9_-]>

{
  "url": "https://example.com/",
  "max_pages": 20,
  "max_depth": 3,
  "include": ["/articles/"],
  "exclude": ["/private/"],
  "allow_subdomains": false,
  "format": "html",
  "render": "none",
  "webhook_url": "https://…",
  "idempotency_key": "…"
}
```

**Request fields**

| Field | Type | Meaning |
|---|---|---|
| `url` | string (required) | Start URL. Must be `http`/`https` and public (SSRF-checked); must be on a domain the key may fetch. |
| `max_pages` | integer (optional) | Max pages to fetch. `1..=max_pages_ceiling`; above the ceiling → `400`. |
| `max_depth` | integer (optional) | Max link-follow depth. `0..=max_depth_ceiling`; above → `400`. |
| `include` | string[] (optional) | Keep only discovered URLs whose path contains one of these substrings. |
| `exclude` | string[] (optional) | Skip discovered URLs whose path contains one of these substrings. |
| `allow_subdomains` | boolean (optional, default `false`) | Also follow other subdomains of the start host. |
| `format` | string (optional, default `html`) | Page format passed to the shared page pipeline (`html`, `text`, `markdown`, `json`, `screenshot`). |
| `render` | string (optional, default `none`) | `none` or `browser`; passes through to the shared render path. |
| `webhook_url` | string (optional) | Notification target. Off unless the operator enabled webhooks and the host is allow-listed. |
| `idempotency_key` | string (optional) | Same semantics as `POST /v1/scrape`. |

**Response — `202 Accepted`**

The crawl is queued and runs in the background. The response is the acceptance,
not the result:

```json
{
  "schema": 1,
  "job_id": "job-req-0003769172b0ad47",
  "status": "queued",
  "estimated_units": 1,
  "idempotency_replayed": false,
  "chain": { "seq": 0, "hash": "" }
}
```

(Captured from a real run: at acceptance no page has been metered yet, so the
ledger head is still `seq: 0`, and `estimated_units` is the request-level
estimate — the real charge is metered per fetched page.)

* `job_id` — read progress and the finished result with `GET /v1/jobs/:id`.
* `estimated_units` — an estimate from the request's bounds, not a charge;
  the real charge is metered per fetched page.
* `idempotency_replayed` — `true` when this response was replayed from a stored
  idempotency record rather than queued a second time.

**Reading the job — `GET /v1/jobs/:id`**

The job record gains crawl-specific progress fields alongside the ordinary job
fields. (Captured from a real run of a 4-page, depth-1 crawl; the full record
also carries the standard `attempts`, `started_at_ms`, `finished_at_ms`,
`records`, `artifacts`, `error`, etc.):

```json
{
  "schema": 1,
  "job_id": "job-req-0003769172b0ad47",
  "status": "done",
  "kind": "crawl",
  "url": "http://127.0.0.1:40105/",
  "request_id": "req-000376925140ad44",
  "pages_fetched": 4,
  "pages_skipped": 0,
  "bytes": 271,
  "stop_reason": "frontier_drained",
  "chain": { "seq": 4, "hash": "97ae8ada…" }
}
```

* `kind` is `"crawl"` for a crawl job (the default for ordinary jobs stays
  `"scrape"`).
* `pages_fetched` / `pages_skipped` / `bytes` — metered progress. Every fetched
  page is one ledger entry, metered through the same per-page rule as a scrape;
  skips and refusals are metered like scrape refusals. The ledger head advances
  by one per fetched page.
* `stop_reason` — why the crawl stopped: `frontier_drained` (the frontier was
  exhausted), `deadline_exceeded` (the wall-clock deadline hit with pages
  pending), `page_budget_reached` (the page budget stopped it with pages
  pending), or `cancelled`.
* `status` — `queued` → `running` → `done` / `cancelled` / `error`.

**Cancel — `POST /v1/jobs/:id/cancel`**

Cancellation is cooperative and stops the crawl **between pages** — the page
already being fetched finishes, then the loop checks the cancel flag and stops.
A terminal job (`done`, `cancelled`, `error`) that is cancelled again returns
**`409`**.

### How a crawl stays safe

* **SSRF on every URL.** The start URL is checked before the job exists, and
  the crawl engine re-checks **every discovered URL** and **every redirect
  hop** through the same SSRF guard a scrape uses.
* **Same host by default.** Discovery follows links on the start host only,
  unless `allow_subdomains` is set. A link to a host outside the key's
  allowed domains is **skipped and counted** (`pages_skipped`), never fetched.
* **Robots respected by the engine.** Robots handling is the engine's own code
  path: a disallowed URL is **skipped**, never retried in a loop.
* **One engine, one ledger.** Each page is fetched through the shared managed
  scrape service, so rate limiting (rps/burst, concurrency, monthly quota,
  bytes) and metering all apply exactly as for a single scrape — there is no
  second queue, limiter, or ledger.

### Webhook

If the operator enabled webhooks and the target host is allow-listed, a crawl
finishes by delivering a crawl-shaped completion event (`crawl.completed`) with
the job id, page counts and stop reason, using the same HMAC-signed delivery as
a scheduled job. Off by default.

## `POST /v1/map`

Synchronous, bounded URL discovery from one start URL. A map fetches **only the
start URL** through the same compliance path a scrape uses, then returns the
discovered frontier it produced (links, sitemap entries, `robots.txt` sitemaps).
It is a one-shot discovery, **never** a crawl: the frontier is returned, not
followed, and no page bodies are fetched.

```
POST /v1/map
authorization: Bearer hv_live_…
content-type: application/json
idempotency-key: <optional, 8..128 of [A-Za-z0-9_-]>

{
  "url": "https://example.com/",
  "max_urls": 100,
  "max_depth": 1,
  "include": ["/articles/"],
  "exclude": ["/private/"],
  "allow_subdomains": false,
  "webhook_url": "https://…",
  "idempotency_key": "…"
}
```

**Request fields** — same semantics as the crawl fields, with `max_urls`
instead of `max_pages`:

| Field | Type | Meaning |
|---|---|---|
| `url` | string (required) | Start URL (SSRF-checked, must be an allowed domain). |
| `max_urls` | integer (optional) | Max URLs to discover. `1..=map_max_urls`; above → `400`. |
| `max_depth` | integer (optional) | Max discovery depth. `0..=max_depth_ceiling`; above → `400`. |
| `include` / `exclude` | string[] (optional) | Substring filters on discovered URL paths. |
| `allow_subdomains` | boolean (optional, default `false`) | Also surface other subdomains of the start host. |
| `webhook_url` | string (optional) | Notification target (same rules as crawl). |
| `idempotency_key` | string (optional) | Same semantics as `POST /v1/scrape`. |

**Response — `200 OK`**

(Captured from a real run over a local test origin; the frontier is the
discovered set, returned not followed.)

```json
{
  "schema": 1,
  "request_id": "req-00037fdcbac0ad14",
  "url": "http://127.0.0.1:40105/",
  "urls": ["http://127.0.0.1:40105/a", "http://127.0.0.1:40105/b", "http://127.0.0.1:40105/c"],
  "pages_fetched": 1,
  "pages_skipped": 0,
  "bytes": 94,
  "usage_units": 1,
  "cost": "0.000010 USD",
  "chain": { "seq": 5, "hash": "2d9a84eb…" }
}
```

* `urls` — the discovered, bounded frontier (never followed).
* `pages_fetched` is the single compliance fetch of the start URL;
  `pages_skipped` counts URLs dropped by the bounds/filters.
* A map is one discovery fetch, charged as **one unit** through the shared
  pricing table.
* The same safety rules apply: the start URL is SSRF-checked, the same host is
  the default, out-of-domain URLs are skipped and counted, and robots is
  respected through the engine's own path.

## Errors

| Status | `code` | When |
|---|---|---|
| `400` | `invalid_request` | Malformed body, missing `url`, or bounds that are out of range. |
| `400` | `url_rejected` | Start URL is not `http`/`https`, not public, or otherwise SSRF-rejected. |
| `400` | `bound_exceeded` | A requested bound (`max_pages`, `max_depth`, `max_urls`) exceeds the operator's ceiling for the key. |
| `401` | `missing_api_key` / `invalid_api_key` / `revoked_key` / `expired_key` | Auth failures. |
| `403` | `insufficient_scope` / `suspended_key` / `domain_not_allowed` / `jobs_disabled` | No `scrape` scope; key suspended; start host not in the key's allowed domains; crawl jobs disabled on the deployment. |
| `404` | — | Job not found **for this tenant** (also used for a cross-tenant read/cancel). |
| `409` | — | Cancelling a crawl job that has already reached a terminal state. |
| `429` | `rate_limited` / `quota_exceeded` / `concurrency_limited` | Rate, concurrency, or monthly-quota refusal, metered like a scrape refusal. |
| `500` | `internal_error` | The job could not be created or the run failed internally. |

The error body is the standard envelope. (Captured from a real run that asked
for a `max_pages` above the key ceiling — rejected, never clamped:)

```json
{
  "schema": 1,
  "error": {
    "code": "bound_exceeded",
    "message": "max_pages must be in 1..=1000 (got 1000001)",
    "details": null,
    "retry_after_ms": null
  }
}
```
