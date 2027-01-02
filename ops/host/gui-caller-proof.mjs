import { realpath, unlink, writeFile } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

const proofEndpoint = "/api/v1/caller-proofs";
const defaultGuiUrl = (process.env.CLOUDROOM_GUI_URL ?? "http://127.0.0.1:39886").replace(/\/+$/u, "");
const defaultProofDirectory = join(process.env.CLOUDROOM_GUI_DATA_DIR ?? "/var/lib/cloudroom-gui", "caller-proofs");

export const guiUrl = defaultGuiUrl;

export function requireOk(response, operation) {
  if (!response.ok) throw new Error(`${operation} failed: HTTP ${response.status}`);
}

export function guiFetch(
  path,
  { method = "GET", token, body, timeoutMs = 10_000, baseUrl = defaultGuiUrl, signal } = {},
) {
  const headers = {};
  if (body !== undefined) headers["Content-Type"] = "application/json";
  if (token) headers["X-Cloudroom-Caller"] = token;
  const timeoutSignal = AbortSignal.timeout(timeoutMs);
  return fetch(`${baseUrl}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    redirect: "error",
    signal: signal ? AbortSignal.any([signal, timeoutSignal]) : timeoutSignal,
  });
}

export async function acquireCallerToken({
  baseUrl = defaultGuiUrl,
  proofDirectory = defaultProofDirectory,
  timeoutMs = 10_000,
  signal,
} = {}) {
  const start = await guiFetch(proofEndpoint, { method: "POST", body: {}, baseUrl, timeoutMs, signal });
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
    const finish = await guiFetch(`${proofEndpoint}/${id}`, {
      method: "POST",
      body: { claim },
      baseUrl,
      timeoutMs,
      signal,
    });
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

export async function createGuiClient(options = {}) {
  let token = await acquireCallerToken(options);
  return async function request(path, requestOptions = {}) {
    let response = await guiFetch(path, { ...options, ...requestOptions, token });
    if (response.status === 401) {
      await response.body?.cancel();
      token = await acquireCallerToken(options);
      response = await guiFetch(path, { ...options, ...requestOptions, token });
    }
    return response;
  };
}
