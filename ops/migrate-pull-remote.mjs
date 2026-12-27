#!/usr/bin/env node
/**
 * Strictly READ-ONLY exporter of all projects, hosts, environments, threads, and events
 * from every online Cloudroom machine linked to your account via Cloudroom Connect.
 * Zero mutations or deletions at any source.
 *
 * Usage:
 *   node ops/migrate-pull-remote.mjs [--db ~/.gui-cloudroom/cloudroom.db] [--out ./migrate-staging]
 */

import { DatabaseSync } from "node:sqlite";
import { mkdirSync } from "node:fs";
import os from "node:os";
import path from "node:path";

function parseArgs(argv) {
  let sourceDb = path.join(os.homedir(), ".gui-cloudroom", "cloudroom.db");
  let outDir = path.resolve(process.cwd(), "migrate-staging");
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === "--db" && argv[i + 1]) {
      sourceDb = path.resolve(argv[++i]);
    } else if (a === "--out" && argv[i + 1]) {
      outDir = path.resolve(argv[++i]);
    } else if (a === "-h" || a === "--help") {
      console.log("Usage: node ops/migrate-pull-remote.mjs [--db PATH] [--out DIR]");
      process.exit(0);
    }
  }
  return { sourceDb, outDir };
}

const { sourceDb, outDir } = parseArgs(process.argv.slice(2));
mkdirSync(outDir, { recursive: true });
const STAGING_DB = path.join(outDir, "remote-staging.db");

// Read Connect relay credential strictly read-only from local Cloudroom DB
const hostDb = new DatabaseSync(sourceDb, { readOnly: true });
const credRow = hostDb
  .prepare("SELECT value FROM plugin_kv WHERE plugin_id='connect' AND key='relay-credential'")
  .get();
hostDb.close();
if (!credRow) {
  throw new Error(`No Connect relay-credential found in ${sourceDb}`);
}
const cred = JSON.parse(credRow.value);
const u = new URL(cred.serverUrl);
const connectBase = `${u.protocol}//${u.hostname.split(".").slice(1).join(".")}`;

const stage = new DatabaseSync(STAGING_DB);
stage.exec(`
  PRAGMA journal_mode = WAL;
  PRAGMA synchronous = NORMAL;
  CREATE TABLE IF NOT EXISTS machines (
    handle TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    total_reported INTEGER,
    threads_fetched INTEGER,
    events_fetched INTEGER
  );
  CREATE TABLE IF NOT EXISTS remote_hosts (
    source_handle TEXT NOT NULL,
    id TEXT PRIMARY KEY,
    json TEXT NOT NULL
  );
  CREATE TABLE IF NOT EXISTS remote_projects (
    source_handle TEXT NOT NULL,
    id TEXT PRIMARY KEY,
    json TEXT NOT NULL
  );
  CREATE TABLE IF NOT EXISTS remote_environments (
    source_handle TEXT NOT NULL,
    id TEXT PRIMARY KEY,
    json TEXT NOT NULL
  );
  CREATE TABLE IF NOT EXISTS remote_threads (
    source_handle TEXT NOT NULL,
    id TEXT PRIMARY KEY,
    json TEXT NOT NULL,
    events_done INTEGER DEFAULT 0
  );
  CREATE TABLE IF NOT EXISTS remote_events (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    json TEXT NOT NULL
  );
`);

async function connectPost(p, body) {
  const res = await fetch(`${connectBase}${p}`, {
    method: "POST",
    headers: {
      authorization: `Bearer ${cred.credential}`,
      "content-type": "application/json",
      accept: "application/json",
    },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(20_000),
  });
  if (!res.ok) throw new Error(`Connect ${p} HTTP ${res.status}`);
  return res.json();
}

async function getJsonRetry(base, cookie, p, attempts = 4) {
  let lastErr;
  for (let i = 0; i < attempts; i += 1) {
    try {
      const res = await fetch(`${base}${p}`, {
        headers: { cookie, accept: "application/json" },
        signal: AbortSignal.timeout(30_000),
      });
      if (res.status === 404) return null;
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      return await res.json();
    } catch (err) {
      lastErr = err;
      await new Promise((r) => setTimeout(r, 400 * (i + 1)));
    }
  }
  throw new Error(`GET ${p} failed after ${attempts} tries: ${lastErr?.message || lastErr}`);
}

const insHost = stage.prepare("INSERT OR REPLACE INTO remote_hosts (source_handle, id, json) VALUES (?, ?, ?)");
const insProj = stage.prepare("INSERT OR REPLACE INTO remote_projects (source_handle, id, json) VALUES (?, ?, ?)");
const insEnv = stage.prepare("INSERT OR REPLACE INTO remote_environments (source_handle, id, json) VALUES (?, ?, ?)");
const insThread = stage.prepare("INSERT OR IGNORE INTO remote_threads (source_handle, id, json, events_done) VALUES (?, ?, ?, 0)");
const insEvent = stage.prepare("INSERT OR IGNORE INTO remote_events (id, thread_id, seq, json) VALUES (?, ?, ?, ?)");
const markDone = stage.prepare("UPDATE remote_threads SET events_done = 1 WHERE id = ?");
const isDone = stage.prepare("SELECT events_done FROM remote_threads WHERE id = ?");
const insMachine = stage.prepare("INSERT OR REPLACE INTO machines (handle, name, total_reported, threads_fetched, events_fetched) VALUES (?, ?, ?, ?, ?)");

