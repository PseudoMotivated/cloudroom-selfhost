import { readFileSync } from "node:fs";
import { join } from "node:path";
import {
  registerLxdMachineProvider,
  type ExperimentalEnvironments,
  type ExperimentalMachines,
} from "./lxd-machine.ts";
import { registerLxdServerAccess, type ExperimentalServerAccess } from "./server-access.ts";
import {
  StdbBridgeClient,
  normalizeEnvironment,
  normalizeEvent,
  normalizeProject,
  normalizeThread,
  type EnvironmentSummaryInput,
  type ProjectSummaryInput,
  type ThreadEventInput,
  type ThreadSummaryInput,
} from "./sync.ts";

interface MinimalPluginApi {
  pluginId: string;
  experimental_machines?: ExperimentalMachines;
  experimental_serverAccess?: ExperimentalServerAccess;
  experimental_environments?: ExperimentalEnvironments;
  log: {
    debug(msg: string): void;
    info(msg: string): void;
    warn(msg: string): void;
    error(msg: string): void;
  };
  settings: {
    define(descriptors: Record<string, unknown>): {
      get(): Promise<Record<string, unknown>>;
    };
  };
  events: {
    on(event: string, handler: (payload: Record<string, unknown>) => void | Promise<void>): (() => void) | void;
  };
  cli: {
    register(def: {
      name: string;
      summary: string;
      commands: Array<{ name: string; summary: string; usage: string }>;
      run(argv: string[]): Promise<{ exitCode: number; stdout?: string; stderr?: string }>;
    }): void;
  };
  sdk: {
    projects: {
      list(opts?: Record<string, unknown>): Promise<unknown>;
    };
    environments?: {
      list(opts?: Record<string, unknown>): Promise<unknown>;
    };
    threads: {
      list(opts?: Record<string, unknown>): Promise<unknown>;
      events: {
        list(opts: { threadId: string; afterSeq?: number; limit?: number }): Promise<unknown>;
      };
    };
  };
  onDispose(handler: () => void | Promise<void>): void;
}

const DEFAULT_BRIDGE_URL = "http://127.0.0.1:9860";
const RECONCILE_INTERVAL_MS = 60_000;
const EVENT_BATCH_LIMIT = 100;

function readPersistedDesktopToken(): string {
  const path = join(
    process.env.CLOUDROOM_CONTROL_PLANE_DATA_DIR || "/var/lib/cloudroom-selfhost",
    "control-plane.json",
  );
  let contents: string;
  try {
    contents = readFileSync(path, "utf8");
  } catch (cause) {
    throw new Error(`Cannot read control-plane config at ${path}`, { cause });
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(contents);
  } catch {
    throw new Error(`Malformed JSON in control-plane config at ${path}`);
  }

  if (parsed && typeof parsed === "object" && "desktopToken" in parsed) {
    if (typeof parsed.desktopToken === "string" && parsed.desktopToken.trim().length >= 32) {
      return parsed.desktopToken.trim();
    }
  }
  throw new Error(`Control-plane config at ${path} requires a desktopToken of at least 32 characters`);
}

function extractArray(value: unknown, keys: string[]): Record<string, unknown>[] {
  if (Array.isArray(value)) {
    return value.filter((v): v is Record<string, unknown> => Boolean(v && typeof v === "object"));
  }
  if (value && typeof value === "object") {
    const obj = value as Record<string, unknown>;
    for (const k of keys) {
      if (Array.isArray(obj[k])) {
        return (obj[k] as unknown[]).filter(
          (v): v is Record<string, unknown> => Boolean(v && typeof v === "object"),
        );
      }
    }
  }
  return [];
}

