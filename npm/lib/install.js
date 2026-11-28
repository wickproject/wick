// Locates the Wick binary for this platform, downloading and verifying it
// on first use, for the `wick` launcher (bin/wick). There is deliberately no
// install script: npm 12 blocks them by default (and warns), so the
// launcher installs on first run instead. Everything it prints goes to
// stderr, because `wick serve --mcp` speaks JSON-RPC on stdout.
"use strict";

const crypto = require("crypto");
const fs = require("fs");
const https = require("https");
const os = require("os");
const path = require("path");
const { execFileSync } = require("child_process");

const PKG_ROOT = path.join(__dirname, "..");
const VERSION = require(path.join(PKG_ROOT, "package.json")).version;
const PLATFORM = `${process.platform}-${process.arch}`;

const ASSETS = {
  "darwin-arm64": { file: "wick-darwin-arm64.tar.gz", lib: false },
  "linux-x64": { file: "wick-linux-amd64.tar.gz", lib: true },
};

// Release assets live on GitHub. WICK_NPM_DOWNLOAD_BASE overrides the base
// URL for tests; the checksum check below still applies to whatever it serves.
function assetUrl(file) {
  const base = process.env.WICK_NPM_DOWNLOAD_BASE ||
    `https://github.com/wickproject/wick/releases/download/v${VERSION}`;
  return `${base}/${file}`;
}

// SHA-256 of each release asset, written by the release workflow into
// checksums.json before `npm publish`. A published package always has it;
// a checkout of the repo does not, and then downloads are refused unless
// WICK_NPM_ALLOW_UNVERIFIED=1 (development only).
function expectedSha256(file) {
  try {
    const sums = JSON.parse(fs.readFileSync(path.join(PKG_ROOT, "checksums.json"), "utf8"));
    if (sums.version === VERSION && typeof sums.sha256?.[file] === "string") return sums.sha256[file];
  } catch { /* missing or unreadable */ }
  return null;
}

function log(msg) {
  process.stderr.write(`wick: ${msg}\n`);
}

function writable(dir) {
  try {
    fs.mkdirSync(dir, { recursive: true });
    fs.accessSync(dir, fs.constants.W_OK);
    return true;
  } catch {
    return false;
  }
}

// Installed binaries go under the package itself when it is writable (the
// usual global and npx installs), else under ~/.wick/npm-bin. Both are keyed
// by version so an upgrade never runs a stale binary.
function installDir() {
  const inPkg = path.join(PKG_ROOT, "dist", VERSION, PLATFORM);
  if (writable(path.dirname(inPkg))) return inPkg;
  return path.join(os.homedir(), ".wick", "npm-bin", VERSION, PLATFORM);
}

// No progress for this long on the socket aborts the download, and no
// download (redirects included) may run past DEADLINE_MS: a link that
// trickles a few bytes every few seconds would otherwise never finish or
// fail. Generous, so slow but working links still complete.
const STALL_MS = 30000;
const DEADLINE_MS = 30 * 60000;

function download(url, dest) {
  return new Promise((resolve, reject) => {
    let req;
    let out;
    const timer = setTimeout(() => fail(new Error(`download took longer than ${DEADLINE_MS / 60000} minutes`)), DEADLINE_MS);
    function fail(err) {
      clearTimeout(timer);
      if (req) req.destroy();
      if (out) out.destroy();
      reject(err);
    }
    function get(u, redirects) {
      try {
        req = https.get(u, { headers: { "User-Agent": `wick-mcp/${VERSION}` } }, res => {
          if ([301, 302, 303, 307, 308].includes(res.statusCode) && res.headers.location) {
            res.resume();
            if (redirects >= 5) return fail(new Error("too many redirects"));
            let next;
            try {
              next = new URL(res.headers.location, u).toString();
            } catch (e) {
              return fail(new Error(`bad redirect from ${u}: ${e.message}`));
            }
            return get(next, redirects + 1);
          }
          if (res.statusCode !== 200) {
            res.resume();
            return fail(new Error(`HTTP ${res.statusCode} for ${u}`));
          }
          out = fs.createWriteStream(dest);
          res.pipe(out);
          out.on("finish", () => out.close(() => { clearTimeout(timer); resolve(); }));
          out.on("error", fail);
          res.on("error", fail);
        });
      } catch (e) {
        return fail(e);
      }
      req.on("error", fail);
      req.setTimeout(STALL_MS, () => fail(new Error(`download stalled for ${STALL_MS / 1000}s: ${u}`)));
    }
    get(url, 0);
  });
}

