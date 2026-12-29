#!/usr/bin/env node

import { readFile, realpath, unlink, writeFile } from "node:fs/promises";
import { isAbsolute, join } from "node:path";
import { isDeepStrictEqual, parseArgs } from "node:util";

const guiUrl = (process.env.CLOUDROOM_GUI_URL ?? "http://127.0.0.1:39886").replace(/\/+$/u, "");
const proofDirectory = join(process.env.CLOUDROOM_GUI_DATA_DIR ?? "/var/lib/cloudroom-gui", "caller-proofs");
const proofEndpoint = "/api/v1/caller-proofs";
const settingsEndpoint = "/api/v1/plugins/provider-acp/settings";
const providerFields = [
  "id", "displayName", "command", "args", "env", "cwd", "dialect", "modelCli",
  "reasoningCli", "nativeReasoning", "nativeSkillRoots", "permissionCli", "permissionEnv",
  "supportsManualCompaction",
];

function isObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function projectManifest(manifest) {
  if (!isObject(manifest) || manifest.schemaVersion !== 1 || !Array.isArray(manifest.agents)) {
    throw new Error("expected an ACP manifest with schemaVersion 1 and an agents array");
  }
  const ids = new Set();
  return manifest.agents.map((agent) => {
    if (!isObject(agent) || typeof agent.id !== "string" ||
        !/^[a-z0-9][a-z0-9-]*$/u.test(agent.id) || agent.id === "cursor" || ids.has(agent.id)) {
      throw new Error("invalid or duplicate ACP agent id");
    }
    ids.add(agent.id);
    if (typeof agent.displayName !== "string" || !agent.displayName.trim() ||
        typeof agent.command !== "string" || !/^[A-Za-z0-9_][A-Za-z0-9_.+-]*$/u.test(agent.command) ||
        !Array.isArray(agent.args) || !agent.args.every((arg) => typeof arg === "string" && !arg.includes("\0")) ||
        !isObject(agent.env) || !Object.entries(agent.env).every(([key, value]) =>
          /^[A-Za-z_][A-Za-z0-9_]*$/u.test(key) && typeof value === "string" && !value.includes("\0")) ||
        (Object.hasOwn(agent, "cwd") && typeof agent.cwd !== "string") ||
        (Object.hasOwn(agent, "dialect") && typeof agent.dialect !== "string") ||
        (Object.hasOwn(agent, "supportsManualCompaction") && typeof agent.supportsManualCompaction !== "boolean")) {
      throw new Error(`invalid provider settings for ACP agent ${agent.id}`);
    }
    return Object.fromEntries(providerFields.filter((key) => Object.hasOwn(agent, key))
      .map((key) => [key, agent[key]]));
  });
}

function request(path, { method = "GET", token, body } = {}) {
  const headers = {};
  if (body !== undefined) headers["Content-Type"] = "application/json";
  if (token) {
    headers["X-Room-Caller-Token"] = token;
    headers["X-Cloudroom-Caller"] = token;
  }
  return fetch(`${guiUrl}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    redirect: "error",
    signal: AbortSignal.timeout(5_000),
  });
}

function requireOk(response, operation) {
  if (!response.ok) throw new Error(`${operation} failed: HTTP ${response.status}`);
}

async function acquireCallerToken() {
  const start = await request(proofEndpoint, { method: "POST", body: {} });
  requireOk(start, "caller-proof start");
  const { id, directory, claim } = await start.json();
  if (typeof id !== "string" || !/^[0-9a-f]{12}-[0-9a-f]{32}$/u.test(id) ||
      typeof directory !== "string" || !isAbsolute(directory) ||
      typeof claim !== "string" || !claim ||
      await realpath(directory) !== await realpath(proofDirectory)) {
    throw new Error("caller-proof start returned invalid payload");
  }

  const proofFile = join(proofDirectory, id);
  await writeFile(proofFile, id, { flag: "wx", mode: 0o600 });
  try {
    const finish = await request(`${proofEndpoint}/${id}`, { method: "POST", body: { claim } });
    requireOk(finish, "caller-proof finish");
    const { token } = await finish.json();
    if (typeof token !== "string" || !token) throw new Error("caller-proof finish returned no token");
    return token;
  } finally {
    await unlink(proofFile).catch((error) => {
      if (error.code !== "ENOENT") throw error;
    });
  }
}

async function main() {
  const { values: options } = parseArgs({
    options: {
      manifest: { type: "string", default: "/etc/cloudroom-selfhost/acp-agents.json" },
      check: { type: "boolean", default: false },
    },
  });
  const agents = projectManifest(JSON.parse(await readFile(options.manifest, "utf8")));
  let token = await acquireCallerToken();
  let response = await request(settingsEndpoint, { token });
  if (response.status === 401) {
    await response.body?.cancel();
    token = await acquireCallerToken();
    response = await request(settingsEndpoint, { token });
  }
  requireOk(response, "read provider-acp settings");
  const { values } = await response.json();
  if (!isObject(values)) throw new Error("provider-acp settings response has no values object");
  const rawValue = Object.hasOwn(values, "customAgents") ? values.customAgents : undefined;
  if (rawValue !== undefined && typeof rawValue !== "string") {
    throw new Error("provider-acp customAgents must be a JSON string");
  }
  const rawAgents = rawValue && rawValue.trim() ? rawValue : "[]";
  const existing = JSON.parse(rawAgents);
  if (!Array.isArray(existing) || !existing.every((entry) => isObject(entry) && typeof entry.id === "string")) {
    throw new Error("provider-acp customAgents must be a JSON array of agents");
  }

  const pending = new Map(agents.map((agent) => [agent.id, agent]));
  const managed = [...pending.keys()];
  const merged = existing.flatMap((agent) => {
    if (!pending.has(agent.id)) return managed.includes(agent.id) ? [] : [agent];
    const replacement = pending.get(agent.id);
    pending.delete(agent.id);
    return [replacement];
  });
  merged.push(...pending.values());
  const changed = !isDeepStrictEqual(existing, merged);
  if (changed && !options.check) {
    const update = await request(settingsEndpoint, {
      method: "PUT",
      token,
      body: { values: { customAgents: JSON.stringify(merged) } },
    });
    requireOk(update, "update provider-acp settings");
  }
  console.log(JSON.stringify({ changed, managed }));
}

main().catch((error) => {
  console.error(`sync-acp-agents: ${error.message}`);
  process.exitCode = 1;
});
