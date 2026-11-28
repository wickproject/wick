# wick-releases Worker

Cloudflare Worker backing `releases.getwick.dev`. Handles:

- **Release distribution** — signed downloads of prebuilt binaries from R2.
- **Usage telemetry ingest**, stored in the D1 database `wick-telemetry`:
  - `POST /ping` (legacy) — daily usage pings + failure reports.
  - `POST /v1/events` — per-fetch telemetry `{host, strategy, ok, status, timing_ms, …}`.
  - `POST /v1/feedback` — capability requests agents send through the `wick_request_capability` MCP tool.
- **Public stats** — `GET /v1/stats/summary` aggregates 7 days of events from D1. Cached 15 min in the Cloudflare edge cache (per location).
- **Legacy analytics dashboard** — `GET /analytics/:key` (daily ping totals from D1, auth-gated).

Everything here runs on Workers Free. Telemetry used to live in KV, whose free tier allows only 1,000 writes a day, and every fetch cost a write. D1's free tier allows 100,000 rows written and 5 million rows read a day, and its upserts never lose a concurrent increment.

## Development

```bash
cd worker
npx wrangler d1 migrations apply wick-telemetry --local   # once, for local D1
npx wrangler dev            # local preview
npx wrangler tail           # live logs from the deployed worker
```

## Deployment

```bash
npx wrangler d1 migrations apply wick-telemetry --remote   # when migrations/ changes
npx wrangler deploy
```

### One-time setup

Bindings declared in `wrangler.toml`:

- `RELEASES` — R2 bucket `wick-releases`
- `TELEMETRY` — D1 database `wick-telemetry` (schema in `migrations/`, data access in `src/telemetry.js`)
- `SUBSCRIPTIONS` — KV namespace for curated site rules and legacy Pro keys. Old telemetry keys (`evt:`, `ping:`, `pingc:`, `errors:`, `errorlog:`, `fb:`, `stats:`) expire on their TTLs.
- `FEEDBACK_LIMITER` — rate-limit binding, 5 feedback posts per minute per caller IP, counted separately at each Cloudflare location and approximate (kept in memory by Cloudflare, never stored). Optional: without it the endpoint relies on the daily cap alone.

A daily cron (`[triggers]` in `wrangler.toml`, `scheduled()` in `src/index.js`) deletes telemetry past retention: 30 days for events and feedback, 90 days for pings and failure reports.

Moving history out of KV (once, after deploying the D1 worker). The SQL's opening `INSERT INTO backfill_runs` records the run, so executing it again fails at that statement instead of double-counting; if a run fails partway, check what landed before retrying:

```bash
node scripts/backfill-kv-to-d1.mjs > /tmp/backfill.sql
npx wrangler d1 execute wick-telemetry --remote --file /tmp/backfill.sql
```

Secrets (set via `wrangler secret put`):

- `API_KEYS` — JSON object of Pro customer keys (legacy, kept for existing customers).

No additional secrets needed for the telemetry endpoints.

## Telemetry schema

`POST /v1/events` accepts JSON:

```json
{
  "host": "nytimes.com",
  "strategy": "cef",
  "escalated_from": "cronet",
  "ok": true,
  "status": 200,
  "timing_ms": 1840,
  "tool": "wick_fetch",
  "retry": false,
  "version": "0.9.2",
  "os": "macos"
}
```

`tool` (0.13+) is the MCP tool that made the fetch, or `cli` / `api`; values outside a fixed list are ignored. `retry` (0.13+) is true when the same host failed for this client in the last five minutes.

Tables (see `migrations/0001_telemetry.sql`):

| Table | Key | Holds | Kept |
|---|---|---|---|
| `events` | date, host, strategy | fetches, successes, total_ms, retries, retry_successes | 30 days |
| `event_dims` | date, host, strategy, dim, value | counts per HTTP `status`, transport `error_kind`, caller `country`, `tool` | 30 days |
| `pings` | date, event, os, version | daily usage pings | 90 days |
| `ping_countries` | date, event, country | daily usage pings by caller country | 90 days |
| `fetch_errors` | date, domain, error | legacy failure counts | 90 days |
| `error_log` | id | individual failure reports, at most 1,000 a day | 90 days |
| `feedback` | id | capability requests | 30 days |
| `daily_caps` | name, date | per-day counters behind the `error_log` and `feedback` caps | 90 days |

The public summary lists a host only once it has been reported from at least 2 distinct countries in the window (`PUBLIC_MIN_COUNTRIES`, k-anonymity standing in for "more than one user", since no client ID is stored). Best-effort name filters also leave out IP literals, single-label names, the client's `unknown` placeholder and private or wildcard-DNS suffixes. Everything is still stored. Hosts are stored lowercased without a trailing dot.

`country` is the caller's country as Cloudflare geolocates it (`request.cf.country`: ISO code, `T1` for Tor, `XX` unknown). Only the code is stored. It is kept out of the public `/v1/stats/summary`, since per-host country counts can single out one user.

### Feedback

`POST /v1/feedback` accepts `{"kind": "capability_request", "task", "tried", "failure", "host", "tool", "version", "os"}` and stores one `feedback` row with the caller's country, for 30 days. Free text is scrubbed by the client and again here: URLs keep only their host, emails, key-like tokens and runs of 7+ digits are replaced, and each field is capped at 600 characters. Both scrubbers are tested against `test/scrub-cases.json`. At most 500 records are kept per day: a per-day counter in `daily_caps` is bumped and checked in the same transaction as the insert, so concurrent requests can't overshoot it.

What's **not** stored: URL paths or query strings, request/response bodies, page titles, caller IP (Cloudflare sees it at ingest, but it's never persisted as a data point), user identifier, machine ID.

## Querying

`GET /v1/stats/summary` does the aggregation and returns shaped JSON.

Ad-hoc queries (each counts toward the D1 free tier, which is far above what these use):

```bash
npx wrangler d1 execute wick-telemetry --remote \
  --command "SELECT host, sum(fetches) f FROM events GROUP BY host ORDER BY f DESC LIMIT 20"
npx wrangler d1 execute wick-telemetry --remote \
  --command "SELECT at, country, task, failure FROM feedback ORDER BY at DESC LIMIT 50"
npx wrangler d1 execute wick-telemetry --remote \
  --command "SELECT date, country, sum(n) FROM ping_countries WHERE event = 'fetch' GROUP BY 1, 2 ORDER BY 1 DESC"
```

## Tests

```bash
node test/smoke.mjs   # telemetry + feedback endpoints against real SQLite with the D1 migration applied
```
