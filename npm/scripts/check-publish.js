// prepublishOnly guard: the launcher refuses to install a binary without a
// matching checksum, so a package published without checksums.json (it is
// written by the release workflow, and gitignored) would be broken for
// everyone. Publish only from .github/workflows/release.yml.
"use strict";

const fs = require("fs");
const path = require("path");

const root = path.join(__dirname, "..");
const version = require(path.join(root, "package.json")).version;
const file = path.join(root, "checksums.json");
if (!fs.existsSync(file)) {
  console.error("checksums.json is missing: wick-mcp is published by the release workflow (push a v* tag), not by hand.");
  process.exit(1);
}
let sums;
try {
  sums = JSON.parse(fs.readFileSync(file, "utf8"));
} catch (e) {
  console.error(`checksums.json is not valid JSON: ${e.message}`);
  process.exit(1);
}
if (!sums || typeof sums !== "object" || Array.isArray(sums)) {
  console.error("checksums.json must be an object with version and sha256 fields.");
  process.exit(1);
}
const missing = ["wick-darwin-arm64.tar.gz", "wick-linux-amd64.tar.gz", "wick-linux-arm64.tar.gz"].filter(f => !/^[0-9a-f]{64}$/.test(sums.sha256?.[f] || ""));
if (sums.version !== version || missing.length) {
  console.error(`checksums.json does not match wick-mcp ${version}: version ${sums.version}, missing ${missing.join(", ") || "none"}.`);
  process.exit(1);
}