// Remove temp dirs left by first runs that died mid-download without
// cleaning up (SIGKILL, a crash). Only ones untouched for a day: no live
// download can be that old, since DEADLINE_MS ends every download long
// before. Runs killed by an ordinary signal clean up after themselves
// (see ensureBinary).
const STALE_TEMP_MS = 86400000;
function sweepStaleTemps(parent) {
  let names = [];
  try { names = fs.readdirSync(parent); } catch { return; }
  for (const name of names) {
    if (!name.startsWith(".tmp-")) continue;
    const p = path.join(parent, name);
    try {
      if (Date.now() - fs.lstatSync(p).mtimeMs > STALE_TEMP_MS) fs.rmSync(p, { recursive: true, force: true });
    } catch { /* gone already */ }
  }
}

function sha256(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

/**
 * Returns { bin, env } for running Wick on this machine, downloading and
 * verifying the release asset first if needed. Concurrent first runs are
 * safe: each extracts into its own temp dir and the first rename wins.
 */
async function ensureBinary() {
  const asset = ASSETS[PLATFORM];
  if (!asset) {
    throw new Error(
      `no prebuilt Wick binary for ${PLATFORM} (supported: ${Object.keys(ASSETS).join(", ")}). ` +
      "See https://github.com/wickproject/wick for other install options.");
  }
  const dir = installDir();
  sweepStaleTemps(path.dirname(dir));
  const result = () => ({
    bin: path.join(dir, "wick"),
    env: asset.lib ? { ...process.env, LD_LIBRARY_PATH: [dir, process.env.LD_LIBRARY_PATH].filter(Boolean).join(":") } : process.env,
  });
  if (fs.existsSync(path.join(dir, "wick"))) return result();

  const want = expectedSha256(asset.file);
  if (!want && process.env.WICK_NPM_ALLOW_UNVERIFIED !== "1") {
    throw new Error(`no checksum for ${asset.file} in this package; refusing to install an unverified binary`);
  }

  fs.mkdirSync(path.dirname(dir), { recursive: true });
  const tmp = fs.mkdtempSync(path.join(path.dirname(dir), ".tmp-"));
  // An MCP client that gives up during startup kills us mid-download:
  // remove the partial download before exiting.
  const signals = ["SIGINT", "SIGTERM", "SIGHUP"];
  const onSignal = sig => {
    try {
      fs.rmSync(tmp, { recursive: true, force: true });
    } catch { /* the day-old sweep gets it */ }
    // Die by the same signal so our parent sees an interrupt, not an exit.
    for (const s of signals) process.removeListener(s, onSignal);
    process.kill(process.pid, sig);
    setImmediate(() => process.exit(128 + (os.constants.signals[sig] || 0)));
  };
  for (const sig of signals) process.once(sig, onSignal);
  try {
    const tarball = path.join(tmp, asset.file);
    log(`downloading Wick ${VERSION} for ${PLATFORM} (first run only)...`);
    await download(assetUrl(asset.file), tarball);
    if (want) {
      const got = sha256(tarball);
      if (got !== want) throw new Error(`checksum mismatch for ${asset.file}: expected ${want}, got ${got}`);
    }
    const stage = path.join(tmp, "x");
    fs.mkdirSync(stage);
    execFileSync("tar", ["xzf", tarball, "-C", stage], { stdio: ["ignore", "ignore", "inherit"] });
    const bin = path.join(stage, "wick");
    if (!fs.existsSync(bin)) throw new Error(`${asset.file} has no wick binary`);
    fs.chmodSync(bin, 0o755);
    try {
      fs.renameSync(stage, dir);
    } catch (e) {
      // Another process installed it first; theirs is just as good.
      if (!fs.existsSync(path.join(dir, "wick"))) throw e;
    }
    log("installed.");
    // The checksum, tar and rename above are synchronous, so a signal that
    // arrived during them is still queued. Let the event loop deliver it to
    // onSignal before removing the handlers, or it would be lost and we'd
    // go on to start the server.
    await new Promise(resolve => setImmediate(resolve));
  } finally {
    for (const sig of signals) process.removeListener(sig, onSignal);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
  return result();
}

module.exports = { ensureBinary, VERSION, PLATFORM, ASSETS };
