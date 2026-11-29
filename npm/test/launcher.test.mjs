// Tests the npm launcher end to end without the network: a local HTTP
// server serves a fake release tarball, and each case runs bin/wick from a
// fresh copy of the package. `node npm/test/launcher.test.mjs`
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, realpathSync, writeFileSync, existsSync, chmodSync, rmSync, utimesSync } from "node:fs";
import { createServer } from "node:http";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

const pkgDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const { ASSETS, PLATFORM, VERSION } = createRequire(import.meta.url)(join(pkgDir, "lib/install.js"));
const asset = ASSETS[PLATFORM];
if (!asset) {
  console.log(`launcher tests skipped: no asset for ${PLATFORM}`);
  process.exit(0);
}

// A fake release tarball whose `wick` prints its args (and library path)
// and exits with the code given after "exit".
const work = mkdtempSync(join(tmpdir(), "wick-launcher-"));
const src = join(work, "src");
mkdirSync(src);
writeFileSync(join(src, "wick"), `#!/bin/sh
echo "fake-wick $*"
[ -n "$LD_LIBRARY_PATH" ] && echo "ld=$LD_LIBRARY_PATH" >&2
echo "launcher=$WICK_LAUNCHER" >&2
echo "node=$WICK_LAUNCHER_NODE" >&2
[ "$1" = "exit" ] && exit "$2"
[ "$1" = "sleep" ] && exec sleep 5
exit 0
`);
chmodSync(join(src, "wick"), 0o755);
if (asset.lib) writeFileSync(join(src, "libcronet.so"), "fake");
const tarball = join(work, asset.file);
execFileSync("tar", ["czf", tarball, "-C", src, "."]);
const good = readFileSync(tarball);
const goodSha = createHash("sha256").update(good).digest("hex");

