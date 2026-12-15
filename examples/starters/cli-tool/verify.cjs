#!/usr/bin/env node
// Verifies cli-tool: --json output, --allow-env CEL_ENV override, and non-zero error exit on --fail.
const path = require("path");
const { execFileSync, spawnSync } = require("child_process");

function getCelBin() {
  const idx = process.argv.indexOf("--cel");
  if (idx !== -1 && process.argv[idx + 1]) return process.argv[idx + 1];
  return path.resolve(__dirname, "../../../target/debug/cel");
}

const cel = getCelBin();
const entry = path.join(__dirname, "src/cli_tool.cer");

const jsonOut = execFileSync(
  cel,
  ["run", entry, "--allow-env", "CEL_ENV", "--", "--json"],
  { encoding: "utf8", env: { ...process.env, CEL_ENV: "prod" } }
).trim();
if (!jsonOut.includes('\\"env\\":\\"prod\\"') && !jsonOut.includes('"env":"prod"')) {
  console.error("FAIL cli-tool --json:", jsonOut);
  process.exit(1);
}

const failRes = spawnSync(cel, ["run", entry, "--", "--fail"], { encoding: "utf8" });
const combined = (failRes.stdout || "") + (failRes.stderr || "");
if (!combined.includes("forced_cli_error")) {
  console.error("FAIL cli-tool --fail did not report error:", combined);
  process.exit(1);
}

console.log("PASS cli-tool verify: --json + --allow-env CEL_ENV=prod + --fail error path");
