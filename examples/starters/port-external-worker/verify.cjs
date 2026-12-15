#!/usr/bin/env node
// Real external subprocess verification for port-external-worker using --allow-port /bin/cat.
const path = require("path");
const { execFileSync } = require("child_process");

function getCelBin() {
  const idx = process.argv.indexOf("--cel");
  if (idx !== -1 && process.argv[idx + 1]) return process.argv[idx + 1];
  return path.resolve(__dirname, "../../../target/debug/cel");
}

const cel = getCelBin();
const entry = path.join(__dirname, "src/worker_pool.cer");
const out = execFileSync(
  cel,
  ["run", entry, "--allow-port", "/bin/cat", "--", "hello-from-port"],
  { encoding: "utf8" }
).trim();
if (!out.includes("hello-from-port")) {
  console.error("FAIL port-external-worker verify:", out);
  process.exit(1);
}
console.log("PASS port-external-worker verify: real /bin/cat port subprocess ->", out);
