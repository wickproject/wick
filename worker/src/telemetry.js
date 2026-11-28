/**
 * Telemetry storage in D1 (binding TELEMETRY; schema in
 * migrations/0001_telemetry.sql). Every counter is an upsert, so
 * concurrent increments are never lost, and each request's writes go in
 * one batch (one round trip). Callers validate and normalize inputs; this
 * module only binds them as parameters.
 *
 * Write budget (Workers Free: 100,000 rows written a day): a /v1/events
 * request writes 3-5 rows (events plus 2-4 event_dims), and one more per
 * event_dims row created that day, for its event_dims_host index entry.
 * At ~400 fetches a day that is a few thousand rows.
 */

/** Days kept per table, enforced by `pruneTelemetry` from the daily cron. */
export const RETENTION_DAYS = {
  events: 30,
  event_dims: 30,
  feedback: 30,
  pings: 90,
  ping_countries: 90,
  fetch_errors: 90,
  error_log: 90,
  daily_caps: 90,
};

/**
 * Bump the per-day counter `name` and return a statement inserting `insert`
 * (an INSERT ... SELECT ... without a WHERE) only while the counter is at
 * most `cap`. Both go in one batch, which D1 runs as a transaction, so the
 * cap holds under concurrency and costs one counter-row read per insert.
 * The counter stops at cap + 1, so requests past the cap write nothing.
 */
function capped(db, name, date, cap, insertSql, args) {
  const n = args.length;
  return [
    db.prepare(
      `INSERT INTO daily_caps (name, date, n) VALUES (?1, ?2, 1)
       ON CONFLICT (name, date) DO UPDATE SET n = n + 1 WHERE n <= ?3`,
    ).bind(name, date, cap),
    db.prepare(
      `${insertSql} WHERE (SELECT n FROM daily_caps WHERE name = ?${n + 1} AND date = ?${n + 2}) <= ?${n + 3}`,
    ).bind(...args, name, date, cap),
  ];
}

/**
 * Distinct caller countries (excluding unknown and Tor) a host needs in
 * the summary window before it appears in the public summary.
 */
export const PUBLIC_MIN_COUNTRIES = 2;

/** Most failure reports kept per day in error_log. */
export const ERROR_LOG_DAILY_CAP = 1000;

/** YYYY-MM-DD in UTC, `daysAgo` days before `now`. */
export function utcDate(daysAgo = 0, now = Date.now()) {
  return new Date(now - daysAgo * 86400000).toISOString().split("T")[0];
}

/**
 * One usage ping. `country` is always counted; `failure` (domain, error,
 * status, pro, for event "error") also updates fetch_errors and appends
 * to the capped error_log.
 */
export async function recordPing(db, { date, event, os, version, country, failure }) {
  const stmts = [
    db.prepare(
      `INSERT INTO pings (date, event, os, version, n) VALUES (?1, ?2, ?3, ?4, 1)
       ON CONFLICT (date, event, os, version) DO UPDATE SET n = n + 1`,
    ).bind(date, event, os, version),
    db.prepare(
      `INSERT INTO ping_countries (date, event, country, n) VALUES (?1, ?2, ?3, 1)
       ON CONFLICT (date, event, country) DO UPDATE SET n = n + 1`,
    ).bind(date, event, country),
  ];
  if (failure) {
    stmts.push(
      db.prepare(
        `INSERT INTO fetch_errors (date, domain, error, n) VALUES (?1, ?2, ?3, 1)
         ON CONFLICT (date, domain, error) DO UPDATE SET n = n + 1`,
      ).bind(date, failure.domain, failure.error),
      ...capped(db, "error_log", date, ERROR_LOG_DAILY_CAP,
        `INSERT INTO error_log (date, domain, status, error, version, os, pro)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7`,
        [date, failure.domain, failure.status, failure.error, version, os, failure.pro]),
    );
  }
  await db.batch(stmts);
}

/**
 * One fetch event: bumps the (date, host, strategy) row and one row per
 * dimension present (status always; country always; tool and error_kind
 * when given).
 */
export async function recordEvent(db, e) {
  const dims = [["status", e.status], ["country", e.country]];
  if (e.tool) dims.push(["tool", e.tool]);
  if (e.errorKind) dims.push(["error_kind", e.errorKind]);
  const stmts = [
    db.prepare(
      `INSERT INTO events (date, host, strategy, fetches, successes, total_ms, retries, retry_successes)
       VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7)
       ON CONFLICT (date, host, strategy) DO UPDATE SET
         fetches = fetches + 1,
         successes = successes + excluded.successes,
         total_ms = total_ms + excluded.total_ms,
         retries = retries + excluded.retries,
         retry_successes = retry_successes + excluded.retry_successes`,
    ).bind(e.date, e.host, e.strategy, e.ok ? 1 : 0, e.ms, e.retry ? 1 : 0, e.retry && e.ok ? 1 : 0),
    ...dims.map(([dim, value]) =>
      db.prepare(
        `INSERT INTO event_dims (date, host, strategy, dim, value, n) VALUES (?1, ?2, ?3, ?4, ?5, 1)
         ON CONFLICT (date, host, strategy, dim, value) DO UPDATE SET n = n + 1`,
      ).bind(e.date, e.host, e.strategy, dim, String(value)),
    ),
  ];
  await db.batch(stmts);
}

/**
 * Store one feedback record unless `cap` have already been accepted for
 * its day (see `capped`). Returns whether the record was stored.
 */
