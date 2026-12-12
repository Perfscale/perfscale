import { useMemo, useState } from "react";
import { Activity, Radio } from "lucide-react";
import { CustomDashboard } from "@/components/CustomDashboard";
import type { RunReport } from "@/lib/reports";
import { formatDuration, formatNumber, latency, metricValue, runErrorRate, runName, runRequests, runRps } from "@/lib/reports";

function Tile({ label, value, hint }: { label: string; value: string; hint?: string }) {
  return <div className="rounded-lg border border-border bg-card p-4"><p className="text-xs text-muted-foreground">{label}</p><p className="mt-2 font-mono text-2xl font-semibold">{value}</p>{hint && <p className="mt-1 text-[11px] text-muted-foreground">{hint}</p>}</div>;
}

function protocol(action: string): string {
  if (action.includes("grpc")) return "gRPC";
  if (action.includes("ws-")) return "WebSocket";
  if (action.includes("db-")) return "SQL";
  if (action.includes("tcp")) return "TCP";
  if (action.includes("udp")) return "UDP";
  if (action.includes("http")) return "HTTP";
  return "Other";
}

export function MagicMetrics({ reports }: { reports: RunReport[] }) {
  const tests = useMemo(() => [...new Set(reports.map(runName))], [reports]);
  const [tab, setTab] = useState<"test" | "custom">("test");
  const [test, setTest] = useState("");
  const selectedTest = test || tests[0] || "";
  const runs = reports.filter((report) => runName(report) === selectedTest).reverse();
  const [runId, setRunId] = useState("");
  const selected = runs.find((report) => report.run.run_id === runId) ?? runs[0];
  const protocols = [...new Set((selected?.steps ?? []).map((step) => protocol(step.action)))];

  return <div className="space-y-6">
    <div><h1 className="text-3xl font-bold">Metrics</h1><p className="mt-1 text-muted-foreground">Dashboards generated from the actions and measurements in each report.</p></div>
    <div className="flex gap-1"><button onClick={() => setTab("test")} className={`rounded-md px-3 py-1.5 text-xs ${tab === "test" ? "bg-muted font-medium" : "text-muted-foreground"}`}>By test</button><button onClick={() => setTab("custom")} className={`rounded-md px-3 py-1.5 text-xs ${tab === "custom" ? "bg-muted font-medium" : "text-muted-foreground"}`}>Custom dashboard</button></div>
    {tab === "custom" ? <CustomDashboard reports={reports} /> : <>
    <div className="flex flex-wrap items-end gap-3">
      <label className="space-y-1.5 text-xs font-medium text-muted-foreground">Test<select aria-label="Metrics test" value={selectedTest} onChange={(event) => { setTest(event.target.value); setRunId(""); }} className="block h-9 w-72 rounded-md border border-border bg-background px-3 text-sm text-foreground">{tests.map((name) => <option key={name}>{name}</option>)}</select></label>
      <label className="space-y-1.5 text-xs font-medium text-muted-foreground">Run<select aria-label="Metrics run" value={selected?.run.run_id ?? ""} onChange={(event) => setRunId(event.target.value)} disabled={!runs.length} className="block h-9 w-72 rounded-md border border-border bg-background px-3 text-sm text-foreground">{runs.map((report) => <option key={report.run.run_id} value={report.run.run_id}>{new Date(report.run.started_at).toLocaleString()} · {formatDuration(report.run.duration_s)}</option>)}</select></label>
      {protocols.map((name) => <span key={name} className="flex items-center gap-1.5 rounded-full border border-border/50 px-3 py-1.5 text-xs text-muted-foreground">{name === "HTTP" ? <Activity className="h-3.5 w-3.5" /> : <Radio className="h-3.5 w-3.5" />}{name}</span>)}
    </div>
    {!selected ? <div className="rounded-lg border border-dashed border-border py-20 text-center text-muted-foreground">No runs yet — trigger a test to see its metrics here.</div> : <>
      <section><h2 className="mb-3 text-sm font-semibold">Run overview</h2><div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4"><Tile label="Total operations" value={formatNumber(runRequests(selected), 0)} /><Tile label="Throughput" value={`${formatNumber(runRps(selected))} ops/s`} /><Tile label="Error rate" value={`${formatNumber(runErrorRate(selected) * 100, 2)}%`} /><Tile label="HTTP p95" value={latency(selected, "p95") === undefined ? "—" : `${formatNumber(latency(selected, "p95"), 1)} ms`} hint="For reports containing HTTP duration" /></div></section>
      {["dropped_iterations", "perfscale_report_dropped_series", "perfscale_report_dropped_snapshots", "perfscale_report_errors", "engine_log_lines_dropped", "engine_log_channel_depth_max"].some((name) => metricValue(selected, name) !== undefined) && <section><h2 className="mb-3 text-sm font-semibold">Saturation & delivery health</h2><div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">{[["dropped_iterations", "Dropped iterations"], ["perfscale_report_dropped_series", "Dropped series"], ["perfscale_report_dropped_snapshots", "Dropped snapshots"], ["perfscale_report_errors", "Report errors"], ["engine_log_lines_dropped", "Dropped log lines"], ["engine_log_channel_depth_max", "Max log backlog"]].filter(([name]) => metricValue(selected, name) !== undefined).map(([name, label]) => <Tile key={name} label={label} value={formatNumber(metricValue(selected, name), 0)} hint={name} />)}</div></section>}
      {(selected.steps ?? []).map((step, index) => <section key={`${step.name}-${index}`}><div className="mb-3 flex items-center gap-2"><h2 className="text-sm font-semibold">{step.name}</h2><span className="rounded bg-muted px-2 py-0.5 text-[10px] text-muted-foreground">{protocol(step.action)}</span><code className="text-xs text-muted-foreground">{step.action}</code></div><div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4"><Tile label="Operations" value={formatNumber(step.count, 0)} /><Tile label="Throughput" value={`${formatNumber(step.rate)} ops/s`} /><Tile label="Failed" value={formatNumber(step.failed, 0)} hint={step.count ? `${formatNumber(step.failed / step.count * 100, 2)}% of operations` : undefined} />{Object.entries(step.duration).filter(([name]) => ["p50", "p90", "p95", "p99", "max", "avg"].includes(name)).map(([name, value]) => <Tile key={name} label={`Latency ${name}`} value={`${formatNumber(value * 1000, 2)} ms`} />)}</div></section>)}
    </>}
    </>}
  </div>;
}