const comps = await connectPost("/api/computers", {});
const remotes = comps.computers.filter((c) => c.handle !== comps.selfHandle && c.live);
console.log(
  `Found ${remotes.length} online remote machine(s):`,
  remotes.map((c) => `${c.name} (${c.handle})`).join(", "),
);

for (const c of remotes) {
  const { handle, name } = c;
  console.log(`\n=== Pulling READ-ONLY from ${name} (${handle}) ===`);
  const opened = await connectPost("/api/computers/open", { handle });
  const base = opened.url.replace(/\/+$/, "");
  const cookie = `${opened.cookie.name}=${opened.cookie.value}`;

  const countObj = await getJsonRetry(base, cookie, "/api/v1/threads/count?includeArchived=true&includeHidden=true");
  const totalReported = countObj?.total ?? 0;

  const hosts = (await getJsonRetry(base, cookie, "/api/v1/hosts")) || [];
  const hostList = Array.isArray(hosts) ? hosts : hosts.hosts || [];
  for (const h of hostList) insHost.run(handle, h.id, JSON.stringify(h));

  const projs = (await getJsonRetry(base, cookie, "/api/v1/projects?includePersonal=true")) || [];
  const projList = Array.isArray(projs) ? projs : projs.projects || [];
  for (const p of projList) insProj.run(handle, p.id, JSON.stringify(p));

  const envs = (await getJsonRetry(base, cookie, "/api/v1/environments")) || [];
  const envList = Array.isArray(envs) ? envs : envs.environments || [];
  for (const e of envList) insEnv.run(handle, e.id, JSON.stringify(e));

  const threadsById = new Map();
  for (const querySuffix of [
    "includeHidden=true&includeMentionableHidden=true",
    "archived=true&includeHidden=true&includeMentionableHidden=true",
    "archived=false&includeHidden=true&includeMentionableHidden=true",
  ]) {
    let offset = 0;
    const pageSize = 200;
    while (true) {
      const page = await getJsonRetry(base, cookie, `/api/v1/threads?${querySuffix}&limit=${pageSize}&offset=${offset}`);
      const list = Array.isArray(page) ? page : page?.threads || page?.items || [];
      if (!list || list.length === 0) break;
      for (const t of list) {
        if (t?.id) threadsById.set(t.id, t);
      }
      if (list.length < pageSize) break;
      offset += pageSize;
    }
  }

  for (const t of threadsById.values()) {
    insThread.run(handle, t.id, JSON.stringify(t));
  }
  const threadIds = [...threadsById.keys()];
  console.log(`  hosts=${hostList.length}, projects=${projList.length}, envs=${envList.length}, threads=${threadIds.length} (reported=${totalReported})`);

  let doneCount = 0;
  let totalEvents = 0;
  let failedThreads = 0;
  let idx = 0;
  const CONCURRENCY = 10;

  async function worker() {
    while (idx < threadIds.length) {
      const tid = threadIds[idx++];
      const existing = isDone.get(tid);
      if (existing && existing.events_done === 1) {
        doneCount += 1;
        continue;
      }
      try {
        let afterSeq = 0;
        const collected = [];
        while (true) {
          const evs = await getJsonRetry(base, cookie, `/api/v1/threads/${tid}/events?afterSeq=${afterSeq}&limit=100`);
          if (!evs || !Array.isArray(evs) || evs.length === 0) break;
          for (const e of evs) collected.push(e);
          const maxSeq = evs[evs.length - 1]?.seq ?? afterSeq;
          if (maxSeq <= afterSeq || evs.length < 100) break;
          afterSeq = maxSeq;
        }
        stage.exec("BEGIN");
        for (const e of collected) {
          if (e?.id) insEvent.run(e.id, tid, e.seq ?? 0, JSON.stringify(e));
        }
        markDone.run(tid);
        stage.exec("COMMIT");
        totalEvents += collected.length;
      } catch (err) {
        try { stage.exec("ROLLBACK"); } catch {}
        failedThreads += 1;
        console.error(`  WARN thread ${tid}: ${err.message}`);
      }
      doneCount += 1;
      if (doneCount % 100 === 0 || doneCount === threadIds.length) {
        console.log(`  [${name}] progress ${doneCount}/${threadIds.length} threads, ${totalEvents} events (failed=${failedThreads})`);
      }
    }
  }

  await Promise.all(Array.from({ length: CONCURRENCY }, () => worker()));
  insMachine.run(handle, name, totalReported, threadIds.length, totalEvents);
}

const summary = {
  stagingDb: STAGING_DB,
  hosts: stage.prepare("SELECT COUNT(*) as c FROM remote_hosts").get().c,
  projects: stage.prepare("SELECT COUNT(*) as c FROM remote_projects").get().c,
  environments: stage.prepare("SELECT COUNT(*) as c FROM remote_environments").get().c,
  threads: stage.prepare("SELECT COUNT(*) as c FROM remote_threads").get().c,
  events: stage.prepare("SELECT COUNT(*) as c FROM remote_events").get().c,
};
console.log("\n=== REMOTE EXPORT COMPLETE ===", JSON.stringify(summary));
stage.close();
