// Runs the worker's telemetry and feedback endpoints against a real
// in-memory SQLite database (node:sqlite) wrapped to look like a D1
// binding, with the production migration applied, and fake Cloudflare
// requests. No dependencies: `node worker/test/smoke.mjs` (Node 22.13+).
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";

// Workers accept `new Response("", { status: 204 })`; Node's undici rejects
// a body on 204, so drop it the way the Workers runtime effectively does.
const NodeResponse = globalThis.Response;
globalThis.Response = class extends NodeResponse {
  constructor(body, init) { super(init && init.status === 204 ? null : body, init); }
};

const worker = (await import(new URL("../src/index.js", import.meta.url))).default;
const { summaryRows } = await import(new URL("../src/telemetry.js", import.meta.url));
const cases = JSON.parse(readFileSync(new URL("./scrub-cases.json", import.meta.url), "utf8"));
const migrationsDir = new URL("../migrations/", import.meta.url);
const migrations = readdirSync(migrationsDir).filter(f => f.endsWith(".sql")).sort()
  .map(f => readFileSync(new URL(f, migrationsDir), "utf8"));

/**
 * The subset of the D1 binding API the worker uses, over node:sqlite.
 * D1's numbered `?1` placeholders bind from an object keyed "1", "2", ...
 * in node:sqlite. batch() runs in one transaction, like D1, and binding
 * `undefined` throws, as D1 does (D1_TYPE_ERROR). node:sqlite is
 * synchronous, so these tests check SQL results, not interleaving: the
 * guarantee under concurrency comes from each counter being a single
 * upsert or transaction rather than a JS read-modify-write.
 */
function d1(db) {
  const params = args => Object.fromEntries(args.map((v, i) => {
    if (v === undefined) throw new TypeError(`D1_TYPE_ERROR: undefined bound at ?${i + 1}`);
    return [String(i + 1), v];
  }));
  // In a batch, D1 returns rows for queries and change counts for writes.
  const runSync = (sql, args) => /^\s*(SELECT|WITH)\b/i.test(sql)
    ? { success: true, results: db.prepare(sql).all(params(args)), meta: {} }
    : { success: true, meta: { changes: Number(db.prepare(sql).run(params(args)).changes) } };
  const stmt = (sql, args = []) => ({
    bind: (...a) => stmt(sql, a),
    run: async () => runSync(sql, args),
    first: async () => db.prepare(sql).get(params(args)) ?? null,
    all: async () => ({ results: db.prepare(sql).all(params(args)) }),
    _runSync: () => runSync(sql, args),
  });
  return {
    prepare: sql => stmt(sql),
    async batch(stmts) {
      db.exec("BEGIN");
      try {
        const out = stmts.map(s => s._runSync());
        db.exec("COMMIT");
        return out;
      } catch (e) {
        db.exec("ROLLBACK");
        throw e;
      }
    },
  };
}

function makeEnv({ limiterAllows = true } = {}) {
  const db = new DatabaseSync(":memory:");
  for (const m of migrations) db.exec(m);
  return {
    db,
    TELEMETRY: d1(db),
    SUBSCRIPTIONS: { async get() { return null; }, async put() {} },
    FEEDBACK_LIMITER: { async limit() { return { success: limiterAllows }; } },
    API_KEYS: JSON.stringify({ testkey: { active: true } }),
  };
}

function req(path, body, country) {
  const r = new Request("https://releases.getwick.dev" + path, body
    ? { method: "POST", body: JSON.stringify(body), headers: { "Content-Type": "application/json", "cf-connecting-ip": "203.0.113.7" } }
    : {});
  Object.defineProperty(r, "cf", { value: country ? { country } : undefined });
  return r;
}

const today = new Date().toISOString().split("T")[0];
const all = (env, sql, ...a) => env.db.prepare(sql).all(...a);
const dist = (env, dim) => Object.fromEntries(
  all(env, "SELECT value, n FROM event_dims WHERE dim = ? ORDER BY value", dim).map(r => [r.value, r.n]));
const feedbackRecords = env => all(env, "SELECT * FROM feedback ORDER BY at");

