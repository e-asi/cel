#!/usr/bin/env node
// Verifies game-room-server: real std/supervisor OneForOne crash isolation + reconnect token.
const path = require("path");
const { execFileSync } = require("child_process");

function getCelBin() {
  const idx = process.argv.indexOf("--cel");
  if (idx !== -1 && process.argv[idx + 1]) return process.argv[idx + 1];
  return path.resolve(__dirname, "../../../target/debug/cel");
}

const cel = getCelBin();
const entry = path.join(__dirname, "src/room_server.cer");
const out = execFileSync(cel, ["run", entry, "--", "supervised"], { encoding: "utf8" }).trim();
if (!out.includes("room_a_score=150") || !out.includes("reconnect=true")) {
  console.error("FAIL game-room-server verify:", out);
  process.exit(1);
}
console.log("PASS game-room-server verify: supervisor crash isolation + reconnect ->", out);