export default async function plugin(room: MinimalPluginApi): Promise<void> {
  const settings = room.settings.define({
    bridgeUrl: {
      type: "string",
      label: "SpacetimeDB Bridge URL",
      default: process.env.CLOUDROOM_WEBSITE_URL?.trim() || DEFAULT_BRIDGE_URL,
    },
    desktopToken: {
      type: "string",
      label: "Control-Plane Desktop Token (optional if readable from data dir)",
      secret: true,
    },
    enabled: {
      type: "boolean",
      label: "Enable live SpacetimeDB mirroring",
      default: true,
    },
  });

  const lastSyncedSeq = new Map<string, number>();
  let disposed = false;

  async function getClient(): Promise<StdbBridgeClient | null> {
    const cfg = await settings.get();
    if (cfg.enabled === false) return null;
    const bridgeUrl =
      typeof cfg.bridgeUrl === "string" && cfg.bridgeUrl.trim()
        ? cfg.bridgeUrl.trim()
        : process.env.CLOUDROOM_WEBSITE_URL?.trim() || DEFAULT_BRIDGE_URL;
    const configuredToken = typeof cfg.desktopToken === "string" ? cfg.desktopToken.trim() : "";
    const token = configuredToken ||
      process.env.CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN?.trim() ||
      readPersistedDesktopToken();
    return new StdbBridgeClient({ bridgeUrl, token });
  }

  async function syncThreadEvents(client: StdbBridgeClient, threadId: string): Promise<number> {
    let afterSeq = lastSyncedSeq.get(threadId) ?? 0;
    let total = 0;
    for (let page = 0; page < 5; page += 1) {
      const raw = await room.sdk.threads.events.list({
        threadId,
        afterSeq,
        limit: EVENT_BATCH_LIMIT,
      });
      const rows = extractArray(raw, ["events", "items", "records"]);
      if (rows.length === 0) break;
      const batch: ThreadEventInput[] = [];
      let maxSeq = afterSeq;
      for (const row of rows) {
        const normalized = normalizeEvent(threadId, row);
        if (!normalized) continue;
        batch.push(normalized);
        if (normalized.sequence > maxSeq) maxSeq = normalized.sequence;
      }
      if (batch.length > 0) {
        total += await client.syncEvents(batch);
        afterSeq = maxSeq;
        lastSyncedSeq.set(threadId, maxSeq);
      }
      if (rows.length < EVENT_BATCH_LIMIT) break;
    }
    return total;
  }

  async function syncSingleThread(rawThread: Record<string, unknown>, includeEvents = false): Promise<void> {
    if (disposed) return;
    const client = await getClient();
    if (!client) return;
    const normalized = normalizeThread(rawThread);
    if (!normalized) return;
    try {
      await client.syncThread(normalized);
      if (includeEvents) {
        await syncThreadEvents(client, normalized.id);
      }
    } catch (err) {
      room.log.warn(`STDB thread sync failed (${normalized.id}): ${err instanceof Error ? err.message : String(err)}`);
    }
  }

  async function reconcileAll(): Promise<{
    projects: number;
    environments: number;
    threads: number;
    events: number;
  }> {
    const client = await getClient();
    if (!client) return { projects: 0, environments: 0, threads: 0, events: 0 };

    const projects: ProjectSummaryInput[] = [];
    const rawProjects = await room.sdk.projects.list({ includePersonal: true });
    for (const row of extractArray(rawProjects, ["projects", "items"])) {
      const normalized = normalizeProject(row);
      if (normalized) projects.push(normalized);
    }

    const environments: EnvironmentSummaryInput[] = [];
    if (room.sdk.environments?.list) {
      try {
        const rawEnvs = await room.sdk.environments.list({ limit: 500 });
        for (const row of extractArray(rawEnvs, ["environments", "items"])) {
          const normalized = normalizeEnvironment(row);
          if (normalized) environments.push(normalized);
        }
      } catch (err) {
        room.log.debug(
          `STDB environment list skipped: ${err instanceof Error ? err.message : String(err)}`,
        );
      }
    }

    const threads: ThreadSummaryInput[] = [];
    const rawThreads = await room.sdk.threads.list({ limit: 200, includeHidden: true });
    for (const row of extractArray(rawThreads, ["threads", "items"])) {
      const normalized = normalizeThread(row);
      if (normalized) threads.push(normalized);
    }

    await client.consolidateBatch({ projects, environments, threads });

    let eventsSynced = 0;
    for (const t of threads) {
      eventsSynced += await syncThreadEvents(client, t.id);
    }

    return {
      projects: projects.length,
      environments: environments.length,
      threads: threads.length,
      events: eventsSynced,
    };
  }

  registerLxdServerAccess(room, getClient);
  registerLxdMachineProvider(room, getClient);

  const unsubs: Array<() => void> = [];
  const registerEvent = (name: string, fn: (payload: Record<string, unknown>) => Promise<void>) => {
    const unsub = room.events.on(name, (payload) => {
      void fn(payload).catch((err) => {
        room.log.warn(`STDB handler ${name} failed: ${err instanceof Error ? err.message : String(err)}`);
      });
    });
    if (typeof unsub === "function") unsubs.push(unsub);
  };

  for (const ev of [
    "thread.created",
    "thread.active",
    "thread.idle",
    "thread.failed",
    "thread.archived",
    "thread.unarchived",
  ]) {
    registerEvent(ev, async (payload) => {
      if (payload.thread && typeof payload.thread === "object") {
        await syncSingleThread(payload.thread as Record<string, unknown>, ev === "thread.idle");
      }
    });
  }

  registerEvent("thread.deleted", async (payload) => {
    if (payload.thread && typeof payload.thread === "object") {
      const t = { ...(payload.thread as Record<string, unknown>), status: "deleted" };
      await syncSingleThread(t, false);
    }
  });

  registerEvent("experimental_thread.events", async (payload) => {
    if (payload.thread && typeof payload.thread === "object") {
      await syncSingleThread(payload.thread as Record<string, unknown>, true);
    }
  });

  const timer = setInterval(() => {
    if (disposed) return;
    void reconcileAll().catch((err) => {
      room.log.debug(`STDB periodic reconcile skipped: ${err instanceof Error ? err.message : String(err)}`);
    });
  }, RECONCILE_INTERVAL_MS);
  if (typeof timer.unref === "function") timer.unref();

  room.cli.register({
    name: "stdb",
    summary: "Inspect and sync the self-hosted SpacetimeDB control plane",
    commands: [
      { name: "status", summary: "Show SpacetimeDB bridge health and counts", usage: "room-cli stdb status [--json]" },
      { name: "sync", summary: "Force full project, environment, thread, and event mirror to SpacetimeDB", usage: "room-cli stdb sync [--json]" },
      { name: "consolidate", summary: "Consolidate live Cloudroom state into SpacetimeDB (Phase 2A batch)", usage: "room-cli stdb consolidate [--json]" },
      { name: "sandboxes", summary: "List LXC sandboxes tracked in SpacetimeDB", usage: "room-cli stdb sandboxes [--json]" },
      { name: "machines", summary: "List tracked LXD sandbox machines", usage: "room-cli stdb machines [--json]" },
      { name: "loops", summary: "List SpacetimeDB-scheduled loops", usage: "room-cli stdb loops [--json]" },
    ],
    async run(argv: string[]) {
      const sub = argv[0] ?? "status";
      const asJson = argv.includes("--json");
      try {
        const client = await getClient();
        if (!client) {
          return { exitCode: 1, stderr: "SpacetimeDB sync plugin is disabled in settings.\n" };
        }
        if (sub === "sync" || sub === "consolidate") {
          const stats = await reconcileAll();
          const out = asJson
            ? JSON.stringify({ ok: true, ...stats }, null, 2)
            : `Consolidated ${stats.projects} projects, ${stats.environments} environments, ${stats.threads} threads, ${stats.events} events into SpacetimeDB.`;
          return { exitCode: 0, stdout: `${out}\n` };
        }
        if (sub === "machines") {
          const { machines } = await client.listMachines();
          return { exitCode: 0, stdout: `${JSON.stringify(machines, null, 2)}\n` };
        }
        if (sub === "sandboxes" || sub === "loops") {
          const snap = await client.snapshot();
          const data = sub === "sandboxes" ? snap.sandboxes : snap.loops;
          return { exitCode: 0, stdout: `${JSON.stringify(data, null, 2)}\n` };
        }
        const [health, snap] = await Promise.all([
          client.health(),
          client.snapshot().catch(() => null),
        ]);
        const payload = { health, counts: snap?.counts ?? null };
        return { exitCode: 0, stdout: `${JSON.stringify(payload, null, 2)}\n` };
      } catch (err) {
        return {
          exitCode: 1,
          stderr: `stdb ${sub} failed: ${err instanceof Error ? err.message : String(err)}\n`,
        };
      }
    },
  });

  room.onDispose(() => {
    disposed = true;
    clearInterval(timer);
    for (const unsub of unsubs) {
      try {
        unsub();
      } catch {}
    }
  });
}
