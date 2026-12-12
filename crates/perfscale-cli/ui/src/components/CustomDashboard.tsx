import { useEffect, useState } from "react";
import { Plus, Save, Trash2 } from "lucide-react";
import type { RunReport } from "@/lib/reports";
import { formatNumber, latency, runErrorRate, runRequests, runRps } from "@/lib/reports";
import { Button } from "@/components/ui/button";
import { evaluateMetricQuery } from "@/lib/promql";
import { Area, AreaChart, Bar, BarChart, CartesianGrid, Line, LineChart, ResponsiveContainer, Tooltip, XAxis, YAxis } from "recharts";
import { MetricQueryInput } from "@/components/MetricQueryInput";

type Panel = { id: string; title: string; metric: string; step: string; query?: string; viz?: "stat" | "line" | "area" | "bar" };
type Dashboard = { panels: Panel[] };

export function CustomDashboard({ reports }: { reports: RunReport[] }) {
  const [dashboard, setDashboard] = useState<Dashboard>({ panels: [] });
  const [runId, setRunId] = useState("");
  const [saved, setSaved] = useState(false);
  useEffect(() => { void fetch("api/v1/dashboard").then((response) => response.json()).then(setDashboard); }, []);
  const selected = reports.find((report) => report.run.run_id === runId) ?? reports.at(-1);

  function value(panel: Panel): string {
    if (!selected) return "—";
    if (panel.query?.trim()) return formatNumber(evaluateMetricQuery(selected, panel.query), 3);
    const step = selected.steps?.find((item) => item.name === panel.step) ?? selected.steps?.[0];
    const values: Record<string, number | undefined> = {
      rps: runRps(selected), requests: runRequests(selected), errors: runErrorRate(selected) * 100,
      http_p95: latency(selected, "p95"), step_count: step?.count, step_rate: step?.rate,
      step_failed: step?.failed, step_p95: step?.duration.p95 === undefined ? undefined : step.duration.p95 * 1000,
    };
    return formatNumber(values[panel.metric], 2);
  }

  function save() {
    void fetch("api/v1/dashboard", { method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify(dashboard) }).then(() => { setSaved(true); setTimeout(() => setSaved(false), 1500); });
  }

  function chart(panel: Panel) {
    const data = reports.map((report) => ({
      time: new Date(report.run.started_at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }),
      value: panel.query?.trim() ? evaluateMetricQuery(report, panel.query) ?? 0 : panel.metric === "rps" ? runRps(report) : panel.metric === "requests" ? runRequests(report) : runErrorRate(report) * 100,
    }));
    const axes = <><CartesianGrid strokeDasharray="3 3" opacity={0.2} /><XAxis dataKey="time" tick={{ fontSize: 10 }} /><YAxis tick={{ fontSize: 10 }} width={45} /><Tooltip contentStyle={{ background: "hsl(var(--popover))", border: "1px solid hsl(var(--border))", fontSize: 12 }} /></>;
    return <div className="mt-4 h-44 w-full"><ResponsiveContainer width="100%" height="100%">{panel.viz === "bar" ? <BarChart data={data}>{axes}<Bar dataKey="value" fill="hsl(var(--primary))" radius={[2, 2, 0, 0]} /></BarChart> : panel.viz === "line" ? <LineChart data={data}>{axes}<Line type="monotone" dataKey="value" stroke="hsl(var(--primary))" strokeWidth={2} dot={false} /></LineChart> : <AreaChart data={data}>{axes}<Area type="monotone" dataKey="value" stroke="hsl(var(--primary))" fill="hsl(var(--primary))" fillOpacity={0.15} strokeWidth={2} /></AreaChart>}</ResponsiveContainer></div>;
  }

  return <div className="space-y-5">
    <div className="flex flex-wrap items-end justify-between gap-3">
      <label className="space-y-1.5 text-xs font-medium text-muted-foreground">Run<select aria-label="Custom dashboard run" value={selected?.run.run_id ?? ""} onChange={(event) => setRunId(event.target.value)} className="block h-9 w-72 rounded-md border border-border bg-background px-3 text-sm text-foreground">{reports.slice().reverse().map((report) => <option key={report.run.run_id} value={report.run.run_id}>{new Date(report.run.started_at).toLocaleString()}</option>)}</select></label>
      <div className="flex gap-2"><Button variant="outline" onClick={() => setDashboard({ panels: [...dashboard.panels, { id: crypto.randomUUID(), title: "New panel", metric: "rps", step: "" }] })}><Plus className="h-4 w-4" />Add stat</Button><Button variant="outline" onClick={() => setDashboard({ panels: [...dashboard.panels, { id: crypto.randomUUID(), title: "New chart", metric: "rps", step: "", viz: "area" }] })}><Plus className="h-4 w-4" />Add chart</Button><Button onClick={save}><Save className="h-4 w-4" />{saved ? "Saved" : "Save dashboard"}</Button></div>
    </div>
    <p className="text-xs text-muted-foreground">Panels are stored locally in <code>.perfscale/dashboard.json</code>.</p>
    {dashboard.panels.length === 0 ? <div className="rounded-lg border border-dashed border-border py-20 text-center text-muted-foreground">Add a panel to build your custom dashboard.</div> : <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">{dashboard.panels.map((panel, index) => <section key={panel.id} className="rounded-lg border border-border bg-card"><div className="flex items-center gap-2 border-b border-border p-3"><input aria-label={`Panel ${index + 1} title`} value={panel.title} onChange={(event) => setDashboard({ panels: dashboard.panels.map((item) => item.id === panel.id ? { ...item, title: event.target.value } : item) })} className="min-w-0 flex-1 bg-transparent text-sm font-medium outline-none" /><button aria-label={`Remove ${panel.title}`} onClick={() => setDashboard({ panels: dashboard.panels.filter((item) => item.id !== panel.id) })} className="text-muted-foreground hover:text-destructive"><Trash2 className="h-4 w-4" /></button></div><div className="p-4"><p className="font-mono text-3xl font-semibold">{value(panel)}</p>{panel.viz && panel.viz !== "stat" && chart(panel)}<MetricQueryInput label={`Panel ${index + 1} PromQL`} value={panel.query ?? ""} reports={reports} onChange={(query) => setDashboard({ panels: dashboard.panels.map((item) => item.id === panel.id ? { ...item, query } : item) })} /><p className="mt-1 text-[10px] text-muted-foreground">Optional PromQL-style query. Overrides the selectors below.</p><div className="mt-4 grid grid-cols-3 gap-2"><select aria-label={`Panel ${index + 1} visualization`} value={panel.viz ?? "stat"} onChange={(event) => setDashboard({ panels: dashboard.panels.map((item) => item.id === panel.id ? { ...item, viz: event.target.value as Panel["viz"] } : item) })} className="h-8 rounded border border-border bg-background px-2 text-xs"><option value="stat">Stat</option><option value="line">Line</option><option value="area">Area</option><option value="bar">Bar</option></select><select aria-label={`Panel ${index + 1} metric`} value={panel.metric} onChange={(event) => setDashboard({ panels: dashboard.panels.map((item) => item.id === panel.id ? { ...item, metric: event.target.value } : item) })} className="h-8 rounded border border-border bg-background px-2 text-xs"><option value="rps">Run throughput</option><option value="requests">Run operations</option><option value="errors">Run error rate %</option><option value="http_p95">HTTP p95 ms</option><option value="step_count">Step operations</option><option value="step_rate">Step throughput</option><option value="step_failed">Step failed</option><option value="step_p95">Step p95 ms</option></select><select aria-label={`Panel ${index + 1} step`} value={panel.step} onChange={(event) => setDashboard({ panels: dashboard.panels.map((item) => item.id === panel.id ? { ...item, step: event.target.value } : item) })} className="h-8 rounded border border-border bg-background px-2 text-xs"><option value="">First step</option>{(selected?.steps ?? []).map((step) => <option key={step.name} value={step.name}>{step.name}</option>)}</select></div></div></section>)}</div>}
  </div>;
}
