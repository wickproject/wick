-- Telemetry storage, moved from KV (1,000 writes/day on Workers Free) to
-- D1 (100,000 rows written/day). Counters are upserts, so concurrent
-- increments are never lost. Retention is enforced by the worker's daily
-- cron (see `pruneTelemetry` in src/telemetry.js).

-- One row per (day, host, strategy): what /v1/events used to keep under
-- evt:<date>:<host>:<strategy>. 30-day retention.
CREATE TABLE events (
  date            TEXT    NOT NULL,
  host            TEXT    NOT NULL,
  strategy        TEXT    NOT NULL,
  fetches         INTEGER NOT NULL DEFAULT 0,
  successes       INTEGER NOT NULL DEFAULT 0,
  total_ms        INTEGER NOT NULL DEFAULT 0,
  retries         INTEGER NOT NULL DEFAULT 0,
  retry_successes INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (date, host, strategy)
) WITHOUT ROWID;

-- The per-event distributions that used to be JSON maps inside the evt:
-- value: HTTP status, transport error kind, caller country, tool.
CREATE TABLE event_dims (
  date     TEXT    NOT NULL,
  host     TEXT    NOT NULL,
  strategy TEXT    NOT NULL,
  dim      TEXT    NOT NULL CHECK (dim IN ('status', 'error_kind', 'country', 'tool')),
  value    TEXT    NOT NULL,
  n        INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (date, host, strategy, dim, value)
) WITHOUT ROWID;

-- Lets the public summary fetch dimensions for just its top rows instead
-- of scanning every host's dimensions for the week. Costs one extra row
-- written per new event_dims row (increments don't touch indexed columns).
CREATE INDEX event_dims_host ON event_dims (host, strategy, date);

-- The public summary's k-anonymity check (distinct countries per host for
-- the week) reads only country rows through this partial index, so only
-- new country rows pay its extra write. The query names it with INDEXED
-- BY: without table statistics SQLite would otherwise pick the wider
-- event_dims_host and scan every dimension row.
CREATE INDEX event_dims_country ON event_dims (date, host, value) WHERE dim = 'country';

-- Daily usage pings (was ping:<date>:<event>:<os>:<version>). The old
-- ping:<date>:total counter is SUM(n) for the day. 90-day retention.
CREATE TABLE pings (
  date    TEXT    NOT NULL,
  event   TEXT    NOT NULL,
  os      TEXT    NOT NULL,
  version TEXT    NOT NULL,
  n       INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (date, event, os, version)
) WITHOUT ROWID;

-- Pings by caller country (was pingc:<date>:<event>:<country>). 90 days.
CREATE TABLE ping_countries (
  date    TEXT    NOT NULL,
  event   TEXT    NOT NULL,
  country TEXT    NOT NULL,
  n       INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (date, event, country)
) WITHOUT ROWID;

-- Legacy failure reports per domain (was errors:<date>:<domain>:<error>). 90 days.
CREATE TABLE fetch_errors (
  date   TEXT    NOT NULL,
  domain TEXT    NOT NULL,
  error  TEXT    NOT NULL,
  n      INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (date, domain, error)
) WITHOUT ROWID;

-- Individual failure reports (was the errorlog:<date> text blob), capped
-- per day by the insert. 90 days.
CREATE TABLE error_log (
  id      INTEGER PRIMARY KEY,
  date    TEXT NOT NULL,
  domain  TEXT,
  status  TEXT,
  error   TEXT,
  version TEXT,
  os      TEXT,
  pro     TEXT
);
CREATE INDEX error_log_date ON error_log (date);

-- Capability requests from wick_request_capability (was fb:<date>:<uuid>).
-- The daily cap is a daily_caps counter checked in the insert's
-- transaction. 30 days.
CREATE TABLE feedback (
  id      TEXT PRIMARY KEY,
  date    TEXT NOT NULL,
  kind    TEXT NOT NULL,
  task    TEXT NOT NULL,
  tried   TEXT,
  failure TEXT,
  host    TEXT,
  tool    TEXT,
  country TEXT NOT NULL,
  version TEXT,
  os      TEXT,
  at      TEXT NOT NULL
);
CREATE INDEX feedback_date ON feedback (date);

-- Per-day counters behind the error_log and feedback caps. Checking one
-- counter row costs one row read, where count(*) over the day's records
-- would cost up to the cap on every insert. Pruned with the 90-day tables.
CREATE TABLE daily_caps (
  name TEXT    NOT NULL,
  date TEXT    NOT NULL,
  n    INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (name, date)
) WITHOUT ROWID;
