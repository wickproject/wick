/**
 * Wick — Release Server + Telemetry
 *
 * Telemetry (pings, per-fetch events, feedback) lives in the D1 database
 * bound as TELEMETRY (src/telemetry.js); KV (SUBSCRIPTIONS) keeps only
 * site rules and legacy Pro keys.
 *
 * Public routes:
 *   GET  /install-pro.sh, /install-pro-mac.sh, /wick-tunnel
 *   GET  /financial-data
 *   POST /ping                   → legacy daily usage ping
 *   POST /v1/events              → per-fetch telemetry
 *   GET  /v1/stats/summary       → public 7-day stats aggregate
 *   POST /v1/feedback            → agent capability requests (wick_request_capability)
 *
 * Protected (API key required, set via API_KEYS secret):
 *   GET  /releases/:key/:file    → pro tarball + CEF runtime downloads
 *   POST /solve/:key             → CAPTCHA solve proxy
 *   POST /proxy/:key             → geo-proxy
 *   GET  /analytics/:key         → per-customer metrics dashboard
 */

import {
  recordPing, recordEvent, storeFeedback, summaryRows, legacyDailyTotals,
  pruneTelemetry, utcDate,
} from "./telemetry.js";

// ── Helpers ─────────────────────────────────────────────────

/**
 * True if `hostname` is a loopback/private/link-local address literal.
 * Used by the geo-proxy to block SSRF against internal networks. Only
 * catches IP-literal targets; DNS-based rebinding is not prevented
 * here (Workers fetch() resolves names internally).
 */
function isPrivateHost(hostname) {
  if (!hostname) return true;
  const h = hostname.toLowerCase();
  if (h === "localhost" || h === "localhost." || h.endsWith(".localhost")) return true;

  // IPv4 literal
  const v4 = h.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (v4) {
    const a = Number(v4[1]), b = Number(v4[2]);
    if ([a, b, Number(v4[3]), Number(v4[4])].some(x => x > 255)) return true;
    if (a === 0) return true;                                 // 0.0.0.0/8
    if (a === 10) return true;                                // 10.0.0.0/8
    if (a === 127) return true;                               // loopback
    if (a === 169 && b === 254) return true;                  // link-local
    if (a === 172 && b >= 16 && b <= 31) return true;         // RFC1918
    if (a === 192 && b === 168) return true;                  // RFC1918
    if (a === 192 && b === 0 && Number(v4[3]) === 2) return true; // TEST-NET
    if (a === 100 && b >= 64 && b <= 127) return true;        // CGNAT
    return false;
  }

  // IPv6 literal — URL parses as `[...]`; hostname strips brackets.
  if (h.includes(":")) {
    if (h === "::" || h === "::1") return true;
    if (h.startsWith("fc") || h.startsWith("fd")) return true; // ULA fc00::/7
    if (h.startsWith("fe8") || h.startsWith("fe9") ||
        h.startsWith("fea") || h.startsWith("feb")) return true; // fe80::/10
    if (h.startsWith("::ffff:")) {
      // IPv4-mapped — recurse on the v4 portion.
      return isPrivateHost(h.slice(7));
    }
    return false;
  }

  return false;
}

/**
 * Allowlist of transport-failure causes the client emits (see
 * fetch::classify_transport_error). The /v1/events endpoint is
 * unauthenticated, so we bound error_kind values to this fixed set rather
 * than a loose regex — otherwise a buggy/malicious client could spray
 * arbitrary [a-z_]{1,20} values and grow event_dims without bound.
 */
const ERROR_KINDS = new Set([
  "offline", "dns", "timeout", "reset", "refused",
  "unreachable", "quic", "connect", "other",
]);
function isErrorKind(k) {
  return typeof k === "string" && ERROR_KINDS.has(k);
}

/**
 * Surfaces a fetch can come from: MCP tool names, plus the process modes
 * the client falls back to outside a tool call. Bounded for the same
 * reason as ERROR_KINDS.
 */
const TOOLS = new Set([
  "wick_fetch", "wick_search", "wick_crawl", "wick_map", "wick_download",
  "wick_fetch_to_file", "wick_session", "wick_request_capability",
  "mcp", "api", "cli",
]);
function isTool(t) {
  return typeof t === "string" && TOOLS.has(t);
}

/**
 * A hostname (letters, digits, dots, hyphens, and underscores as some real
 * DNS labels use; at most 253 chars) or a bracketed IPv6 literal, as the
 * client's url::Url::host_str reports hosts. IP literals are stored but
 * never published (see summaryRows).
 */