// Events: counts, retries, country/tool/status dimensions; unknown tools dropped.
{
  const env = makeEnv();
  const ev = (o, c) => worker.fetch(req("/v1/events", { host: "comparis.ch", strategy: "cronet-blocked", ok: false, status: 403, timing_ms: 900, ...o }, c), env);
  assert.equal((await ev({ tool: "wick_fetch" }, "CH")).status, 204);
  await ev({ tool: "wick_fetch", retry: true }, "CH");
  await ev({ tool: "wick_fetch", retry: true, ok: true, status: 200 }, "DE");
  await ev({ tool: "not_a_tool" });
  const [row] = all(env, "SELECT * FROM events");
  assert.deepEqual({ ...row }, {
    date: today, host: "comparis.ch", strategy: "cronet-blocked",
    fetches: 4, successes: 1, total_ms: 3600, retries: 2, retry_successes: 1,
  });
  assert.deepEqual(dist(env, "country"), { CH: 2, DE: 1, XX: 1 });
  assert.deepEqual(dist(env, "tool"), { wick_fetch: 3 });
  assert.deepEqual(dist(env, "status"), { 200: 1, 403: 3 });

  // error_kind only counts for failures with no HTTP status.
  await ev({ status: 0, error_kind: "reset" });
  await ev({ status: 403, error_kind: "reset" });
  await ev({ status: 0, error_kind: "bogus" });
  assert.deepEqual(dist(env, "error_kind"), { reset: 1 });

  // Bracketed IPv6 hosts are accepted, as the client reports them.
  await worker.fetch(req("/v1/events", { host: "[2001:db8::1]", strategy: "cronet", ok: true, status: 200 }), env);
  assert.equal(all(env, "SELECT count(*) AS c FROM events WHERE host = '[2001:db8::1]'")[0].c, 1);
  env.db.prepare("DELETE FROM events WHERE host = '[2001:db8::1]'").run();
  env.db.prepare("DELETE FROM event_dims WHERE host = '[2001:db8::1]'").run();

  // Bad host or strategy is ignored.
  await worker.fetch(req("/v1/events", { host: "bad host!", strategy: "x" }), env);
  assert.equal(all(env, "SELECT count(*) AS c FROM events")[0].c, 1);

  const summary = await (await worker.fetch(req("/v1/stats/summary"), env)).json();
  const s = summary.rows.find(r => r.host === "comparis.ch");
  assert.equal(s.fetches, 7);
  assert.equal(s.country_dist, undefined, "public summary must not expose per-host countries");
  assert.deepEqual(s.tool_dist, { wick_fetch: 3 });
  assert.deepEqual(s.error_kind_dist, { reset: 1 });
  assert.equal(s.retries, 2);
  assert.equal(s.p50_ms, 900);
}

// Events: many requests in flight each count exactly once (each is one
// upsert; the KV version did a read-modify-write in JS and could lose them).
{
  const env = makeEnv();
  await Promise.all(Array.from({ length: 50 }, () =>
    worker.fetch(req("/v1/events", { host: "a.example", strategy: "cronet", ok: true, status: 200, timing_ms: 1 }, "US"), env)));
  assert.equal(all(env, "SELECT fetches FROM events")[0].fetches, 50);
  assert.deepEqual(dist(env, "country"), { US: 50 });
}

