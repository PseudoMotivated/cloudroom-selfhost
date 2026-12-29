import { lxdAvailability, requireLxdClient, type GetBridgeClient } from "./server-access.ts";
import type { StdbBridgeClient } from "./sync.ts";

interface MachineExecutor {
  exec(input: {
    command: string[];
    stdin: string;
    timeoutMs: number;
    signal: AbortSignal;
    onOutput(chunk: string): void;
  }): Promise<{ exitCode: number }>;
}

interface MachineProgress {
  step(text: string): void;
  log(text: string): void;
}

type MachineResource = string | number | boolean | MachineResourceValue[] | {
  [key: string]: MachineResourceValue;
};
type MachineResourceValue = MachineResource | null;

interface MachineLifecycleContext {
  checkpoint(resource: MachineResource): Promise<void>;
  report: MachineProgress;
  signal: AbortSignal;
}

interface ExistingMachineContext extends MachineLifecycleContext {
  hostId: string;
  resource: MachineResource;
}

export interface ExperimentalMachines {
  bootstrap(input: {
    key: string;
    executor: MachineExecutor;
    report: MachineProgress;
    signal: AbortSignal;
  }): Promise<{ hostId: string }>;
  register(provider: {
    id: string;
    displayName: string;
    description: string;
    icon: string;
    ephemeral: boolean;
    availability: () => ReturnType<typeof lxdAvailability>;
    create(input: MachineLifecycleContext & { key: string }): Promise<{
      status: "created";
      name: string;
      resource: MachineResource;
    }>;
    suspend(input: ExistingMachineContext): Promise<{ resource: MachineResource }>;
    resume(input: ExistingMachineContext): Promise<{ resource: MachineResource }>;
    remove(input: Omit<ExistingMachineContext, "checkpoint">): Promise<{ status: "removed" }>;
    reconcileCleanup(input: { key: string }): Promise<{ status: "removed" }>;
  }): void;
}

export interface ExperimentalEnvironments {
  register(composition: {
    id: string;
    displayName: string;
    description: string;
    icon: string;
    machineProviderId: string;
    environmentProviderId: string;
  }): void;
}

function createLxdExecutor(client: StdbBridgeClient, key: string, sandboxName: string): MachineExecutor {
  return {
    async exec({ command, stdin, timeoutMs, signal, onOutput }) {
      signal.throwIfAborted();
      const res = await client.execMachine({ key, sandboxName, command, stdin, timeoutMs });
      signal.throwIfAborted();
      if (res.stdout) onOutput(res.stdout);
      if (res.stderr) onOutput(res.stderr);
      return { exitCode: res.timedOut ? 124 : (res.exitCode ?? 1) };
    },
  };
}

function readMachineResource(resource: MachineResource): { key: string; sandboxName: string } {
  if (resource && typeof resource === "object" && !Array.isArray(resource)) {
    const { key, sandboxName } = resource;
    if (typeof key === "string" && key.trim() && typeof sandboxName === "string" && sandboxName.trim()) {
      return { key, sandboxName };
    }
  }
  throw new Error("LXD sandbox resource requires a key and sandbox name.");
}

export function registerLxdMachineProvider(
  room: {
    log: { debug(msg: string): void };
    experimental_machines?: ExperimentalMachines;
    experimental_environments?: ExperimentalEnvironments;
  },
  getClient: GetBridgeClient,
): void {
  const machines = room.experimental_machines;
  if (!machines?.register || !machines?.bootstrap) {
    room.log.debug("LXD machine registration skipped because Cloudroom lacks experimental_machines registration or bootstrap.");
    return;
  }

  machines.register({
    id: "lxd-sandbox",
    displayName: "LXD Sandbox",
    description: "Isolated unprivileged LXD container running any built-in or custom ACP agent.",
    icon: "Box",
    ephemeral: true,
    availability: () => lxdAvailability(getClient),
    async create({ key, checkpoint, report, signal }) {
      const client = await requireLxdClient(getClient);
      signal.throwIfAborted();
      report.step("Allocating LXD sandbox");
      const alloc = await client.allocateMachine({ key });
      const resource = { key, sandboxName: alloc.sandboxName, template: alloc.template };
      await checkpoint(resource);
      signal.throwIfAborted();
      const executor = createLxdExecutor(client, key, alloc.sandboxName);
      const { hostId } = await machines.bootstrap({ key, executor, report, signal });
      return { status: "created", name: alloc.sandboxName, resource: { ...resource, hostId } };
    },
    async suspend({ hostId, resource, checkpoint, report, signal }) {
      const { key, sandboxName } = readMachineResource(resource);
      const client = await requireLxdClient(getClient);
      signal.throwIfAborted();
      report.step("Stopping LXD sandbox");
      const result = await client.suspendMachine({ key, hostId, sandboxName });
      if (!result.ok) throw new Error(`The bridge could not stop LXD sandbox ${sandboxName}.`);
      await checkpoint(resource);
      return { resource };
    },
    async resume({ hostId, resource, checkpoint, report, signal }) {
      const { key, sandboxName } = readMachineResource(resource);
      const client = await requireLxdClient(getClient);
      signal.throwIfAborted();
      report.step("Starting LXD sandbox");
      const result = await client.resumeMachine({ key, hostId, sandboxName });
      if (!result.ok) throw new Error(`The bridge could not start LXD sandbox ${sandboxName}.`);
      await checkpoint(resource);
      signal.throwIfAborted();
      const executor = createLxdExecutor(client, key, sandboxName);
      await machines.bootstrap({ key, executor, report, signal });
      return { resource };
    },
    async remove({ hostId, resource }) {
      const { key, sandboxName } = readMachineResource(resource);
      const client = await requireLxdClient(getClient);
      const result = await client.removeMachine({ key, hostId, sandboxName });
      if (!result.ok) throw new Error(`The bridge could not remove LXD sandbox ${sandboxName}.`);
      return { status: "removed" };
    },
    async reconcileCleanup({ key }) {
      const client = await requireLxdClient(getClient);
      const result = await client.reconcileCleanupMachine({ key });
      if (!result.ok) throw new Error(`The bridge could not reconcile LXD sandbox cleanup for ${key}.`);
      return { status: "removed" };
    },
  });

  if (room.experimental_environments?.register) {
    room.experimental_environments.register({
      id: "lxd-sandbox",
      displayName: "LXD Sandbox",
      description: "Isolated LXD sandbox machine with project checkout (supports all ACP agents).",
      icon: "Box",
      machineProviderId: "lxd-sandbox",
      environmentProviderId: "project-checkout",
    });
    room.experimental_environments.register({
      id: "lxd-sandbox-personal",
      displayName: "LXD Sandbox (Personal)",
      description: "Isolated LXD sandbox machine with a personal workspace (supports all ACP agents).",
      icon: "Box",
      machineProviderId: "lxd-sandbox",
      environmentProviderId: "personal-workspace",
    });
  }
}
