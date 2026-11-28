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
// download may take longer than DEADLINE_MS overall.
const STALL_MS = 30000;
const DEADLINE_MS = 600000;

function download(url, dest, redirects = 0, deadline = Date.now() + DEADLINE_MS) {
  return new Promise((resolve, reject) => {
    if (Date.now() > deadline) return reject(new Error(`download took longer than ${DEADLINE_MS / 60000} minutes`));
    const overall = setTimeout(() => req.destroy(new Error(`download took longer than ${DEADLINE_MS / 60000} minutes`)), deadline - Date.now());
    const done = f => (...a) => { clearTimeout(overall); f(...a); };
    resolve = done(resolve);
    reject = done(reject);
    const req = https.get(url, { headers: { "User-Agent": `wick-mcp/${VERSION}` } }, res => {
      if ([301, 302, 303, 307, 308].includes(res.statusCode) && res.headers.location) {
        res.resume();
        if (redirects >= 5) return reject(new Error("too many redirects"));
        return download(new URL(res.headers.location, url).toString(), dest, redirects + 1, deadline).then(resolve, reject);
      }
      if (res.statusCode !== 200) {
        res.resume();
        return reject(new Error(`HTTP ${res.statusCode} for ${url}`));
      }
      const out = fs.createWriteStream(dest);
      res.pipe(out);
      out.on("finish", () => out.close(resolve));
      out.on("error", reject);
      res.on("error", reject);
    });
    req.on("error", reject);
    req.setTimeout(STALL_MS, () => req.destroy(new Error(`download stalled for ${STALL_MS / 1000}s: ${url}`)));
  });
}

// Remove temp dirs left by first runs that were killed mid-download (an MCP
// client giving up during startup, say). Each run records its pid in its
// temp dir; a dir is stale once that process is gone. A dir with no pid
// file (killed before writing it) is stale after DEADLINE_MS.
function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (e) {
    return e.code === "EPERM";
  }
}
function sweepStaleTemps(parent) {
  let names = [];
  try { names = fs.readdirSync(parent); } catch { return; }
  for (const name of names) {
    if (!name.startsWith(".tmp-")) continue;
    const p = path.join(parent, name);
    try {
      let stale;
      try {
        stale = !alive(Number(fs.readFileSync(path.join(p, "pid"), "utf8")));
      } catch {
        stale = Date.now() - fs.lstatSync(p).mtimeMs > DEADLINE_MS;
      }
      if (stale) fs.rmSync(p, { recursive: true, force: true });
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
  fs.writeFileSync(path.join(tmp, "pid"), String(process.pid));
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
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
  return result();
}

module.exports = { ensureBinary, VERSION, PLATFORM, ASSETS };
