#!/usr/bin/env node

import { readFile, realpath } from "node:fs/promises";
import { isAbsolute, join } from "node:path";
import { parseArgs } from "node:util";
import { createGuiClient, requireOk } from "./gui-caller-proof.mjs";

function derivePluginId(npmName) {
  const match = /(?:(?:room|bb)-plugin-)?([^/]*)$/u.exec(npmName);
  const name = match?.[1] ?? "";
  const dashed = name.toLowerCase().replace(/[^a-z0-9-]/gu, "-");
  const id = /[a-z0-9](?:.*[a-z0-9])?/u.exec(dashed)?.[0];
  if (!id) throw new Error(`cannot derive plugin id from package name ${npmName}`);
  return id;
}

async function resolveOptionalPath(path) {
  if (typeof path !== "string" || !path) return null;
  try {
    return await realpath(path);
  } catch {
    return path;
  }
}

async function listPlugins(request) {
  const res = await request("/api/v1/plugins");
  requireOk(res, "list plugins");
  const data = await res.json();
  if (!data || !Array.isArray(data.plugins)) throw new Error("unexpected /api/v1/plugins payload");
  return data.plugins;
}

function assertRunning(plugin, pluginId) {
  if (!plugin) throw new Error(`plugin ${pluginId} missing after convergence`);
  if (!plugin.enabled) throw new Error(`plugin ${pluginId} is disabled after convergence`);
  if (plugin.status !== "running") {
    const detail = plugin.statusDetail ? `: ${plugin.statusDetail}` : "";
    throw new Error(`plugin ${pluginId} status is ${plugin.status}${detail}`);
  }
}

async function main() {
  const { values: options } = parseArgs({
    options: {
      source: { type: "string", default: "/usr/local/lib/cloudroom-selfhost/plugin" },
      reload: { type: "boolean", default: false },
      check: { type: "boolean", default: false },
    },
  });
  if (!isAbsolute(options.source)) {
    throw new Error(`--source must be an absolute path: ${options.source}`);
  }
  const canonicalSource = await realpath(options.source);
  const pkg = JSON.parse(await readFile(join(canonicalSource, "package.json"), "utf8"));
  if (typeof pkg?.name !== "string" || !pkg.name.trim()) {
    throw new Error(`missing package name in ${canonicalSource}/package.json`);
  }
  const pluginId = derivePluginId(pkg.name.trim());
  const request = await createGuiClient();
  const existing = (await listPlugins(request)).find((item) => item?.id === pluginId);
  const existingRoot = existing ? await resolveOptionalPath(existing.rootDir) : null;

  let action = "noop";
  if (!existing || existingRoot !== canonicalSource) {
    action = "install";
  } else if (!existing.enabled) {
    action = "enable";
  } else if (options.reload || existing.status !== "running") {
    action = "reload";
  }

  const changed = action !== "noop";
  if (!changed || options.check) {
    console.log(JSON.stringify({ changed, action, pluginId, status: existing?.status ?? null }));
    return;
  }

  let current = existing;
  if (action === "install") {
    const res = await request("/api/v1/plugins/install", {
      method: "POST",
      body: { source: canonicalSource },
      timeoutMs: 60_000,
    });
    requireOk(res, `install plugin ${pluginId}`);
    const body = await res.json();
    current = body?.plugin;
  }
  if (action === "enable" || (current && !current.enabled)) {
    const res = await request(`/api/v1/plugins/${encodeURIComponent(pluginId)}/enable`, {
      method: "POST",
      body: {},
      timeoutMs: 30_000,
    });
    requireOk(res, `enable plugin ${pluginId}`);
    const body = await res.json();
    current = body?.plugin ?? current;
  }
  if (action === "reload") {
    const res = await request(`/api/v1/plugins/reload?id=${encodeURIComponent(pluginId)}`, {
      method: "POST",
      body: {},
      timeoutMs: 60_000,
    });
    requireOk(res, `reload plugin ${pluginId}`);
    const body = await res.json();
    current = Array.isArray(body?.plugins)
      ? body.plugins.find((item) => item?.id === pluginId)
      : current;
  }

  const verified = (await listPlugins(request)).find((item) => item?.id === pluginId) ?? current;
  assertRunning(verified, pluginId);
  console.log(JSON.stringify({ changed: true, action, pluginId, status: verified.status }));
}

main().catch((error) => {
  console.error(`sync-gui-plugin: ${error.message}`);
  process.exitCode = 1;
});
