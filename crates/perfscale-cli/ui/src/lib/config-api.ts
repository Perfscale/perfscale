export interface ServerConfiguration {
  id: string;
  name: string;
  config: Record<string, unknown>;
}

export interface EnvVar {
  id: string;
  key: string;
  value: string;
  visibility: "visible" | "masked" | "hidden";
}

type Result<T> = { ok: true; value: T } | { ok: false; error: string };

export async function listConfigurations(): Promise<ServerConfiguration[]> {
  const response = await fetch("api/v1/configurations");
  return ((await response.json()) as { configurations: ServerConfiguration[] }).configurations;
}

export async function createConfiguration(name: string, config: Record<string, unknown>): Promise<Result<ServerConfiguration>> {
  const response = await fetch("api/v1/configurations", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ id: "", name, config }) });
  return response.ok ? { ok: true, value: await response.json() } : { ok: false, error: `Create failed (${response.status})` };
}

export async function updateConfiguration(id: string, patch: { name: string; config: Record<string, unknown> }): Promise<Result<ServerConfiguration>> {
  const response = await fetch(`api/v1/configurations/${id}`, { method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify({ id, ...patch }) });
  return response.ok ? { ok: true, value: await response.json() } : { ok: false, error: `Update failed (${response.status})` };
}

export async function deleteConfiguration(id: string): Promise<Result<null>> {
  const response = await fetch(`api/v1/configurations/${id}`, { method: "DELETE" });
  return response.ok ? { ok: true, value: null } : { ok: false, error: `Delete failed (${response.status})` };
}

async function readEnv(): Promise<EnvVar[]> {
  const response = await fetch("api/v1/settings");
  const settings = await response.json();
  return Object.entries(settings.env ?? {}).map(([key, entry]) => {
    const value = entry as Partial<EnvVar> | string;
    return typeof value === "string" ? { id: key, key, value, visibility: "visible" } : { id: key, key, value: value.value ?? "", visibility: value.visibility ?? "visible" };
  });
}

async function writeEnv(vars: EnvVar[]): Promise<void> {
  const settingsResponse = await fetch("api/v1/settings");
  const settings = await settingsResponse.json();
  settings.env = Object.fromEntries(vars.map((entry) => [entry.key, { value: entry.value, visibility: entry.visibility }]));
  await fetch("api/v1/settings", { method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify(settings) });
}

export async function createEnvVar(input: Omit<EnvVar, "id">): Promise<EnvVar | null> {
  const vars = await readEnv();
  const next = { ...input, id: input.key };
  await writeEnv([...vars.filter((entry) => entry.key !== input.key), next]);
  return next;
}

export async function updateEnvVar(id: string, input: Omit<EnvVar, "id">): Promise<EnvVar | null> {
  const vars = await readEnv();
  const next = { ...input, id: input.key };
  await writeEnv([...vars.filter((entry) => entry.id !== id && entry.key !== input.key), next]);
  return next;
}

export async function deleteEnvVar(id: string): Promise<boolean> {
  await writeEnv((await readEnv()).filter((entry) => entry.id !== id));
  return true;
}

export interface ResolveImportResult {
  imported: Record<string, unknown>;
  resolved: Record<string, unknown>;
  importsResolved: number;
}

export async function resolveImport(document: Record<string, unknown>): Promise<Result<ResolveImportResult>> {
  const imported = document.import && typeof document.import === "object" && !Array.isArray(document.import)
    ? (document.import as Record<string, unknown>)
    : {};
  const resolved = { ...imported, ...document };
  delete resolved.import;
  return { ok: true, value: { imported, resolved, importsResolved: document.import ? 1 : 0 } };
}