// Pings: per-event/os/version and per-country counters, error details,
// field validation, and the legacy /analytics dashboard.
{
  const env = makeEnv();
  const ping = (b, c) => worker.fetch(req("/ping", b, c), env);
  assert.equal((await ping({ event: "fetch", version: "0.13.0", os: "macos" }, "PT")).status, 200);
  await ping({ event: "fetch", version: "0.13.0", os: "macos" }, "PT");
  await ping({ event: "install", version: "0.13.0", os: "linux" }, "DE");
  await ping({ event: "error", version: "0.13.0", os: "macos", domain: "w3.org", status: 403, error: "blocked", pro: true }, "US");
  await ping({ event: "DROP TABLE", version: "x".repeat(50), os: 5 });
  await ping({ event: "error", version: "0.13.0", os: "linux", domain: "[2001:db8::1]", status: 0, error: "cef_failed" }, "US");
  assert.equal((await worker.fetch(new Request("https://releases.getwick.dev/ping", { method: "POST", body: "null" }), env)).status, 200);
  assert.deepEqual(all(env, "SELECT event, os, version, n FROM pings ORDER BY event, os").map(r => ({ ...r })), [
    { event: "error", os: "linux", version: "0.13.0", n: 1 },
    { event: "error", os: "macos", version: "0.13.0", n: 1 },
    { event: "fetch", os: "macos", version: "0.13.0", n: 2 },
    { event: "install", os: "linux", version: "0.13.0", n: 1 },
    { event: "unknown", os: "unknown", version: "unknown", n: 2 },
  ]);
  assert.deepEqual(all(env, "SELECT event, country, n FROM ping_countries WHERE event = 'fetch'").map(r => ({ ...r })),
    [{ event: "fetch", country: "PT", n: 2 }]);
  assert.deepEqual(all(env, "SELECT domain, error, n FROM fetch_errors ORDER BY domain").map(r => ({ ...r })), [
    { domain: "[2001:db8::1]", error: "cef_failed", n: 1 },
    { domain: "w3.org", error: "blocked", n: 1 },
  ]);
  assert.deepEqual(all(env, "SELECT domain, status, error, pro FROM error_log ORDER BY id").map(r => ({ ...r })), [
    { domain: "w3.org", status: "403", error: "blocked", pro: "true" },
    { domain: "[2001:db8::1]", status: "0", error: "cef_failed", pro: null },
  ]);

  // The error_log cap is a per-day counter: past it, rows stop.
  env.db.prepare("UPDATE daily_caps SET n = 1000 WHERE name = 'error_log'").run();
  await ping({ event: "error", version: "0.13.0", os: "macos", domain: "late.example", status: 500, error: "blocked" });
  assert.equal(all(env, "SELECT count(*) AS c FROM error_log")[0].c, 2);
  assert.equal(all(env, "SELECT n FROM fetch_errors WHERE domain = 'late.example'")[0].n, 1);

  const dash = await (await worker.fetch(req("/analytics/testkey"), env)).json();
  assert.deepEqual(dash.days[0], { date: today, total: 8, installs: 1, fetches: 2 });
  assert.equal(dash.days.length, 7);
  assert.equal((await worker.fetch(req("/analytics/nope"), env)).status, 403);
}

// Feedback: server-side scrub matches the shared cases. Each case gets a
// fresh database so its assertions can only see its own record.
async function scrubViaWorker(text) {
  const env = makeEnv();
  const r = await worker.fetch(req("/v1/feedback", { kind: "capability_request", task: text, tool: "wick_request_capability" }, "CH"), env);
  assert.equal(r.status, 204);
  const recs = feedbackRecords(env);
  assert.equal(recs.length, 1);
  return recs[0];
}
for (const c of cases) {
  const rec = await scrubViaWorker(c.in);
  for (const want of c.contains) assert.ok(rec.task.includes(want), `${JSON.stringify(c.in)} -> ${JSON.stringify(rec.task)} lacks ${want}`);
  for (const bad of c.absent) assert.ok(!rec.task.includes(bad), `${JSON.stringify(c.in)} -> ${JSON.stringify(rec.task)} keeps ${bad}`);
  // The worker re-scrubs client output, so a second pass must be a no-op.
  assert.equal((await scrubViaWorker(rec.task)).task, rec.task, `second pass changed ${JSON.stringify(c.in)}`);
  assert.equal(rec.country, "CH");
  assert.equal(rec.tool, "wick_request_capability");
  assert.equal(rec.date, today);
}

// Feedback: metadata is validated, and the length cap never splits a word.
{
  const env = makeEnv();
  const long = Array(200).fill("word").join(" ") + " https://example.com/private";
  await worker.fetch(req("/v1/feedback", { task: long, version: "0.13.0", os: "<script>" }), env);
  const [rec] = feedbackRecords(env);
  assert.equal(rec.version, "0.13.0");
  assert.equal(rec.os, null);
  assert.ok(rec.task.length <= 600);
  assert.ok(rec.task.split(" ").every(w => w === "word" || w === "[url:example.com]"), rec.task.slice(-30));
}

