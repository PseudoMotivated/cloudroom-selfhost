import type { StdbBridgeClient } from "./sync.ts";

export type GetBridgeClient = () => Promise<StdbBridgeClient | null>;

type LxdAvailability =
  | { status: "available" }
  | { status: "setup-required"; message: string }
  | { status: "unavailable"; message: string };

export interface ExperimentalServerAccess {
  register(provider: {
    id: string;
    displayName: string;
    description: string;
    availability(): Promise<LxdAvailability>;
    acquire(input: { key: string; hostId: string; signal: AbortSignal }): Promise<{
      id: string;
      serverUrl: string;
      headers: Record<string, string>;
    }>;
    release(input: { key: string; hostId: string; grantId?: string | null }): Promise<void>;
  }): void;
}

export async function requireLxdClient(getClient: GetBridgeClient): Promise<StdbBridgeClient> {
  const client = await getClient();
  if (!client) throw new Error("The SpacetimeDB bridge plugin is disabled in settings.");
  return client;
}

export async function lxdAvailability(getClient: GetBridgeClient): Promise<LxdAvailability> {
  try {
    const client = await requireLxdClient(getClient);
    const health = await client.health();
    if (!health.lxc?.ok) {
      return { status: "unavailable", message: "The SpacetimeDB bridge cannot reach LXD." };
    }
    if (!health.activeTemplate) {
      return {
        status: "setup-required",
        message: "Build and promote a sandbox template with cloudroom-self-update --template.",
      };
    }
    return { status: "available" };
  } catch (err) {
    return {
      status: "unavailable",
      message: err instanceof Error ? err.message : String(err),
    };
  }
}

function unwrapLaunchKey(rawKey: string): string {
  if (rawKey.startsWith("[")) {
    try {
      const parsed: unknown = JSON.parse(rawKey);
      if (
        Array.isArray(parsed) &&
        parsed.length === 2 &&
        typeof parsed[0] === "string" &&
        typeof parsed[1] === "string" &&
        parsed[1].trim().length > 0
      ) {
        return parsed[1];
      }
    } catch {
      return rawKey;
    }
  }
  return rawKey;
}

export function registerLxdServerAccess(
  room: { log: { debug(msg: string): void }; experimental_serverAccess?: ExperimentalServerAccess },
  getClient: GetBridgeClient,
): void {
  if (!room.experimental_serverAccess?.register) {
    room.log.debug("LXD server access registration skipped because Cloudroom lacks experimental_serverAccess.");
    return;
  }

  room.experimental_serverAccess.register({
    id: "lxd-sandbox",
    displayName: "LXD Sandbox Gate",
    description: "Reach this server from isolated LXD sandboxes through the per-machine bridge gate.",
    availability: () => lxdAvailability(getClient),
    async acquire({ key, hostId, signal }) {
      signal.throwIfAborted();
      const client = await requireLxdClient(getClient);
      signal.throwIfAborted();
      return client.mintMachineGrant({ key: unwrapLaunchKey(key), hostId });
    },
    async release({ key, hostId, grantId }) {
      const client = await requireLxdClient(getClient);
      const result = await client.revokeMachineGrant({
        key: unwrapLaunchKey(key),
        hostId,
        grantId: grantId ?? null,
      });
      if (!result.ok) throw new Error("The bridge could not revoke the LXD sandbox grant.");
    },
  });
}
