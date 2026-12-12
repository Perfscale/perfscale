import type { RunReport } from "@/lib/reports";

function seriesValue(series: NonNullable<RunReport["metrics"]>[number]["series"], quantile?: string): number {
  return (series ?? []).reduce((sum, item) => {
    if (quantile) return sum + (item.quantiles?.[quantile] ?? 0);
    return sum + (item.value ?? item.count ?? 0);
  }, 0);
}

export function evaluateMetricQuery(report: RunReport | undefined, query: string): number | undefined {
  if (!report || !query.trim()) return undefined;
  const quantile = query.match(/histogram_quantile\(\s*([\d.]+)\s*,/)?.[1];
  const rate = /(?:^|\()\s*(?:sum\s*\(\s*)?rate\s*\(/.test(query);
  let metricName = query.match(/([a-zA-Z_:][a-zA-Z0-9_:]*)\s*(?:\{[^}]*\})?\s*(?:\[[^\]]+\])?/)?.[1];
  if (!metricName || ["sum", "rate", "histogram_quantile", "avg", "max", "min"].includes(metricName)) {
    const names = [...query.matchAll(/([a-zA-Z_:][a-zA-Z0-9_:]*)\s*(?:\{[^}]*\})?\s*\[/g)];
    metricName = names.at(-1)?.[1];
  }
  if (!metricName) return undefined;
  const canonicalName = metricName.replace(/^perfscale_/, "").replace(/_total$/, "");
  const metric = report.metrics?.find((item) => item.name === metricName || item.name === canonicalName);
  if (!metric) return undefined;
  const labels = Object.fromEntries([...query.matchAll(/(\w+)\s*=\s*"([^"]*)"/g)].map((match) => [match[1], match[2]]));
  const filtered = (metric.series ?? []).filter((series) => Object.entries(labels).every(([key, value]) => series.labels?.[key] === value));
  let value = seriesValue(filtered, quantile);
  if (/histogram_quantile/.test(query) && filtered.length) value /= filtered.length;
  if (/^avg\s*\(/.test(query) && filtered.length) value /= filtered.length;
  if (/^max\s*\(/.test(query)) value = Math.max(...filtered.map((series) => seriesValue([series], quantile)));
  if (/^min\s*\(/.test(query)) value = Math.min(...filtered.map((series) => seriesValue([series], quantile)));
  if (rate) value /= Math.max(report.run.duration_s, 0.001);
  return Number.isFinite(value) ? value : undefined;
}