// Feedback: input cut for length never leaves a fragment of the cut word.
{
  const env = makeEnv();
  // Long URLs scrub to short [url:e.com] tags, so output stays under the
  // 600-char cap and a fragment of the cut word would reach it.
  const url = "https://e.com/" + "p".repeat(100);
  let filler = "";
  while (filler.length + url.length + 1 < 2400 - 6) filler += url + " ";
  filler = filler.padEnd(2400 - 6, "z");
  const task = filler + " " + "ab12".repeat(10);              // a 40-char key straddling the cut
  await worker.fetch(req("/v1/feedback", { task }), env);
  const [rec] = feedbackRecords(env);
  assert.ok(!/ab12/.test(rec.task), rec.task.slice(-40));
}

// Feedback: huge inputs are bounded before the per-word regexes, a long
// input without whitespace is kept as a placeholder.
{
  const env = makeEnv();
  const t0 = Date.now();
  await worker.fetch(req("/v1/feedback", { task: "(".repeat(2399) + "x" }), env);   // reaches the regexes
  await worker.fetch(req("/v1/feedback", { task: "(".repeat(500000) + "x" }), env); // cut first
  assert.ok(Date.now() - t0 < 5000, "scrubText must stay bounded");
  await worker.fetch(req("/v1/feedback", { task: "東".repeat(3000) }), env);
  await worker.fetch(req("/v1/feedback", { task: "  " + "東".repeat(3000) }), env);
  await worker.fetch(req("/v1/feedback", { task: "hi " + "k".repeat(4000) }), env);
  const tasks = feedbackRecords(env).map(r => r.task);
  assert.deepEqual(tasks, ["[redacted]", "[redacted]", "[redacted]", "[redacted]", "hi [redacted]"]);
}

// Feedback: validation, per-caller limit, and an atomic daily cap.
{
  const env = makeEnv();
  assert.equal((await worker.fetch(req("/v1/feedback", { task: "" }), env)).status, 400);
  await worker.fetch(req("/v1/feedback", { task: "dot host", host: "." }), env);
  assert.equal(all(env, "SELECT host FROM feedback WHERE task = 'dot host'")[0].host, null);
  assert.equal((await worker.fetch(new Request("https://releases.getwick.dev/v1/feedback", { method: "POST", body: "null" }), env)).status, 400);
  assert.equal((await worker.fetch(new Request("https://releases.getwick.dev/v1/events", { method: "POST", body: "7" }), env)).status, 400);

  const limited = makeEnv({ limiterAllows: false });
  assert.equal((await worker.fetch(req("/v1/feedback", { task: "x" }), limited)).status, 429);
  assert.equal(feedbackRecords(limited).length, 0);

  // 499 accepted already today; of 20 more posts exactly one is stored.
  const full = makeEnv();
  full.db.prepare("INSERT INTO daily_caps (name, date, n) VALUES ('feedback', ?, 499)").run(today);
  const rs = await Promise.all(Array.from({ length: 20 }, () =>
    worker.fetch(req("/v1/feedback", { task: "late" }), full)));
  assert.ok(rs.every(r => r.status === 204));
  assert.equal(all(full, "SELECT count(*) AS c FROM feedback WHERE date = ?", today)[0].c, 1);
  // Past the cap the counter stops at cap + 1: rejected posts write nothing.
  assert.equal(all(full, "SELECT n FROM daily_caps WHERE name = 'feedback'")[0].n, 501);
}

