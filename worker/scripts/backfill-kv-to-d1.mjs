#!/usr/bin/env node
// One-time copy of telemetry history from KV (SUBSCRIPTIONS) into the D1
// telemetry tables, for the move in migrations/0001_telemetry.sql.
//
//   cd worker
//   node scripts/backfill-kv-to-d1.mjs > /tmp/backfill.sql
//   npx wrangler d1 execute wick-telemetry --remote --file /tmp/backfill.sql
//
// Reads every evt:, ping:, pingc:, errors:, errorlog: and fb: key (about
// one KV read per key) and prints upserts that ADD to existing counts, so
// it merges with whatever the D1-backed worker has already recorded. Run it
// once, after deploying that worker. The INSERT INTO backfill_runs near the
// top records the run, so executing it a second time fails at that
// statement instead of double-counting. If a run fails partway, check what
// landed before retrying.
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const NAMESPACE = "cc2ea7f5a022431dbb5361c3741786d1";
const wrangler = args => execFileSync("npx", ["wrangler", ...args, "--namespace-id", NAMESPACE, "--remote"],
  { encoding: "utf8", maxBuffer: 256 * 1024 * 1024, stdio: ["ignore", "pipe", "ignore"] });

function listKeys(prefix) {
  return JSON.parse(wrangler(["kv", "key", "list", "--prefix", prefix])).map(k => k.name);
}

function bulkGet(keys) {
  const dir = mkdtempSync(join(tmpdir(), "wick-backfill-"));
  const out = {};
  for (let i = 0; i < keys.length; i += 100) {
    const file = join(dir, "keys.json");
    writeFileSync(file, JSON.stringify(keys.slice(i, i + 100)));
    const text = wrangler(["kv", "bulk", "get", file]);
    // wrangler can print status lines around the JSON object.
    Object.assign(out, JSON.parse(text.slice(text.indexOf("{"), text.lastIndexOf("}") + 1)));
  }
  return out;
}

const q = v => (v === null || v === undefined ? "NULL" : `'${String(v).replace(/'/g, "''")}'`);
// Same rules as the worker's normalizeHost and HOST_RE (src/index.js): the
// public summary relies on stored hosts being normalized and valid, and
// legacy KV keys took hosts unvalidated. Returns null for anything the
// worker would reject.
const HOST_RE = /^([a-zA-Z0-9._-]{1,253}|\[[0-9a-fA-F:.]{2,45}\])$/;
const host_ = h => {
  if (typeof h !== "string" || h.length > 260) return null;
  let end = h.length;
  while (end > 0 && h.charCodeAt(end - 1) === 46) end--;
  const n = h.slice(0, end).replace(/[A-Z]/g, c => c.toLowerCase());
  return HOST_RE.test(n) ? n : null;
};
const int = v => (Number.isFinite(Number(v)) ? Math.trunc(Number(v)) : 0);
const sql = [
  "CREATE TABLE IF NOT EXISTS backfill_runs (name TEXT PRIMARY KEY, at TEXT NOT NULL);",
  `INSERT INTO backfill_runs (name, at) VALUES ('kv-to-d1', '${new Date().toISOString()}');`,
];
const upsert = (table, cols, vals, conflict, sets) =>
  sql.push(`INSERT INTO ${table} (${cols.join(", ")}) VALUES (${vals.join(", ")}) ON CONFLICT (${conflict.join(", ")}) DO UPDATE SET ${sets};`);
const dimUpsert = (date, host, strategy, dim, value, n) =>
  upsert("event_dims", ["date", "host", "strategy", "dim", "value", "n"],
    [q(date), q(host), q(strategy), q(dim), q(value), int(n)],
    ["date", "host", "strategy", "dim", "value"], "n = n + excluded.n");

