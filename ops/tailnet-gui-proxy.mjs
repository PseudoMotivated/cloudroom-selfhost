#!/usr/bin/env node
/**
 * Zero-dependency Tailnet HTTP + WebSocket reverse proxy for Cloudroom GUI.
 *
 * Cloudroom's gui/apps/server requires `x-cloudroom-caller` (OS-user caller-proof)
 * for browser mutations and WebSockets (/ws, /ws/terminals/*). When accessed over
 * `tailscale serve --bg http://127.0.0.1:39887`, this proxy:
 *   1. Listens strictly on loopback (127.0.0.1:39887 by default).
 *   2. Optionally enforces Tailscale identity headers (`Tailscale-User-Login`).
 *   3. Completes Cloudroom's local filesystem caller-proof handshake automatically.
 *   4. Strips spoofed `x-cloudroom-caller` headers and injects the real token on
 *      every HTTP request and WebSocket upgrade without patching upstream `gui/`.
 */

import http from "node:http";
import net from "node:net";
import { unlink, writeFile } from "node:fs/promises";
import { basename, isAbsolute, join } from "node:path";

const LISTEN_HOST = (process.env.TAILNET_PROXY_LISTEN_HOST || "127.0.0.1").trim();
const LISTEN_PORT = Number.parseInt(process.env.TAILNET_PROXY_LISTEN_PORT || "39887", 10);
const UPSTREAM_RAW = (process.env.TAILNET_PROXY_UPSTREAM || "http://127.0.0.1:39886").trim().replace(/\/+$/u, "");
const UPSTREAM_URL = new URL(UPSTREAM_RAW);
const REQUIRE_TS_USER = process.env.TAILNET_PROXY_REQUIRE_TS_USER === "1";
const ALLOWED_USERS = new Set(
  (process.env.TAILNET_PROXY_ALLOWED_USERS || "")
    .split(",")
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean),
);
const PROOF_ID_RE = /^[0-9a-f]{12}-[0-9a-f]{32}$/u;
const MAX_RETRY_BODY_BYTES = 4 * 1024 * 1024;
const TOKEN_TTL_MS = 12 * 60 * 60 * 1000;

let cachedToken = null;
let cachedAt = 0;
let inFlightProof = null;

function checkTailscaleGate(headers) {
  const user = String(headers["tailscale-user-login"] || "").trim().toLowerCase();
  if (REQUIRE_TS_USER && !user) {
    return { ok: false, status: 403, message: "Tailscale identity header required" };
  }
  if (ALLOWED_USERS.size > 0 && (!user || !ALLOWED_USERS.has(user))) {
    return { ok: false, status: 403, message: `Tailscale user "${user || "unknown"}" is not allowed` };
  }
  return { ok: true };
}

async function acquireCallerToken(forceRefresh = false) {
  const now = Date.now();
  if (!forceRefresh && cachedToken && now - cachedAt < TOKEN_TTL_MS) {
    return cachedToken;
  }
  if (inFlightProof) {
    return inFlightProof;
  }
  inFlightProof = (async () => {
    const startRes = await fetch(`${UPSTREAM_RAW}/api/v1/caller-proofs`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        host: UPSTREAM_URL.host,
      },
      body: "{}",
      signal: AbortSignal.timeout(5_000),
    });
    if (!startRes.ok) {
      throw new Error(`caller-proof start failed: HTTP ${startRes.status}`);
    }
    const started = await startRes.json();
    const { id, directory, claim } = started || {};
    if (
      typeof id !== "string" ||
      !PROOF_ID_RE.test(id) ||
      typeof directory !== "string" ||
      !isAbsolute(directory) ||
      basename(directory) !== "caller-proofs" ||
      typeof claim !== "string" ||
      claim.length === 0
    ) {
      throw new Error("caller-proof start returned invalid payload");
    }

    const proofFile = join(directory, id);
    await writeFile(proofFile, id, { flag: "wx", mode: 0o600 });
    try {
      const finishRes = await fetch(`${UPSTREAM_RAW}/api/v1/caller-proofs/${id}`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          host: UPSTREAM_URL.host,
        },
        body: JSON.stringify({ claim }),
        signal: AbortSignal.timeout(5_000),
      });
      if (!finishRes.ok) {
        throw new Error(`caller-proof finish failed: HTTP ${finishRes.status}`);
      }
      const finished = await finishRes.json();
      if (!finished || typeof finished.token !== "string" || finished.token.length === 0) {
        throw new Error("caller-proof finish returned no token");
      }
      cachedToken = finished.token;
      cachedAt = Date.now();
      return cachedToken;
    } finally {
      await unlink(proofFile).catch(() => {});
    }
  })().finally(() => {
    inFlightProof = null;
  });
  return inFlightProof;
}

function buildUpstreamHeaders(rawHeaders, token) {
  const out = {};
  for (const [key, val] of Object.entries(rawHeaders)) {
    if (val === undefined) continue;
    const lower = key.toLowerCase();
    if (lower === "x-cloudroom-caller") continue;
    out[key] = val;
  }
  out["x-cloudroom-caller"] = token;
  return out;
}

function readBufferedBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    let overflowed = false;
    req.on("data", (chunk) => {
      total += chunk.length;
      if (total > MAX_RETRY_BODY_BYTES) {
        overflowed = true;
        chunks.length = 0;
        return;
      }
      if (!overflowed) chunks.push(chunk);
    });
    req.on("end", () => resolve(overflowed ? null : Buffer.concat(chunks)));
    req.on("error", reject);
  });
}

