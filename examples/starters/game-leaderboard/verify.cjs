#!/usr/bin/env node
// Verifies game-leaderboard: 200-player zset_table bench + dets disk snapshot reload.
const fs = require("fs");
const os = require("os");
const path = require("path");
const { execFileSync } = require("child_process");

function getCelBin() {
  const idx = process.argv.indexOf("--cel");
  if (idx !== -1 && process.argv[idx + 1]) return process.argv[idx + 1];
  return path.resolve(__dirname, "../../../target/debug/cel");
}

const cel = getCelBin();
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "cel-lb-"));
try {
  const entry = path.join(__dirname, "src/leaderboard.cer");
  const out = execFileSync(
    cel,
    ["run", entry, "--allow-io", "--io-root", tmpDir, "--", "lb.dets"],
    { encoding: "utf8" }
  ).trim();
  if (!out.includes("players=200") || !out.includes("snapshot=ok")) {
    console.error("FAIL game-leaderboard verify:", out);
    process.exit(1);
  }
  console.log("PASS game-leaderboard verify:", out);
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