// evt:<date>:<host>:<strategy> → {fetches, successes, total_ms, *_dist, retries, retry_successes}
for (const [key, raw] of Object.entries(bulkGet(listKeys("evt:")))) {
  const [, date, ...rest] = key.split(":");
  const strategy = rest.pop();
  const host = host_(rest.join(":"));
  if (!host) continue;
  let v;
  try { v = JSON.parse(raw); } catch { continue; }
  upsert("events", ["date", "host", "strategy", "fetches", "successes", "total_ms", "retries", "retry_successes"],
    [q(date), q(host), q(strategy), int(v.fetches), int(v.successes), int(v.total_ms), int(v.retries), int(v.retry_successes)],
    ["date", "host", "strategy"],
    "fetches = fetches + excluded.fetches, successes = successes + excluded.successes, total_ms = total_ms + excluded.total_ms, " +
    "retries = retries + excluded.retries, retry_successes = retry_successes + excluded.retry_successes");
  for (const [dim, field] of [["status", "status_dist"], ["error_kind", "error_kind_dist"], ["country", "country_dist"], ["tool", "tool_dist"]]) {
    for (const [value, n] of Object.entries(v[field] || {})) dimUpsert(date, host, strategy, dim, value, n);
  }
}

// ping:<date>:<event>:<os>:<version> → count (ping:<date>:total is derived, skipped)
for (const [key, raw] of Object.entries(bulkGet(listKeys("ping:")))) {
  const parts = key.split(":");
  if (parts.length !== 5) continue;
  const [, date, event, os, version] = parts;
  upsert("pings", ["date", "event", "os", "version", "n"], [q(date), q(event), q(os), q(version), int(raw)],
    ["date", "event", "os", "version"], "n = n + excluded.n");
}

// pingc:<date>:<event>:<country> → count
for (const [key, raw] of Object.entries(bulkGet(listKeys("pingc:")))) {
  const [, date, event, country] = key.split(":");
  upsert("ping_countries", ["date", "event", "country", "n"], [q(date), q(event), q(country), int(raw)],
    ["date", "event", "country"], "n = n + excluded.n");
}

// errors:<date>:<domain>:<error> → count
for (const [key, raw] of Object.entries(bulkGet(listKeys("errors:")))) {
  const [, date, ...rest] = key.split(":");
  const error = rest.pop();
  if (!host_(rest.join(":"))) continue;
  upsert("fetch_errors", ["date", "domain", "error", "n"], [q(date), q(host_(rest.join(":"))), q(error), int(raw)],
    ["date", "domain", "error"], "n = n + excluded.n");
}

// errorlog:<date> → "domain|status|error|version|os|pro\n" lines
for (const [key, raw] of Object.entries(bulkGet(listKeys("errorlog:")))) {
  const date = key.split(":")[1];
  for (const line of String(raw).split("\n").filter(Boolean)) {
    const [rawDomain, status, error, version, os, pro] = line.split("|");
    const domain = host_(rawDomain) || null;
    sql.push(`INSERT INTO error_log (date, domain, status, error, version, os, pro) VALUES (${[date, domain, status, error, version, os, pro].map(q).join(", ")});`);
  }
}

// fb:<date>:<uuid> → feedback record JSON
for (const [key, raw] of Object.entries(bulkGet(listKeys("fb:")))) {
  const [, date, id] = key.split(":");
  let r;
  try { r = JSON.parse(raw); } catch { continue; }
  sql.push(`INSERT OR IGNORE INTO feedback (id, date, kind, task, tried, failure, host, tool, country, version, os, at) VALUES (${
    [id, date, r.kind || "other", r.task || "", r.tried, r.failure, host_(r.host) || null, r.tool, r.country || "XX", r.version, r.os, r.at || `${date}T00:00:00Z`].map(q).join(", ")});`);
}

// The worker's daily caps count accepted rows in daily_caps; make them
// count the backfilled rows too, so cutover day can't exceed a cap.
for (const name of ["error_log", "feedback"]) {
  sql.push(`INSERT INTO daily_caps (name, date, n) SELECT '${name}', date, count(*) FROM ${name} WHERE true GROUP BY date ` +
    "ON CONFLICT (name, date) DO UPDATE SET n = max(n, excluded.n);");
}

process.stdout.write(sql.join("\n") + "\n");
process.stderr.write(`backfill: ${sql.length} statements\n`);