function forwardHttpOnce(req, res, bodyBuf, token, allowRetry) {
  const headers = buildUpstreamHeaders(req.headers, token);
  if (bodyBuf !== null) {
    delete headers["transfer-encoding"];
    if (bodyBuf.length > 0 || headers["content-length"] !== undefined) {
      headers["content-length"] = String(bodyBuf.length);
    }
  }
  const proxyReq = http.request(
    {
      hostname: UPSTREAM_URL.hostname,
      port: Number(UPSTREAM_URL.port || 80),
      method: req.method,
      path: req.url,
      headers,
    },
    (proxyRes) => {
      const proofStatus = proxyRes.headers["x-cloudroom-caller-proof"];
      if (proxyRes.statusCode === 401 && proofStatus && allowRetry) {
        proxyRes.resume();
        cachedToken = null;
        acquireCallerToken(true)
          .then((fresh) => forwardHttpOnce(req, res, bodyBuf, fresh, false))
          .catch((err) => {
            if (!res.headersSent) {
              res.writeHead(502, { "content-type": "application/json" });
              res.end(JSON.stringify({ error: `tailnet proxy caller-proof refresh failed: ${err.message}` }));
            }
          });
        return;
      }
      if (proxyRes.statusCode === 401 && proofStatus) {
        cachedToken = null;
      }
      res.writeHead(proxyRes.statusCode || 502, proxyRes.headers);
      proxyRes.pipe(res);
    },
  );

  proxyReq.on("error", (err) => {
    cachedToken = null;
    if (!res.headersSent) {
      res.writeHead(502, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: `tailnet proxy upstream error: ${err.message}` }));
    } else {
      res.destroy();
    }
  });

  if (bodyBuf !== null) {
    proxyReq.end(bodyBuf);
  } else {
    req.pipe(proxyReq);
  }
}

const server = http.createServer(async (req, res) => {
  if (req.url === "/__tailnet_proxy_health") {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        ok: true,
        upstream: UPSTREAM_RAW,
        hasToken: Boolean(cachedToken),
        requireTailscaleUser: REQUIRE_TS_USER,
      }),
    );
    return;
  }

  const gate = checkTailscaleGate(req.headers);
  if (!gate.ok) {
    res.writeHead(gate.status, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: gate.message }));
    return;
  }

  const contentLength = Number.parseInt(String(req.headers["content-length"] || "0"), 10);
  const canBuffer =
    req.method === "GET" ||
    req.method === "HEAD" ||
    req.method === "DELETE" ||
    (Number.isFinite(contentLength) && contentLength >= 0 && contentLength <= MAX_RETRY_BODY_BYTES);

  let bodyBuf = null;
  if (canBuffer) {
    try {
      bodyBuf = await readBufferedBody(req);
    } catch (err) {
      res.writeHead(400, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: `request read error: ${err.message}` }));
      return;
    }
  }

  let token;
  try {
    token = await acquireCallerToken(false);
  } catch (err) {
    res.writeHead(503, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: `upstream Cloudroom GUI not ready: ${err.message}` }));
    return;
  }

  forwardHttpOnce(req, res, bodyBuf, token, bodyBuf !== null);
});

server.on("upgrade", async (req, clientSocket, head) => {
  const gate = checkTailscaleGate(req.headers);
  if (!gate.ok) {
    clientSocket.write(`HTTP/1.1 ${gate.status} Forbidden\r\nConnection: close\r\n\r\n`);
    clientSocket.destroy();
    return;
  }

  let token;
  try {
    token = await acquireCallerToken(false);
  } catch {
    clientSocket.write("HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n");
    clientSocket.destroy();
    return;
  }

  const upstreamSocket = net.connect(
    Number(UPSTREAM_URL.port || 80),
    UPSTREAM_URL.hostname,
    () => {
      const lines = [`${req.method || "GET"} ${req.url || "/"} HTTP/1.1`];
      const raw = req.rawHeaders || [];
      for (let i = 0; i < raw.length; i += 2) {
        const key = raw[i];
        const val = raw[i + 1];
        if (!key || key.toLowerCase() === "x-cloudroom-caller") continue;
        lines.push(`${key}: ${val}`);
      }
      lines.push(`x-cloudroom-caller: ${token}`);
      lines.push("", "");
      upstreamSocket.write(lines.join("\r\n"));
      if (head && head.length > 0) {
        upstreamSocket.write(head);
      }
      clientSocket.pipe(upstreamSocket);
      upstreamSocket.pipe(clientSocket);
    },
  );

  // If upstream rejects WS with 401 (e.g. GUI restarted), drop cached token so next reconnect succeeds.
  let checkedFirstChunk = false;
  upstreamSocket.on("data", (chunk) => {
    if (!checkedFirstChunk) {
      checkedFirstChunk = true;
      const headStr = chunk.subarray(0, 32).toString("ascii");
      if (headStr.startsWith("HTTP/1.1 401")) {
        cachedToken = null;
      }
    }
  });

  const closeBoth = () => {
    if (!clientSocket.destroyed) clientSocket.destroy();
    if (!upstreamSocket.destroyed) upstreamSocket.destroy();
  };
  upstreamSocket.on("error", () => {
    cachedToken = null;
    closeBoth();
  });
  clientSocket.on("error", closeBoth);
});

server.listen(LISTEN_PORT, LISTEN_HOST, () => {
  console.log(
    `[tailnet-gui-proxy] listening on http://${LISTEN_HOST}:${LISTEN_PORT} -> ${UPSTREAM_RAW} (requireTsUser=${REQUIRE_TS_USER})`,
  );
  acquireCallerToken(false).catch((err) => {
    console.warn(`[tailnet-gui-proxy] initial caller-proof deferred: ${err.message}`);
  });
});

for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => {
    server.close(() => process.exit(0));
    server.closeAllConnections?.();
    setTimeout(() => process.exit(0), 500).unref();
  });
}
