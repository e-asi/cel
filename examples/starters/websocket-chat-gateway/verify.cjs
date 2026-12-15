#!/usr/bin/env node
// Real WebSocket + pg room broadcast verification for websocket-chat-gateway.
const path = require("path");
const { execFileSync } = require("child_process");

function getCelBin() {
  const idx = process.argv.indexOf("--cel");
  if (idx !== -1 && process.argv[idx + 1]) return process.argv[idx + 1];
  return path.resolve(__dirname, "../../../target/debug/cel");
}

const cel = getCelBin();
const entry = path.join(__dirname, "src/chat_hub.cer");
const out = execFileSync(cel, ["run", entry, "--allow-io", "--", "ws"], { encoding: "utf8" }).trim();
if (!out.includes("room[lobby]:hello-room")) {
  console.error("FAIL websocket-chat-gateway verify:", out);
  process.exit(1);
}
console.log("PASS websocket-chat-gateway verify: real std/ws + std/pg room broadcast ->", out);