export async function storeFeedback(db, r, cap) {
  const results = await db.batch(capped(db, "feedback", r.date, cap,
    `INSERT INTO feedback (id, date, kind, task, tried, failure, host, tool, country, version, os, at)
     SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12`,
    [r.id, r.date, r.kind, r.task, r.tried, r.failure, r.host, r.tool, r.country, r.version, r.os, r.at]));
  const res = results[1];
  return (res && res.meta && res.meta.changes) > 0;
}

/**
 * Per-(host, strategy) totals since `since` (inclusive), busiest first,
 * with status, error-kind and tool distributions. Country is left out:
 * this feeds the public summary, where per-host country counts could
 * single out one user.
 */
export async function summaryRows(db, since, limit) {
  // Which hosts are public. The main guard is k-anonymity: a host is
  // published only once it has been reported from at least
  // PUBLIC_MIN_COUNTRIES distinct real countries in the window, our
  // stand-in for "more than one user" since no client identifier is
  // stored. That keeps one person's private hosts and niche browsing off
  // the page. The name filters on top are best effort: IP literals and
  // names spelling out an IPv4 address, single-label names (localhost, the
  // client's "unknown" placeholder), and private, special-use or
  // wildcard-DNS suffixes. Hosts are stored lowercased without a trailing
  // dot (see the /v1/events handler), so grouping on `host` is consistent.
  const privateSuffixes = ["local", "localhost", "localdomain", "internal", "lan", "home.arpa",
    "ts.net", "test", "invalid", "example", "intranet", "corp", "home", "onion", "i2p", "alt",
    "fritz.box", "nip.io", "sslip.io", "xip.io", "traefik.me", "localtest.me", "lvh.me"];
  const publicHost = [
    "instr(host, '.') > 0",
    "host NOT LIKE '[%'",
    "host GLOB '*[^0-9.]*'",
    "host NOT GLOB '*[0-9][.-][0-9]*[.-][0-9]*[.-][0-9]*'",
    ...privateSuffixes.map(x => `host NOT LIKE '%.${x}' AND host <> '${x}'`),
    `host IN (SELECT host FROM event_dims INDEXED BY event_dims_country
              WHERE date >= ?1 AND dim = 'country'
              AND value NOT IN ('XX', 'T1') GROUP BY host HAVING count(DISTINCT value) >= ?3)`,
  ].join(" AND ");
  // Both queries pick the same top rows: the same deterministic order (ties
  // broken by host, strategy) in one batch, which D1 runs as a transaction,
  // so they read the same data. The second reads dimensions for just those
  // rows through event_dims_host, so a cache miss reads O(limit) host
  // histories rather than the whole week. The k-anonymity check reads the
  // week's country rows, through the partial index event_dims_country.
  const top = `SELECT host, strategy FROM events WHERE date >= ?1 AND ${publicHost}
               GROUP BY host, strategy ORDER BY sum(fetches) DESC, host, strategy LIMIT ?2`;
  const [{ results: rows }, { results: dims }] = await db.batch([
    db.prepare(
      `SELECT host, strategy, sum(fetches) AS fetches, sum(successes) AS successes,
              sum(total_ms) AS total_ms, sum(retries) AS retries, sum(retry_successes) AS retry_successes
       FROM events WHERE date >= ?1 AND ${publicHost}
       GROUP BY host, strategy ORDER BY fetches DESC, host, strategy LIMIT ?2`,
    ).bind(since, limit, PUBLIC_MIN_COUNTRIES),
    db.prepare(
      `SELECT d.host, d.strategy, d.dim, d.value, sum(d.n) AS n
       FROM (${top}) AS top
       JOIN event_dims AS d ON d.host = top.host AND d.strategy = top.strategy AND d.date >= ?1
       WHERE d.dim IN ('status', 'error_kind', 'tool')
       GROUP BY d.host, d.strategy, d.dim, d.value`,
    ).bind(since, limit, PUBLIC_MIN_COUNTRIES),
  ]);
  const byKey = new Map(rows.map(r => [`${r.host}|${r.strategy}`, {
    ...r, status_dist: {}, error_kind_dist: {}, tool_dist: {},
  }]));
  for (const d of dims) {
    const row = byKey.get(`${d.host}|${d.strategy}`);
    if (row) row[`${d.dim}_dist`][d.value] = d.n;
  }
  return [...byKey.values()];
}

/** Daily totals for the legacy /analytics dashboard: all pings, installs, fetches. */
export async function legacyDailyTotals(db, dates) {
  const { results } = await db.prepare(
    `SELECT date, sum(n) AS total,
            sum(CASE WHEN event = 'install' THEN n ELSE 0 END) AS installs,
            sum(CASE WHEN event = 'fetch' THEN n ELSE 0 END) AS fetches
     FROM pings WHERE date >= ?1 GROUP BY date`,
  ).bind(dates[dates.length - 1]).all();
  const byDate = new Map(results.map(r => [r.date, r]));
  return dates.map(date => {
    const r = byDate.get(date);
    return { date, total: r ? r.total : 0, installs: r ? r.installs : 0, fetches: r ? r.fetches : 0 };
  });
}

/** Delete rows older than each table's retention. Run daily. */
export async function pruneTelemetry(db, now = Date.now()) {
  await db.batch(Object.entries(RETENTION_DAYS).map(([table, days]) =>
    db.prepare(`DELETE FROM ${table} WHERE date < ?1`).bind(utcDate(days, now)),
  ));
}
