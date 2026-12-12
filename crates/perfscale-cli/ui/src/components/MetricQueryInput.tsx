import { useMemo, useRef, useState } from "react";
import type { RunReport } from "@/lib/reports";

export function MetricQueryInput({ value, onChange, reports, label }: { value: string; onChange: (value: string) => void; reports: RunReport[]; label: string }) {
  const inputRef = useRef<HTMLInputElement>(null);
  const [open, setOpen] = useState(false);
  const metrics = useMemo(() => [...new Map(reports.flatMap((report) => report.metrics ?? []).map((metric) => [metric.name, metric])).values()], [reports]);
  const cursor = inputRef.current?.selectionStart ?? value.length;
  const token = value.slice(0, cursor).match(/[a-zA-Z_:][a-zA-Z0-9_:]*$/)?.[0] ?? "";
  const functions = ["sum", "avg", "min", "max", "rate", "histogram_quantile"];
  const operational = [
    ["perfscale_dropped_iterations", "Iterations dropped because all VUs were busy"],
    ["perfscale_report_dropped_series", "Metric series dropped during report delivery"],
    ["perfscale_report_dropped_snapshots", "Snapshots dropped during report delivery"],
    ["perfscale_report_errors", "Report delivery errors"],
    ["engine_log_lines_dropped", "Per-step log lines dropped after channel overflow"],
    ["engine_log_channel_depth_max", "Maximum engine log channel backlog"],
    ["engine_scheduler_lag_ms", "Virtual-user scheduler lag"],
    ["engine_arrival_queue_wait_ms", "Arrival-rate queue wait"],
    ["http_req_failed", "Failed HTTP requests"],
    ["pubsub_errors", "Pub/Sub operation errors"],
  ].map(([name, description]) => ({ name, description, family: "operations", unit: "", recorded: true, kind: "gauge" }));
  const allMetrics = [...metrics, ...operational.filter((item) => !metrics.some((metric) => metric.name === item.name))];
  const suggestions = [
    ...functions.filter((name) => name.startsWith(token)).map((name) => ({ name, description: "PromQL function", suffix: "(" })),
    ...allMetrics.filter((metric) => metric.name.includes(token)).map((metric) => ({ name: metric.name, description: `${metric.family} · ${metric.unit} · ${metric.description}`, suffix: "" })),
  ].slice(0, 12);

  function select(name: string, suffix: string) {
    const start = cursor - token.length;
    const next = `${value.slice(0, start)}${name}${suffix}${value.slice(cursor)}`;
    onChange(next);
    setOpen(false);
    requestAnimationFrame(() => { inputRef.current?.focus(); inputRef.current?.setSelectionRange(start + name.length + suffix.length, start + name.length + suffix.length); });
  }

  return <div className="relative mt-4">
    <input ref={inputRef} aria-label={label} value={value} onChange={(event) => { onChange(event.target.value); setOpen(true); }} onFocus={() => setOpen(true)} onBlur={() => setTimeout(() => setOpen(false), 150)} onKeyDown={(event) => { if (event.key === "Escape") setOpen(false); }} placeholder="sum(rate(http_reqs_total[1m]))" className="h-8 w-full rounded border border-border bg-background px-2 font-mono text-xs outline-none focus:border-primary" autoComplete="off" />
    {open && suggestions.length > 0 && <div className="absolute left-0 right-0 top-9 z-30 max-h-64 overflow-y-auto rounded-md border border-border bg-popover p-1 shadow-xl">{suggestions.map((suggestion) => <button key={suggestion.name} type="button" onMouseDown={(event) => event.preventDefault()} onClick={() => select(suggestion.name, suggestion.suffix)} className="block w-full rounded px-2 py-1.5 text-left hover:bg-muted"><code className="text-xs text-primary">{suggestion.name}{suggestion.suffix}</code><span className="mt-0.5 block truncate text-[10px] text-muted-foreground">{suggestion.description}</span></button>)}</div>}
  </div>;
}
