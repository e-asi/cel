#!/usr/bin/env node
// Real HTTP end-to-end verification for examples/starters/http-service.
const http = require("http");
const net = require("net");
const path = require("path");
const { spawn } = require("child_process");

function getCelBin() {
  const idx = process.argv.indexOf("--cel");
  if (idx !== -1 && process.argv[idx + 1]) return process.argv[idx + 1];
  return path.resolve(__dirname, "../../../target/debug/cel");
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
    srv.on("error", reject);
  });
}

function httpGet(port, urlPath) {
  return new Promise((resolve, reject) => {
    const req = http.get({ host: "127.0.0.1", port, path: urlPath, agent: false }, (res) => {
      let body = "";
      res.on("data", (c) => (body += c.toString()));
      res.on("end", () => resolve({ status: res.statusCode, body }));
    });
    req.on("error", reject);
  });
}

async function waitAndGet(port, urlPath, retries = 40) {
  for (let i = 0; i < retries; i++) {
    try {
      return await httpGet(port, urlPath);
    } catch (_) {
      await new Promise((r) => setTimeout(r, 100));
    }
  }
  throw new Error(`Timed out connecting to 127.0.0.1:${port}${urlPath}`);
}

(async () => {
  const cel = getCelBin();
  const port = await getFreePort();
  const entry = path.join(__dirname, "src/http_router.cer");
  const srv = spawn(cel, ["run", entry, "--allow-io", "--", `127.0.0.1:${port}`, "3"], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  srv.stdout.on("data", (d) => (stdout += d.toString()));
  srv.stderr.on("data", (d) => (stderr += d.toString()));

  try {
    const r1 = await waitAndGet(port, "/healthz");
    if (r1.status !== 200 || !r1.body.includes('"ok"')) {
      throw new Error(`/healthz failed: ${JSON.stringify(r1)}`);
    }
    const r2 = await httpGet(port, "/metrics");
    if (r2.status !== 200 || !r2.body.includes("cel_http_requests_total 1")) {
      throw new Error(`/metrics failed: ${JSON.stringify(r2)}`);
    }
    const r3 = await httpGet(port, "/missing");
    if (r3.status !== 404) {
      throw new Error(`/missing expected 404, got ${JSON.stringify(r3)}`);
    }

    const code = await new Promise((resolve) => srv.on("close", resolve));
    if (code !== 0) {
      throw new Error(`server exited ${code}: ${stderr || stdout}`);
    }
    console.log("PASS http-service verify: /healthz (200), /metrics (200), /missing (404), graceful exit");
  } finally {
    if (!srv.killed) srv.kill();
  }
})().catch((err) => {
  console.error("FAIL http-service verify:", err.message);
  process.exit(1);
});
