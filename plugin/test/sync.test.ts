import assert from "node:assert/strict";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { describe, it } from "node:test";
import {
  StdbBridgeClient,
  normalizeEnvironment,
  normalizeEvent,
  normalizeProject,
  normalizeThread,
} from "../sync.ts";

describe("stdb-plugin sync normalizers and client", () => {
  it("normalizes Cloudroom project, thread, and event DTOs safely", () => {
    assert.deepEqual(
      normalizeProject({ id: "proj_1", name: "Demo", gitRemoteUrl: "https://example.com/a.git", defaultBranch: "main" }),
      { id: "proj_1", name: "Demo", repoUrl: "https://example.com/a.git", defaultBranch: "main" },
    );
    assert.equal(normalizeProject({ id: "", name: "Bad" }), null);

    assert.deepEqual(
      normalizeThread({ id: "thr_1", projectId: "proj_1", title: "Work", status: "active", parentThreadId: "thr_0" }),
      { id: "thr_1", projectId: "proj_1", title: "Work", status: "active", parentThreadId: "thr_0", sandboxThreadId: null },
    );
    assert.equal(
      normalizeThread({ id: "thr_2", projectId: "proj_1", status: "idle", archivedAt: 12345 })?.status,
      "archived",
    );

    assert.deepEqual(
      normalizeEnvironment({ id: "env_1", projectId: "proj_1", path: "/work/a", status: "ready", isWorktree: true }),
      {
        id: "env_1",
        projectId: "proj_1",
        hostId: "host_local",
        name: null,
        path: "/work/a",
        branchName: null,
        isWorktree: true,
        ownerThreadId: null,
        status: "ready",
        reason: null,
      },
    );
    // Ready without path downgrades to provisioning so invalid state is never sent
    assert.equal(normalizeEnvironment({ id: "env_2", projectId: "proj_1", status: "ready" })?.status, "provisioning");

    assert.deepEqual(
      normalizeEvent("thr_1", { sequence: 7, type: "assistant_message", payload: { text: "ok" } }),
      { threadId: "thr_1", sequence: 7, kind: "assistant_message", payload: { text: "ok" } },
    );
    assert.equal(normalizeEvent("thr_1", { sequence: -1, type: "bad" }), null);
  });

  it("sends Bearer auth and payloads to bridge /api/stdb/* endpoints", async () => {
    const calls: Array<{ method: string; url: string; auth: string | undefined; body: unknown }> = [];
    const server = createServer(async (req, res) => {
      const chunks: Buffer[] = [];
      for await (const c of req) chunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c));
      const raw = Buffer.concat(chunks).toString("utf8");
      const body = raw ? JSON.parse(raw) : null;
      calls.push({ method: req.method ?? "", url: req.url ?? "", auth: req.headers.authorization, body });

      if (req.url === "/health") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: true, stdbOk: true }));
        return;
      }
      if (req.url === "/api/stdb/snapshot") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            ok: true,
            counts: { projects: 1, threads: 1, sandboxes: 0, loops: 0, pendingLoopRuns: 0 },
            projects: [],
            threads: [],
            sandboxes: [],
            loops: [],
          }),
        );
        return;
      }
      if (req.url === "/api/stdb/consolidate/batch") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            ok: true,
            consolidationPhase: "2A",
            synced: {
              projects: 1,
              environments: 1,
              threads: 1,
              events: 0,
              queuedMessages: 0,
              interactions: 0,
              commands: 0,
            },
            warnings: [],
          }),
        );
        return;
      }
      if (req.url === "/api/stdb/sync/event") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: true, synced: (body as { events: unknown[] }).events.length }));
        return;
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true }));
    });

    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
    const { port } = server.address() as AddressInfo;

    try {
      const client = new StdbBridgeClient({ bridgeUrl: `http://127.0.0.1:${port}`, token: "tok123" });
      const health = await client.health();
      assert.equal(health.ok, true);

      await client.syncProject({ id: "proj_1", name: "Cloudroom" });
      await client.syncThread({ id: "thr_1", projectId: "proj_1", status: "active" });
      const synced = await client.syncEvents([
        { threadId: "thr_1", sequence: 1, kind: "user_message", payload: { text: "yo" } },
      ]);
      assert.equal(synced, 1);

      const snap = await client.snapshot();
      assert.equal(snap.counts.projects, 1);

      const batch = await client.consolidateBatch({
        projects: [{ id: "proj_1", name: "Cloudroom" }],
        environments: [{ id: "env_1", projectId: "proj_1", path: "/work/a", status: "ready" }],
        threads: [{ id: "thr_1", projectId: "proj_1", status: "active" }],
      });
      assert.equal(batch.consolidationPhase, "2A");
      assert.equal(batch.synced.environments, 1);
      assert.equal(calls.length, 6);
      assert.equal(calls[1].auth, "Bearer tok123");
      assert.equal(calls[2].url, "/api/stdb/sync/thread");
      assert.equal(calls[3].url, "/api/stdb/sync/event");
      assert.equal(calls[5].url, "/api/stdb/consolidate/batch");
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
});