const HOST_RE = /^([a-zA-Z0-9._-]{1,253}|\[[0-9a-fA-F:.]{2,45}\])$/;

/**
 * One spelling per host: lowercase, no trailing dots. Anything longer than
 * a hostname can be becomes "" (which fails HOST_RE) before any further
 * work, and the dots are stripped with a linear loop: a regex like /\.+$/
 * backtracks quadratically on a long run of dots followed by another
 * character, which an unauthenticated caller could use to burn CPU.
 */
function normalizeHost(h) {
  if (h.length > 260) return "";
  let end = h.length;
  while (end > 0 && h.charCodeAt(end - 1) === 46) end--; // "."
  // ASCII letters only: String#toLowerCase would turn some non-ASCII
  // characters (the Kelvin sign) into ASCII and let them pass HOST_RE.
  return h.slice(0, end).replace(/[A-Z]/g, c => c.toLowerCase());
}

/**
 * Caller country from Cloudflare's own geolocation (request.cf.country):
 * an ISO 3166 alpha-2 code, "T1" for Tor, or "XX" when unknown. Only this
 * code is stored, never the IP it came from.
 */
function callerCountry(request) {
  const c = request.cf && request.cf.country;
  return typeof c === "string" && /^[A-Z][A-Z0-9]$/.test(c) ? c : "XX";
}


/**
 * Server-side pass of the client's scrub (`scrub` in rust/src/analytics.rs),
 * since old or modified clients may skip it. Same allowlist rules, checked
 * against the same cases (worker/test/scrub-cases.json): a word is kept
 * only if it is a scrub placeholder or looks like plain language; any other
 * word is replaced whole with `[url:host]`, `[email]` or `[redacted]`; then
 * runs of 7+ digits become `[number]`; length is capped. Scrubbing twice
 * gives the same result, so output of a client with the same rules passes
 * through unchanged. (Older clients, without the 253-char domain limit,
 * could emit `[url:host]` for longer hosts; those become `[redacted]` here.)
 */