let hits = 0;
const server = createServer((req, res) => {
  if (req.url === `/redirect/${asset.file}`) {
    res.writeHead(302, { Location: `/assets/${asset.file}` });
    return res.end();
  }
  if (req.url === `/slow/${asset.file}`) {
    // Sends headers and a first chunk, then hangs (until the test kills
    // the launcher).
    res.writeHead(200);
    res.write(good.subarray(0, 10));
    return;
  }
  if (req.url === `/assets/${asset.file}`) {
    hits++;
    res.writeHead(200);
    return res.end(good);
  }
  res.writeHead(404);
  res.end();
});
await new Promise(r => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}`;

// https.get won't speak plain http, so tests point the launcher at an http
// server through a tiny shim: rewrite the module's https to http.
function freshPackage({ checksum = goodSha } = {}) {
  const dir = mkdtempSync(join(work, "pkg-"));
  const skip = new Set(["dist", "test", "checksums.json", "mcp-publisher"]);
  cpSync(pkgDir, dir, { recursive: true, filter: s => !skip.has(relative(pkgDir, s).split(sep)[0]) });
  const lib = join(dir, "lib/install.js");
  writeFileSync(lib, readFileSync(lib, "utf8").replace('require("https")', 'require("http")'));
  if (checksum) writeFileSync(join(dir, "checksums.json"), JSON.stringify({ version: VERSION, sha256: { [asset.file]: checksum } }));
  return dir;
}

function run(dir, args, extraEnv = {}) {
  return new Promise(resolve => {
    const child = spawn(process.execPath, [join(dir, "bin/wick"), ...args], {
      env: { ...process.env, HOME: join(dir, "home"), WICK_NPM_DOWNLOAD_BASE: `${base}/redirect`, ...extraEnv },
    });
    let out = "", err = "";
    child.stdout.on("data", d => (out += d));
    child.stderr.on("data", d => (err += d));
    child.on("exit", code => resolve({ code, out, err }));
  });
}

try {
  // First run downloads (through a redirect), verifies, installs, and runs;
  // stdout carries only the binary's output.
  const pkg = freshPackage();
  let r = await run(pkg, ["serve", "--mcp"]);
  assert.equal(r.code, 0, r.err);
  assert.equal(r.out, "fake-wick serve --mcp\n");
  assert.match(r.err, /downloading Wick/);
  assert.ok(existsSync(join(pkg, "dist", VERSION, PLATFORM, "wick")));
  // The binary learns the launcher's real path inside node_modules/wick-mcp
  // (pnpm aside, see stableLauncher) and a node to run it with, for
  // `wick setup`.
  assert.ok(r.err.includes(`launcher=${realpathSync(join(pkg, "bin/wick"))}`), r.err);
  assert.match(r.err, /node=\S*node/);
  if (asset.lib) assert.ok(r.err.includes(`ld=${join(pkg, "dist", VERSION, PLATFORM)}`), r.err);

  // Later runs reuse it, and exit codes pass through.
  const before = hits;
  r = await run(pkg, ["exit", "7"]);
  assert.equal(r.code, 7);
  assert.equal(hits, before, "second run must not download again");
  assert.doesNotMatch(r.err, /downloading/);

  // Concurrent first runs both succeed.
  const pkg2 = freshPackage();
  const both = await Promise.all([run(pkg2, ["a"]), run(pkg2, ["b"])]);
  assert.deepEqual(both.map(x => x.code), [0, 0], both.map(x => x.err).join("\n"));
  assert.deepEqual(both.map(x => x.out).sort(), ["fake-wick a\n", "fake-wick b\n"]);

  // Temp dirs left by a killed first run are swept once a day old, even
  // after the binary is installed; recent ones (maybe a live download) stay.
  const parent = join(pkg, "dist", VERSION);
  mkdirSync(join(parent, ".tmp-old"), { recursive: true });
  const old = new Date(Date.now() - 2 * 86400000);
  utimesSync(join(parent, ".tmp-old"), old, old);
  mkdirSync(join(parent, ".tmp-recent"));
  await run(pkg, ["noop"]);
  assert.ok(!existsSync(join(parent, ".tmp-old")), "day-old temp dir should be swept");
  assert.ok(existsSync(join(parent, ".tmp-recent")), "recent temp dir must be kept");

  // Killed mid-download (an MCP client giving up at startup): the partial
  // download is removed.
  const slow = freshPackage();
  const slowParent = join(slow, "dist", VERSION);
  const temps = () => (existsSync(slowParent) ? readdirSync(slowParent).filter(n => n.startsWith(".tmp-")) : []);
  let sawTemp = false;
  const killed = await new Promise(resolve => {
    const child = spawn(process.execPath, [join(slow, "bin/wick"), "x"], {
      env: { ...process.env, HOME: join(slow, "home"), WICK_NPM_DOWNLOAD_BASE: `${base}/slow` },
    });
    let err = "";
    let scheduled = false, timer = null;
    child.on("exit", () => clearTimeout(timer));
    child.stderr.on("data", d => {
      err += d;
      if (!scheduled && /downloading/.test(err)) {
        scheduled = true;
        timer = setTimeout(() => {
          sawTemp = temps().length > 0;
          child.kill("SIGTERM");
        }, 200);
      }
    });
    child.on("exit", (code, signal) => resolve({ code, signal }));
  });
  assert.ok(sawTemp, "a temp dir should exist mid-download");
  assert.ok(killed.signal === "SIGTERM" || killed.code === 143, JSON.stringify(killed));
  assert.deepEqual(temps(), []);
  assert.ok(!existsSync(join(slow, "home", ".wick")), "nothing should fall back to HOME");

  // A stub tar that marks when it starts, sleeps, then runs the real tar.
  const stubDir = join(work, "slowtar");
  mkdirSync(stubDir, { recursive: true });
  const realTar = execFileSync("sh", ["-c", "command -v tar"], { encoding: "utf8" }).trim();
  writeFileSync(join(stubDir, "tar"), '#!/bin/sh\n: > "$TAR_MARKER"\nsleep 2\nexec "$REAL_TAR" "$@"\n');
  chmodSync(join(stubDir, "tar"), 0o755);

  // Runs the launcher with the slow tar and sends SIGTERM (to it, or to its
  // whole process group) once tar is running. Returns how it ended.
  function interruptDuringExtract(dir, { group }) {
    const marker = join(dir, "tar-started");
    return new Promise(resolve => {
      const child = spawn(process.execPath, [join(dir, "bin/wick"), "sleep"], {
        detached: group,
        env: { ...process.env, HOME: join(dir, "home"), WICK_NPM_DOWNLOAD_BASE: `${base}/redirect`,
               PATH: `${stubDir}:${process.env.PATH}`, REAL_TAR: realTar, TAR_MARKER: marker },
      });
      let out = "", err = "", sentDuringTar = false;
      const poll = setInterval(() => {
        if (!existsSync(marker)) return;
        clearInterval(poll);
        sentDuringTar = true;
        try {
          if (group) process.kill(-child.pid, "SIGTERM");
          else child.kill("SIGTERM");
        } catch { /* already gone */ }
      }, 50);
      child.stdout.on("data", d => (out += d));
      child.stderr.on("data", d => (err += d));
      child.on("exit", (code, signal) => {
        clearInterval(poll);
        if (group) try { process.kill(-child.pid, "SIGKILL"); } catch { /* group already gone */ }
        resolve({ code, signal, out, err, sentDuringTar });
      });
    });
  }
  const tempsIn = dir => {
    const p = join(dir, "dist", VERSION);
    return existsSync(p) ? readdirSync(p).filter(n => n.startsWith(".tmp-")) : [];
  };

  // SIGTERM to the launcher alone during the extract: tar finishes, the
  // queued signal is delivered just after the server starts and is
  // forwarded to it, and the launcher dies by it. Not lost.
  const ext = freshPackage();
  const a = await interruptDuringExtract(ext, { group: false });
  assert.ok(a.sentDuringTar, "signal should be sent while tar runs");
  assert.ok(existsSync(join(ext, "dist", VERSION, PLATFORM, "wick")), "tar should finish and install");
  assert.ok(a.signal === "SIGTERM" || a.code === 143, JSON.stringify(a));
  assert.deepEqual(tempsIn(ext), []);

  // SIGTERM to the whole process group (Ctrl-C): tar dies too, and the
  // failed extract is reported as the interrupt, with nothing installed.
  const grp = freshPackage();
  const b = await interruptDuringExtract(grp, { group: true });
  assert.ok(b.sentDuringTar, "signal should be sent while tar runs");
  assert.ok(b.signal === "SIGTERM" || b.code === 143, JSON.stringify(b));
  assert.doesNotMatch(b.err, /Command failed/);
  assert.ok(!existsSync(join(grp, "dist", VERSION, PLATFORM)), "an interrupted extract must not install");
  assert.deepEqual(tempsIn(grp), []);

  // A checksum mismatch installs nothing and runs nothing.
  const bad = freshPackage({ checksum: "0".repeat(64) });
  r = await run(bad, ["x"]);
  assert.equal(r.code, 1);
  assert.equal(r.out, "");
  assert.match(r.err, /checksum mismatch/);
  assert.ok(!existsSync(join(bad, "dist", VERSION, PLATFORM)));

  // No checksums.json: refused, unless explicitly allowed for development.
  const none = freshPackage({ checksum: null });
  r = await run(none, ["x"]);
  assert.equal(r.code, 1);
  assert.match(r.err, /refusing to install an unverified binary/);
  r = await run(none, ["x"], { WICK_NPM_ALLOW_UNVERIFIED: "1" });
  assert.equal(r.code, 0, r.err);

  console.log("npm launcher tests passed");
} finally {
  server.close();
  rmSync(work, { recursive: true, force: true });
}