// Summary: k-anonymity, name filters, normalization, and tie handling.
{
  const env = makeEnv();
  const post = (host, country, extra = {}) => worker.fetch(req("/v1/events",
    { host, strategy: "cronet", ok: true, status: 200, tool: "wick_fetch", ...extra }, country), env);

  // Reported from two countries: public. Ties at the cutoff resolve by host
  // and the rows keep their breakdowns.
  for (const h of ["c.example.com", "a.example.com", "b.example.com"]) {
    await post(h, "US");
    await post(h, "DE");
  }
  const rows = await summaryRows(env.TELEMETRY, today, 2);
  assert.deepEqual(rows.map(r => r.host), ["a.example.com", "b.example.com"]);
  assert.ok(rows.every(r => r.status_dist["200"] === 2 && r.tool_dist.wick_fetch === 2), JSON.stringify(rows));

  // One country only (however busy), or only unknown / Tor: never public.
  for (let i = 0; i < 9; i++) await post("solo.example.com", "LV");
  await post("anon.example.com", "XX");
  await post("anon.example.com", "T1");

  // Name filters apply even with two countries.
  const hidden = ["[2001:db8::1]", "192.168.1.20", "unknown", "localhost", "intranet",
    "192.168.1.20.nip.io", "c-73-12-34-56.hsd1.ca.comcast.net", "ec2-3-91-1-2.compute-1.amazonaws.com",
    "nas.local", "host.docker.internal", "printer.home.arpa", "box.tail1234.ts.net", "router.lan",
    "nas.localdomain", "nas.fritz.box", "abcdefghijklmnop.onion", "my-host.alt",
    "2001-db8-ab-cd-ef12-34ff-fe56-7890.sslip.io", "app-c0a80114.nip.io"];
  for (const h of hidden) {
    for (let i = 0; i < 5; i++) { await post(h, "US"); await post(h, "DE"); }
  }

  // Spellings of one host are stored as one.
  await post("Busy.Example.COM.", "US");
  await post("busy.example.com", "FR");
  await post("busy.example.com", "FR");
  assert.equal(all(env, "SELECT count(*) AS c FROM events WHERE host LIKE '%busy%'")[0].c, 1);
  await post("printer.home.arpa..", "US");
  await post("printer.home.arpa..", "DE");
  assert.equal(all(env, "SELECT count(*) AS c FROM events WHERE host = 'printer.home.arpa'")[0].c, 1);
  // Non-ASCII that lowercases to ASCII (Kelvin sign) stays rejected.
  await post("\u212Aexample.com", "US");
  assert.equal(all(env, "SELECT count(*) AS c FROM events WHERE host = 'kexample.com'")[0].c, 0);
  // Over-long hosts are rejected; a label followed by 250 trailing dots goes
  // through the dot strip and is stored as just the label.
  await post("a".repeat(300) + ".com", "US");
  await post("x" + ".".repeat(250), "US");
  assert.equal(all(env, "SELECT count(*) AS c FROM events WHERE length(host) > 253")[0].c, 0);
  assert.equal(all(env, "SELECT count(*) AS c FROM events WHERE host = 'x'")[0].c, 1);

  const pub = (await summaryRows(env.TELEMETRY, today, 500)).map(r => r.host);
  assert.deepEqual(pub, ["busy.example.com", "a.example.com", "b.example.com", "c.example.com"]);
  // With a tight limit, hidden hosts never take a dimension slot.
  const tight = await summaryRows(env.TELEMETRY, today, 2);
  assert.deepEqual(tight.map(r => r.host), ["busy.example.com", "a.example.com"]);
  assert.ok(tight.every(r => Object.keys(r.status_dist).length > 0), JSON.stringify(tight));
}

// Storage failures never fail the request (telemetry is best effort).
{
  const env = makeEnv();
  env.TELEMETRY = { prepare: () => ({ bind: () => ({}) }), batch: async () => { throw new Error("D1 daily limit"); } };
  assert.equal((await worker.fetch(req("/v1/events", { host: "a.example", strategy: "cronet", ok: true }), env)).status, 204);
  assert.equal((await worker.fetch(req("/ping", { event: "fetch" }), env)).status, 200);
}

// Daily cron prunes rows past retention and keeps the rest.
{
  const env = makeEnv();
  const day = n => new Date(Date.now() - n * 86400000).toISOString().split("T")[0];
  const ev = env.db.prepare("INSERT INTO events (date, host, strategy, fetches) VALUES (?, 'h', 's', 1)");
  ev.run(day(31)); ev.run(day(29));
  const pg = env.db.prepare("INSERT INTO pings (date, event, os, version, n) VALUES (?, 'fetch', 'macos', '1', 1)");
  pg.run(day(91)); pg.run(day(31));
  await worker.scheduled({}, env);
  assert.deepEqual(all(env, "SELECT date FROM events").map(r => r.date), [day(29)]);
  assert.deepEqual(all(env, "SELECT date FROM pings").map(r => r.date), [day(31)]);
}

console.log("worker smoke tests passed");
