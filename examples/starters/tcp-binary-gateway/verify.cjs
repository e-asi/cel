#!/usr/bin/env node
// Real TCP 4-byte big-endian length-prefixed frame verification for tcp-binary-gateway.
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

function packFrame(text) {
  const body = Buffer.from(text, "utf8");
  const hdr = Buffer.alloc(4);
  hdr.writeUInt32BE(body.length, 0);
  return Buffer.concat([hdr, body]);
}

function connectWithRetry(port, retries = 40) {
  return new Promise((resolve, reject) => {
    let attempts = 0;
    const tryConn = () => {
      const sock = net.createConnection({ host: "127.0.0.1", port }, () => resolve(sock));
      sock.on("error", (err) => {
        attempts++;
        if (attempts >= retries) return reject(err);
        setTimeout(tryConn, 100);
      });
    };
    tryConn();
  });
}

(async () => {
  const cel = getCelBin();
  const port = await getFreePort();
  const entry = path.join(__dirname, "src/gateway.cer");
  const srv = spawn(cel, ["run", entry, "--allow-io", "--", `127.0.0.1:${port}`], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stderr = "";
  srv.stderr.on("data", (d) => (stderr += d.toString()));

  try {
    const sock = await connectWithRetry(port);
    let buf = Buffer.alloc(0);
    const frames = [];
    const done = new Promise((resolve, reject) => {
      sock.on("data", (chunk) => {
        buf = Buffer.concat([buf, chunk]);
        while (buf.length >= 4) {
          const n = buf.readUInt32BE(0);
          if (buf.length < 4 + n) break;
          frames.push(buf.subarray(4, 4 + n).toString("utf8"));
          buf = buf.subarray(4 + n);
          if (frames.length === 2) resolve();
        }
      });
      sock.on("error", reject);
    });

    sock.write(packFrame("PING:"));
    sock.write(packFrame("ECHO:hello"));
    await done;
    sock.end();

    if (frames[0] !== "RES:PONG" || frames[1] !== "RES:OK:hello") {
      throw new Error(`Unexpected TCP replies: ${JSON.stringify(frames)}`);
    }
    const code = await new Promise((resolve) => srv.on("close", resolve));
    if (code !== 0) throw new Error(`gateway exited ${code}: ${stderr}`);
    console.log("PASS tcp-binary-gateway verify: 4B BE frames PING->PONG & ECHO->OK:hello");
  } finally {
    if (!srv.killed) srv.kill();
  }
})().catch((err) => {
  console.error("FAIL tcp-binary-gateway verify:", err.message);
  process.exit(1);
});
