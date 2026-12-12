import { useEffect, useState } from "react";
import { ConfigurationsTable } from "@/components/ConfigurationsTable";
import { EnvVariablesSection } from "@/components/EnvVariablesSection";
import type { EnvVar } from "@/lib/config-api";

export function ConfigurationsPage() {
  const [envVars, setEnvVars] = useState<EnvVar[]>([]);
  useEffect(() => {
    void fetch("api/v1/settings").then((response) => response.json()).then((settings) => {
      setEnvVars(Object.entries(settings.env ?? {}).map(([key, value]) => {
        const entry = value as Partial<EnvVar> | string;
        return typeof entry === "string" ? { id: key, key, value: entry, visibility: "visible" } : { id: key, key, value: entry.value ?? "", visibility: entry.visibility ?? "visible" };
      }));
    });
  }, []);
  return <div className="space-y-6">
    <div><h1 className="mb-2 text-3xl font-bold">Configurations</h1><p className="text-muted-foreground">Manage your local load test configurations.</p></div>
    <ConfigurationsTable />
    <EnvVariablesSection initialEnvVars={envVars} />
  </div>;
}
