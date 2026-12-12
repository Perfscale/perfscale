export interface LocalInfo {
  name: string;
  status: string;
  os: string;
  arch: string;
  version: string;
  cpu_count?: number;
  cpu_brand?: string;
  memory_total_bytes?: number;
  data_dir?: string;
}

export interface LocalSettings {
  env: Record<string, string>;
  defaults: { vus: number; duration: string };
  theme: "system" | "light" | "dark";
}

export async function getLocalInfo(): Promise<LocalInfo> {
  const response = await fetch("api/v1/local");
  if (!response.ok) throw new Error("Failed to read local machine");
  return response.json() as Promise<LocalInfo>;
}

export async function getSettings(): Promise<LocalSettings> {
  const response = await fetch("api/v1/settings");
  if (!response.ok) throw new Error("Failed to read settings");
  return response.json() as Promise<LocalSettings>;
}

export async function saveSettings(settings: LocalSettings): Promise<void> {
  const response = await fetch("api/v1/settings", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(settings),
  });
  if (!response.ok) throw new Error("Failed to save settings");
}
