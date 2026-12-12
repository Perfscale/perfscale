export interface ProModuleEntry {
  description: string;
  actions: string[];
  allowed: boolean;
}

export function getCachedProModules(): ProModuleEntry[] {
  return [];
}

export async function ensureProModules(): Promise<ProModuleEntry[]> {
  return [];
}
