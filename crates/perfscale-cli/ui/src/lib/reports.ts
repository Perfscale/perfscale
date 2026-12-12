export interface RunReport {
  schemaVersion: string;
  run: {
    run_id: string;
    engine: string;
    perfscale_version: string;
    vus?: number;
    started_at: string;
    duration_s: number;
    labels?: Record<string, unknown>;
  };
  resources?: { machine: string; runner_pid?: number; max_cpu_percent: number; max_memory_bytes: number };
  steps?: Array<{
    name: string;
    action: string;
    count: number;
    failed: number;
    rate: number;
    duration: Record<string, number>;
  }>;
  verdicts?: Array<{ threshold: string; expression: string; pass: boolean; observed: number }>;
  metrics?: Array<{
    name: string;
    family: string;
    kind: string;
    unit: string;
    description: string;
    recorded: boolean;
    series?: Array<{
      labels?: Record<string, unknown>;
      quantiles?: Record<string, number>;
      count?: number;
      sum?: number;
      value?: number;
      total?: number;
      failed?: number;
    }>;
  }>;
}

export function runStatus(report: RunReport): "passed" | "failed" {
  return report.verdicts?.some((v) => !v.pass) ? "failed" : "passed";
}

export function runName(report: RunReport): string {
  const labels = report.run.labels ?? {};
  return String(labels.test ?? labels.name ?? labels.testid ?? report.steps?.[0]?.name ?? "Load test");
}

export function metric(report: RunReport, name: string) {
  return report.metrics?.find((m) => m.name === name && m.recorded);
}

export function metricValue(report: RunReport, name: string): number | undefined {
  const series = metric(report, name)?.series?.[0];
  return series?.value ?? series?.count;
}

export function runRps(report: RunReport): number {
  const total = metricValue(report, "http_reqs");
  if (total !== undefined) return total / Math.max(report.run.duration_s, 0.001);
  return report.steps?.reduce((sum, step) => sum + step.rate, 0) ?? 0;
}

export function runRequests(report: RunReport): number {
  return metricValue(report, "http_reqs") ?? report.steps?.reduce((sum, step) => sum + step.count, 0) ?? 0;
}

export function runErrorRate(report: RunReport): number {
  const series = metric(report, "http_req_failed")?.series?.[0];
  if (series?.total) return (series.failed ?? 0) / series.total;
  const steps = report.steps ?? [];
  const count = steps.reduce((sum, step) => sum + step.count, 0);
  return count ? steps.reduce((sum, step) => sum + step.failed, 0) / count : 0;
}

export function latency(report: RunReport, quantile: string): number | undefined {
  const q = metric(report, "http_req_duration")?.series?.[0]?.quantiles;
  const value = q?.[quantile];
  return value === undefined ? undefined : value * 1000;
}

export function formatNumber(value: number | undefined, digits = 1): string {
  if (value === undefined || !Number.isFinite(value)) return "—";
  return value.toLocaleString(undefined, { maximumFractionDigits: digits });
}

export function formatDuration(seconds: number): string {
  if (seconds < 60) return `${seconds.toFixed(seconds < 10 ? 1 : 0)}s`;
  return `${Math.floor(seconds / 60)}m ${Math.round(seconds % 60)}s`;
}