const FEEDBACK_MAX_CHARS = 600;
const MAX_PLAIN_WORD = 40;
function looksLikeSecret(word) {
  const alnum = word.replace(/[^A-Za-z0-9]/g, "");
  if (alnum.length < 20) return false;
  const mixed = /\d/.test(alnum) && /[A-Za-z]/.test(alnum);
  const innerUpper = (alnum.slice(1).match(/[A-Z]/g) || []).length;
  return mixed || (innerUpper >= 3 && /[a-z]/.test(alnum));
}
/** Mirrors is_domain in rust/src/analytics.rs, including the 253-char DNS limit. */
function isDomain(h) {
  return h.length <= 253 && h.includes(".") && /^[A-Za-z0-9.-]+$/.test(h) && /\.[A-Za-z]{2,}$/.test(h);
}
function isPlaceholder(word) {
  // At most one "(" before and three punctuation marks after (mirrors
  // is_placeholder in rust/src/analytics.rs), so no kept placeholder word
  // can approach the output cap.
  const opened = word.startsWith("(") ? word.slice(1) : word;
  const w = opened.replace(/[.,;:!?)]{1,3}$/, "");
  if (/[.,;:!?)]$/.test(w)) return false;
  if (["[number]", "[email]", "[redacted]", "[url]"].includes(w)) return true;
  const m = w.match(/^\[url:(.+)\]$/);
  return !!m && isDomain(m[1]);
}
function isPlainWord(word) {
  if (Array.from(word).length > MAX_PLAIN_WORD || word.includes("://")) return false;
  const core = word.replace(/[.,!?;:)]+$/, "").replace(/^\(+/, "");
  if (core.includes(":")) return false;
  // Non-ASCII numerals (any Unicode number category, including digits
  // above U+FFFF) escape the ASCII digit-run mask, so a word holding any
  // is not plain. Mirrors char::is_numeric in rust/src/analytics.rs.
  if (/(?![0-9])\p{N}/u.test(word)) return false;
  return /^[\p{L}\p{M}\p{N}_'’.,!?;:()\-&+%]*$/u.test(word) && !looksLikeSecret(word);
}
function urlTag(authority) {
  if (authority.includes("@")) return "[url]";
  const host = authority.split(":")[0];
  return isDomain(host) ? `[url:${host}]` : "[url]";
}
function scrubWord(word) {
  if (isPlaceholder(word) || isPlainWord(word)) return word;
  const i = word.indexOf("://");
  if (i >= 0) {
    const after = word.slice(i + 3);
    const m = after.search(/[\/?#]/);
    return urlTag(m < 0 ? after : after.slice(0, m));
  }
  const core = word.replace(/^["'`()[\]{}<>,.;:!?]+|["'`()[\]{}<>,.;:!?]+$/g, "");
  const slash = core.indexOf("/");
  if (slash > 0 && slash < core.length - 1 && isDomain(core.slice(0, slash))) return `[url:${core.slice(0, slash)}]`;
  if (word.includes("@")) return "[email]";
  return "[redacted]";
}
function scrubText(v) {
  if (typeof v !== "string") return null;
  // Output is capped at FEEDBACK_MAX_CHARS, so bound the input too: the
  // per-word edge-punctuation regexes backtrack quadratically on one huge
  // word, and the endpoint is unauthenticated.
  // When cut, drop the partial last word: a fragment (the start of a key
  // or number) could pass checks the whole word would fail.
  const limit = FEEDBACK_MAX_CHARS * 4;
  if (v.length > limit) {
    const cutMidWord = !/\s/.test(v[limit]);
    v = v.slice(0, limit);
    if (cutMidWord) {
      // Replace the cut word's fragment with a placeholder, so a fragment
      // never survives and an unspaced blob (CJK prose, pasted data) still
      // yields a non-empty result. It replaces a fragment; it does not
      // mark truncation in general.
      let i = v.length;
      while (i > 0 && !/\s/.test(v[i - 1])) i--;
      v = v.slice(0, i) + "[redacted]";
    }
  }
  const words = v.split(/\s+/).filter(Boolean).map(scrubWord).join(" ");
  return capWords(maskDigitRuns(words), FEEDBACK_MAX_CHARS) || null;
}

/** Keep whole words while they fit in `max` characters (never half a placeholder). */
function capWords(text, max) {
  const out = [];
  let len = 0;
  for (const raw of text.split(" ")) {
    // A word that alone exceeds the cap (defense in depth: scrubWord
    // shouldn't produce one) becomes a placeholder instead of ending the
    // output. Mirrors cap_words in rust/src/analytics.rs.
    const word = Array.from(raw).length > max ? "[redacted]" : raw;
    const add = Array.from(word).length + (out.length ? 1 : 0);
    if (len + add > max) break;
    out.push(word);
    len += add;
  }
  return out.join(" ");
}

/**
 * Runs of 7+ digits (with space, -, (, ), ., + between them) become
 * `[number]`, widened to whole words so the output survives a second
 * scrub unchanged. Mirrors `mask_digit_runs` in rust/src/analytics.rs.
 */
function maskDigitRuns(text) {
  const re = /\+?\d[\d ().+-]*/g;
  let out = "", emitted = 0, m;
  while ((m = re.exec(text))) {
    const core = m[0].replace(/[^\d]+$/, "");
    if ((core.match(/\d/g) || []).length < 7) {
      re.lastIndex = m.index + Math.max(core.length, 1);
      continue;
    }
    let start = m.index, end = m.index + core.length;
    while (start > emitted && !/\s/.test(text[start - 1])) start--;
    while (end < text.length && !/\s/.test(text[end])) end++;
    out += text.slice(emitted, start) + "[number]";
    emitted = end;
    re.lastIndex = end;
  }
  return out + text.slice(emitted);
}

/**
 * Ceiling on feedback records per UTC day, across all callers, enforced
 * atomically in D1 (see storeFeedback). Each accepted record writes about
 * four rows (the row, its primary-key and date indexes, the day's counter)
 * and requests past the cap write none, so the cap uses at most 2% of the
 * Workers Free D1 budget of 100,000 rows written a day.
 */
const FEEDBACK_DAILY_CAP = 500;

export default {
  // Daily cron (wrangler.toml [triggers]): drop telemetry past retention.
  async scheduled(_controller, env) {
    await pruneTelemetry(env.TELEMETRY);
  },

  async fetch(request, env) {
    const url = new URL(request.url);
    const path = url.pathname;

    // CORS headers for browser requests
    const headers = {
      "Access-Control-Allow-Origin": "*",
      "Access-Control-Allow-Methods": "GET",
    };

    // Public: serve the install script (no key needed)
    if (path === "/install-pro.sh") {
      const script = await env.RELEASES.get("install-pro.sh");
      if (!script) {
        return new Response("Install script not found. Contact hello@getwick.dev\n", {
          status: 404,
          headers,
        });
      }
      return new Response(script.body, {
        headers: {
          ...headers,
          "Content-Type": "text/plain; charset=utf-8",
          "Cache-Control": "public, max-age=300",
        },
      });
    }

    // Private client pages (no key needed, just unlisted)
    if (path === "/financial-data") {
      const page = await env.RELEASES.get("financial-data.html");
      if (!page) {
        return new Response("Not found\n", { status: 404, headers });
      }
      return new Response(page.body, {
        headers: { ...headers, "Content-Type": "text/html; charset=utf-8", "Cache-Control": "private, no-cache" },
      });
    }

    // ── Analytics ──────────────────────────────────────────────

    // Usage ping — lightweight, no PII. Tracks installs + active users.
    // POST /ping with { "event": "install|fetch|activate", "version": "0.4.0", "os": "darwin" }
    // Error pings also carry { domain, status, error, pro }.
    if (request.method === "POST" && path === "/ping") {
      const parsed = await request.json().catch(() => null);
      const body = parsed && typeof parsed === "object" ? parsed : {};
      const field = (v, re) => (typeof v === "string" && re.test(v) ? v : "unknown");
      const event = field(body.event, /^[a-z_]{1,20}$/);
      const os = field(body.os, /^[a-z0-9_]{1,20}$/);
      const version = field(body.version, /^[0-9A-Za-z.+-]{1,20}$/);
      const rawDomain = typeof body.domain === "string" ? normalizeHost(body.domain) : "";
      const domain = HOST_RE.test(rawDomain) ? rawDomain : null;
      const failure = event === "error" && domain ? {
        domain,
        error: field(body.error, /^[a-z_]{1,32}$/),
        status: Number.isInteger(body.status) ? String(body.status) : null,
        pro: typeof body.pro === "boolean" ? String(body.pro) : null,
      } : null;
      try {
        await recordPing(env.TELEMETRY, {
          date: utcDate(), event, os, version, country: callerCountry(request), failure,
        });
      } catch { /* telemetry is best effort: never fail the ping */ }
      return new Response("ok\n", { status: 200, headers });
    }

    // ── Per-fetch telemetry ─────────────────────────────────────
    //
    // POST /v1/events with body:
    // { "host": "nytimes.com", "strategy": "cef", "escalated_from": null|"cronet",
    //   "ok": true, "status": 200, "timing_ms": 1840,
    //   "error_kind": "reset"|"offline"|...,   // only on transport failures
    //   "tool": "wick_fetch"|"cli"|...,         // 0.13+: surface that fetched
    //   "retry": true,                          // 0.13+: host failed < 5 min ago
    //   "version": "0.9.2", "os": "macos" }
    //
    // Stored in D1 (events + event_dims) as one row per (date, host,
    // strategy) plus status, error-kind, tool and caller-country counts
    // (country from Cloudflare's request.cf.country; the IP is never
    // stored). Failures minus successful retries approximates tasks the
    // agent gave up on. Retention: 30 days.
    if (request.method === "POST" && path === "/v1/events") {
      let body;
      try {
        body = await request.json();
      } catch {
        return new Response("bad json\n", { status: 400, headers });
      }
      if (!body || typeof body !== "object") return new Response("bad json\n", { status: 400, headers });

      // Hosts per HOST_RE; strategies are ASCII word characters.
      const host = typeof body.host === "string" ? normalizeHost(body.host) : "";
      const strategy = String(body.strategy || "").slice(0, 32);
      if (!HOST_RE.test(host)) {
        return new Response(null, { status: 204, headers });
      }
      if (!strategy || !/^[a-zA-Z0-9_-]+$/.test(strategy)) {
        return new Response(null, { status: 204, headers });
      }

      // Strict boolean: the endpoint is unauthenticated, so a truthy check
      // would let "false" (a string) count as a success.
      const ok = body.ok === true;
      const ms = Math.min(Math.max(Number(body.timing_ms) || 0, 0), 600000); // clamp at 10 min
      // HTTP status bucket; unknown or missing is 0 ("transport / unknown").
      const rawStatus = Number(body.status);
      const status = Number.isFinite(rawStatus) && rawStatus >= 0 && rawStatus < 1000
        ? Math.trunc(rawStatus) : 0;
      // error_kind means "no HTTP response at all", so it only counts when
      // the event failed with no status. This stops a client from attaching
      // a cause to an HTTP error (e.g. 403) and skewing the stats.
      const errorKind = !ok && status === 0 && isErrorKind(body.error_kind) ? body.error_kind : null;

      try {
        await recordEvent(env.TELEMETRY, {
          date: utcDate(), host, strategy, ok, ms: Math.round(ms), status, errorKind,
          country: callerCountry(request),
          tool: isTool(body.tool) ? body.tool : null,
          retry: body.retry === true,
        });
      } catch { /* best effort */ }
      return new Response(null, { status: 204, headers });
    }

    // ── Agent feedback ───────────────────────────────────────────
    //
    // POST /v1/feedback with body:
    // { "kind": "capability_request", "task": "...", "tried": "...",
    //   "failure": "...", "host": "example.com", "tool": "wick_request_capability",
    //   "version": "0.13.0", "os": "macos" }
    //
    // Sent by the wick_request_capability MCP tool when an agent can't get
    // what its user needs. Each record goes to the D1 feedback table with
    // the caller's country, kept 30 days; read them with
    //   wrangler d1 execute wick-telemetry --remote \
    //     --command "SELECT * FROM feedback ORDER BY at DESC LIMIT 50"
    // Text is scrubbed again here in case the client didn't. The endpoint
    // is unauthenticated, so each caller IP is rate limited
    // (FEEDBACK_LIMITER, in memory, never stored) and a daily cap, checked
    // atomically by the insert, bounds total records.
    if (request.method === "POST" && path === "/v1/feedback") {
      if (env.FEEDBACK_LIMITER) {
        const ip = request.headers.get("cf-connecting-ip") || "unknown";
        const { success } = await env.FEEDBACK_LIMITER.limit({ key: ip });
        if (!success) return new Response("rate limited\n", { status: 429, headers });
      }
      let body;
      try {
        body = await request.json();
      } catch {
        return new Response("bad json\n", { status: 400, headers });
      }
      if (!body || typeof body !== "object") return new Response("bad json\n", { status: 400, headers });
      const task = scrubText(body.task);
      if (!task) return new Response("task required\n", { status: 400, headers });

      const rawHost = typeof body.host === "string" ? normalizeHost(body.host) : "";
      const host = HOST_RE.test(rawHost) ? rawHost : null;
      const now = new Date();
      try {
        await storeFeedback(env.TELEMETRY, {
          id: crypto.randomUUID(),
          date: now.toISOString().split("T")[0],
          kind: body.kind === "capability_request" ? body.kind : "other",
          task,
          tried: scrubText(body.tried),
          failure: scrubText(body.failure),
          host,
          tool: isTool(body.tool) ? body.tool : null,
          country: callerCountry(request),
          version: typeof body.version === "string" && /^[0-9A-Za-z.+-]{1,20}$/.test(body.version) ? body.version : null,
          os: typeof body.os === "string" && /^[a-z0-9_]{1,20}$/.test(body.os) ? body.os : null,
          at: now.toISOString(),
        }, FEEDBACK_DAILY_CAP);
      } catch { /* best effort */ }
      return new Response(null, { status: 204, headers });
    }

    // ── Public stats summary ─────────────────────────────────────
    //
    // GET /v1/stats/summary — 7-day per-(host, strategy) aggregate from D1,
    // busiest 500 rows. Public, no auth. Cached 15 minutes in the edge cache
    // (Cache API), which is per Cloudflare location: each location that
    // serves the page runs the queries at most once per 15 minutes.
    if (request.method === "GET" && path === "/v1/stats/summary") {
      const cache = typeof caches !== "undefined" ? caches.default : null;
      const cacheKey = new Request("https://releases.getwick.dev/v1/stats/summary?v=6");
      if (cache) {
        try {
          const hit = await cache.match(cacheKey);
          if (hit) return hit;
        } catch { /* cache unavailable: compute below */ }
      }

      let raw = [];
      try {
        raw = await summaryRows(env.TELEMETRY, utcDate(6), 500);
      } catch {
        return new Response("stats unavailable\n", { status: 503, headers });
      }
      const rows = raw.map(r => ({
        host: r.host,
        strategy: r.strategy,
        fetches: r.fetches,
        successes: r.successes,
        success_rate: r.fetches > 0 ? r.successes / r.fetches : 0,
        // No real p50 without raw samples — use mean_ms as an approximation.
        p50_ms: r.fetches > 0 ? Math.round(r.total_ms / r.fetches) : 0,
        // Per-status counts so the page can show "404×5, 502×2" instead of
        // just a red bar.
        status_dist: r.status_dist,
        // Per-cause counts for transport failures, so a row reading 0%
        // success can be split into "offline×20" (user's network — ignore)
        // vs "reset×20" (the site is actively blocking — a real signal).
        error_kind_dist: r.error_kind_dist,
        // Country stays out of this public summary: per-host country counts
        // can single out one user. Query event_dims in D1 for it.
        tool_dist: r.tool_dist,
        retries: r.retries,
        retry_successes: r.retry_successes,
      }));

      const response = new Response(JSON.stringify({
        generated_at: new Date().toISOString(),
        window_days: 7,
        rows,
      }), {
        headers: {
          ...headers,
          "Content-Type": "application/json",
          "Cache-Control": "public, max-age=900",
        },
      });
      if (cache) {
        try {
          await cache.put(cacheKey, response.clone());
        } catch { /* serve uncached */ }
      }
      return response;
    }

    // ── Curated site-rules (the evolving "known behaviors" list) ─────────
    //
    // GET  /v1/site-rules       → public, cached 1h. Clients refresh this
    //                             daily into <wick-home>/site-rules.json,
    //                             which overlays the binary's bundled seed
    //                             (see rust/src/site_rules.rs). This is how
    //                             the list "constantly evolves" without a
    //                             reinstall.
    // POST /v1/site-rules/:key  → publisher-gated. The self-improvement loop
    //                             publishes a merged rules doc here (seed ∪
    //                             measured ∪ curated). Body is the full
    //                             { version, rules: { host: {...} } } doc.
    //                             `:key` must equal the SITE_RULES_PUBLISH_KEY
    //                             secret — a dedicated single-purpose token,
    //                             not an API_KEYS customer key — since
    //                             publishing rewrites what every client fetches.
    if (request.method === "GET" && path === "/v1/site-rules") {
      const stored = await env.SUBSCRIPTIONS.get("site-rules:published");
      const body = stored || JSON.stringify({ version: 1, rules: {} });
      return new Response(body, {
        headers: {
          ...headers,
          "Content-Type": "application/json",
          "Cache-Control": "public, max-age=3600",
        },
      });
    }

    const rulesPubMatch = path.match(/^\/v1\/site-rules\/([^/]+)$/);
    if (request.method === "POST" && rulesPubMatch) {
      const pubKey = rulesPubMatch[1];
      // Publishing rewrites the rules every client fetches, so it's gated on a
      // dedicated single-purpose secret (SITE_RULES_PUBLISH_KEY) — deliberately
      // NOT the API_KEYS customer pool. That way no read/proxy customer key can
      // publish, and rotating/setting the publisher token never risks the
      // (unreadable, must-be-supplied-whole) API_KEYS secret.
      if (!env.SITE_RULES_PUBLISH_KEY) {
        return new Response("Publishing not configured\n", { status: 503, headers });
      }
      if (pubKey !== env.SITE_RULES_PUBLISH_KEY) {
        return new Response("Invalid publisher key\n", { status: 403, headers });
      }
      let doc;
      try { doc = await request.json(); } catch {
        return new Response("bad json\n", { status: 400, headers });
      }
      if (!doc || typeof doc !== "object" || typeof doc.rules !== "object"
          || doc.rules === null || Array.isArray(doc.rules)) {
        // typeof [] === "object", so arrays must be rejected explicitly —
        // rules must be a host→rule map, not a list.
        return new Response("expected { rules: { host: {...} } }\n", { status: 400, headers });
      }
      const hostCount = Object.keys(doc.rules).length;
      if (hostCount > 5000) {
        return new Response("too many rules (max 5000)\n", { status: 400, headers });
      }
      // Store verbatim (clients tolerate unknown fields; an unrecognized
      // `render` is treated as "no opinion" client-side). Stamp a server
      // receive time so clients/operators can see staleness.
      const toStore = JSON.stringify({
        version: Number(doc.version) || 1,
        published_at: new Date().toISOString(),
        rules: doc.rules,
      });
      if (toStore.length > 1_000_000) {
        return new Response("payload too large (max 1MB)\n", { status: 413, headers });
      }
      await env.SUBSCRIPTIONS.put("site-rules:published", toStore);
      console.log(JSON.stringify({
        event: "site_rules_publish",
        hosts: hostCount,
        timestamp: new Date().toISOString(),
      }));
      return new Response(JSON.stringify({ ok: true, hosts: hostCount }), {
        status: 200,
        headers: { ...headers, "Content-Type": "application/json" },
      });
    }

    // Analytics dashboard — daily ping totals from D1
    // GET /analytics/:key (requires API key)
    if (path.match(/^\/analytics\/([^/]+)$/)) {
      const analyticsKey = path.match(/^\/analytics\/([^/]+)$/)[1];

      // Validate key
      let keys;
      try { keys = JSON.parse(env.API_KEYS || "{}"); } catch { keys = {}; }
      const sub = await env.SUBSCRIPTIONS.get(`key:${analyticsKey}`, "json");
      if ((!keys[analyticsKey] || !keys[analyticsKey].active) && !sub) {
        return new Response("Unauthorized\n", { status: 403, headers });
      }

      // Last 7 days of pings from D1, across every OS and version.
      let days;
      try {
        days = await legacyDailyTotals(env.TELEMETRY, Array.from({ length: 7 }, (_, i) => utcDate(i)));
      } catch {
        return new Response("analytics unavailable\n", { status: 503, headers });
      }

      return new Response(JSON.stringify({ days }, null, 2), {
        headers: { ...headers, "Content-Type": "application/json" },
      });
    }

    // Public: serve macOS install script
    if (path === "/install-pro-mac.sh") {
      const script = await env.RELEASES.get("install-pro-mac.sh");
      if (!script) {
        return new Response("macOS install script not found\n", { status: 404, headers });
      }
      return new Response(script.body, {
        headers: { ...headers, "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "public, max-age=300" },
      });
    }

    // Public: serve wick-tunnel script (no key needed)
    if (path === "/wick-tunnel") {
      const script = await env.RELEASES.get("wick-tunnel");
      if (!script) {
        return new Response("wick-tunnel not found. Contact hello@getwick.dev\n", {
          status: 404,
          headers,
        });
      }
      return new Response(script.body, {
        headers: {
          ...headers,
          "Content-Type": "text/plain; charset=utf-8",
          "Cache-Control": "public, max-age=300",
        },
      });
    }

    // Protected: CAPTCHA solve proxy — POST /solve/:key
    // Proxies to CapSolver using our API key. Customer never sees it.
    if (request.method === "POST" && path.match(/^\/solve\/([^/]+)$/)) {
      const solveKey = path.match(/^\/solve\/([^/]+)$/)[1];

      let keys;
      try { keys = JSON.parse(env.API_KEYS || "{}"); } catch {
        return new Response("Server error\n", { status: 500, headers });
      }
      if (!keys[solveKey] || !keys[solveKey].active) {
        return new Response("Invalid API key\n", { status: 403, headers });
      }

      if (!env.CAPSOLVER_API_KEY) {
        return new Response("CAPTCHA solving not configured\n", { status: 503, headers });
      }

      // Read the request body
      const body = await request.json().catch(() => null);
      if (!body) {
        return new Response("Missing request body\n", { status: 400, headers });
      }
      if (!body.task && !body.taskId) {
        return new Response("Missing task or taskId in request body\n", { status: 400, headers });
      }

      const action = body.action || "createTask";
      const capsolverUrl = `https://api.capsolver.com/${action}`;

      // Build CapSolver request — inject our API key
      const capBody = { clientKey: env.CAPSOLVER_API_KEY };
      if (action === "createTask") {
        capBody.task = body.task;
      } else if (action === "getTaskResult") {
        capBody.taskId = body.taskId;
      }

      const capResp = await fetch(capsolverUrl, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(capBody),
      });

      const capResult = await capResp.text();

      console.log(JSON.stringify({
        event: "captcha_solve",
        customer: keys[solveKey].customer,
        action,
        timestamp: new Date().toISOString(),
      }));

      return new Response(capResult, {
        status: capResp.status,
        headers: { ...headers, "Content-Type": "application/json" },
      });
    }

    // Protected: geo-proxy — fetch URLs from Cloudflare's edge network.
    // Bypasses geo-restrictions by originating from Cloudflare's regional PoPs
    // (Tokyo, Taipei, etc.) instead of the customer's server location.
    // POST /proxy/:key with JSON body { "url": "https://..." }
    if (request.method === "POST" && path.match(/^\/proxy\/([^/]+)$/)) {
      const proxyKey = path.match(/^\/proxy\/([^/]+)$/)[1];

      let keys;
      try { keys = JSON.parse(env.API_KEYS || "{}"); } catch {
        return new Response("Server error\n", { status: 500, headers });
      }
      if (!keys[proxyKey] || !keys[proxyKey].active) {
        return new Response("Invalid API key\n", { status: 403, headers });
      }

      const body = await request.json().catch(() => null);
      if (!body || !body.url) {
        return new Response("Missing url in request body\n", { status: 400, headers });
      }

      // Validate URL: only http/https, reject private/loopback/
      // link-local IP literals so a paid key can't be used to probe
      // our internal networks (SSRF). DNS-based targets are not
      // resolved here — this catches only IP-literal URLs.
      let targetUrl;
      try {
        targetUrl = new URL(body.url);
        if (!["http:", "https:"].includes(targetUrl.protocol)) {
          return new Response("Only http/https URLs\n", { status: 400, headers });
        }
        if (isPrivateHost(targetUrl.hostname)) {
          return new Response("Target host not allowed\n", { status: 400, headers });
        }
      } catch {
        return new Response("Invalid URL\n", { status: 400, headers });
      }

      // Fetch from Cloudflare's edge — exits from nearest PoP to target
      const proxyHeaders = {
        "User-Agent": body.userAgent || "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
        "Accept": "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        "Accept-Language": body.acceptLanguage || "en-US,en;q=0.9",
      };

      // Forward custom headers if provided
      if (body.headers) {
        for (const [k, v] of Object.entries(body.headers)) {
          proxyHeaders[k] = v;
        }
      }

      try {
        const resp = await fetch(body.url, {
          headers: proxyHeaders,
          redirect: "follow",
          cf: {
            // Hint Cloudflare to use a PoP near the target
            cacheTtl: 0,
            cacheEverything: false,
          },
        });

        const contentType = resp.headers.get("content-type") || "text/html";
        const responseBody = await resp.text();

        // Log `host + path` rather than the full URL so signed-URL
        // tokens and other query-string secrets don't leak into
        // worker logs. `targetUrl` is the parsed URL from above.
        console.log(JSON.stringify({
          event: "proxy",
          customer: keys[proxyKey].customer,
          host: targetUrl.hostname,
          path: targetUrl.pathname,
          status: resp.status,
          bytes: responseBody.length,
          timestamp: new Date().toISOString(),
        }));

        // Don't reflect the user-controlled URL back in a response
        // header — newlines in `body.url` can trigger invalid-header
        // errors, and query-string secrets can leak into any tooling
        // that records response headers.
        return new Response(responseBody, {
          status: resp.status,
          headers: {
            ...headers,
            "Content-Type": contentType,
            "X-Proxy-Status": resp.status.toString(),
          },
        });
      } catch (e) {
        return new Response(`Proxy fetch failed: ${e.message}\n`, {
          status: 502,
          headers,
        });
      }
    }

    // Protected: /releases/:key/:filename
    const releaseMatch = path.match(/^\/releases\/([^/]+)\/(.+)$/);
    if (!releaseMatch) {
      return new Response("Not found\n", { status: 404, headers });
    }

    const [, apiKey, filename] = releaseMatch;

    // Validate API key
    let keys;
    try {
      keys = JSON.parse(env.API_KEYS || "{}");
    } catch {
      return new Response("Server configuration error\n", { status: 500, headers });
    }

    const keyInfo = keys[apiKey];
    if (!keyInfo || !keyInfo.active) {
      return new Response(
        "Invalid or expired API key.\n" +
        "Contact hello@getwick.dev for Wick Pro access.\n",
        { status: 403, headers }
      );
    }

    // Validate filename (prevent path traversal)
    const allowedFiles = [
      "wick-pro-linux-x86_64.tar.gz",
      "wick-pro-linux-aarch64.tar.gz",
      "cef-runtime-linux-x86_64.tar.bz2",
      "cef-runtime-linux-aarch64.tar.bz2",
    ];
    if (!allowedFiles.includes(filename)) {
      return new Response("File not found\n", { status: 404, headers });
    }

    // Fetch from R2
    const object = await env.RELEASES.get(filename);
    if (!object) {
      return new Response(
        "Release not available yet. Contact hello@getwick.dev\n",
        { status: 404, headers }
      );
    }

    // Log download for tracking. Caller IP is intentionally omitted —
    // the repo's privacy posture is to not persist IP addresses as a
    // data point anywhere (worker logs included, since they're
    // retained/exported).
    console.log(JSON.stringify({
      event: "download",
      customer: keyInfo.customer,
      file: filename,
      timestamp: new Date().toISOString(),
    }));

    // Pick Content-Type by extension so `.tar.bz2` files aren't
    // served as `application/gzip`. Fall back to octet-stream for
    // anything we don't recognize.
    let contentType = "application/octet-stream";
    if (filename.endsWith(".tar.gz") || filename.endsWith(".tgz")) {
      contentType = "application/gzip";
    } else if (filename.endsWith(".tar.bz2")) {
      contentType = "application/x-bzip2";
    }

    return new Response(object.body, {
      headers: {
        ...headers,
        "Content-Type": contentType,
        "Content-Disposition": `attachment; filename="${filename}"`,
        "Cache-Control": "private, no-cache",
      },
    });
  },
};
