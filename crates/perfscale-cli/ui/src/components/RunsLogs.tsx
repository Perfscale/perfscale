import { useEffect, useMemo, useState } from "react";
import { AlertCircle, ExternalLink, FileText, Server, User, X } from "lucide-react";
import type { RunReport } from "@/lib/reports";
import { formatDuration, runName, runStatus } from "@/lib/reports";
import { StatusBadge } from "@/components/Runs";
import { Button } from "@/components/ui/button";

interface Activity {
  ts: number;
  action: string;
  id: string;
  name: string;
}

function ActionBadge({ action }: { action: string }) {
  const color = action.includes("run")
    ? "bg-blue-500/15 text-blue-400"
    : action.includes("configuration") || action.includes("test.created")
      ? "bg-emerald-500/15 text-emerald-400"
      : "bg-muted text-muted-foreground";
  return <span className={`inline-flex rounded px-2 py-0.5 text-xs font-medium ${color}`}>{action}</span>;
}

export function RunsLogs({ reports, openRun }: { reports: RunReport[]; openRun: (id: string) => void }) {
  const [events, setEvents] = useState<Activity[]>([]);
  const [actionFilter, setActionFilter] = useState("all");
  const [bannerDismissed, setBannerDismissed] = useState(false);
  useEffect(() => {
    const load = () => void fetch("api/v1/events").then((response) => response.json()).then((data) => setEvents(data.events ?? []));
    load();
    const timer = setInterval(load, 2000);
    return () => clearInterval(timer);
  }, []);
  const actions = useMemo(() => [...new Set(events.map((event) => event.action))].sort(), [events]);
  const filtered = events.filter((event) => actionFilter === "all" || event.action === actionFilter).reverse();

  return <div className="space-y-6">
    <div><h1 className="mb-2 text-3xl font-bold">Runs & Logs</h1><p className="text-muted-foreground">Inspect local test executions and configuration activity.</p></div>
    {!bannerDismissed && <section className="flex items-start justify-between rounded-lg border border-border bg-muted/50 p-4"><div className="flex items-start gap-3"><AlertCircle className="mt-0.5 h-5 w-5 text-muted-foreground" /><div><p className="mb-1 text-sm font-medium">Activity log</p><p className="text-sm text-muted-foreground">Test creation, configuration changes and every local run are recorded here. Run logs remain available even when execution fails.</p></div></div><Button variant="ghost" size="icon" className="h-6 w-6" onClick={() => setBannerDismissed(true)}><X className="h-4 w-4" /></Button></section>}

    <section className="overflow-hidden rounded-xl border border-border bg-card">
      <div className="border-b border-border px-5 py-4"><h2 className="text-sm font-semibold">Test runs</h2></div>
      {reports.length === 0 ? <div className="flex items-center gap-3 p-6 text-sm text-muted-foreground"><FileText className="h-4 w-4" />Completed reports will appear here. In-progress and failed launches are available in Activity below.</div> : <table className="w-full text-sm"><thead className="bg-muted/40 text-left text-xs uppercase tracking-wider text-muted-foreground"><tr><th className="px-5 py-3 font-medium">Run</th><th className="px-4 py-3 font-medium">Status</th><th className="px-4 py-3 font-medium">Started</th><th className="px-4 py-3 font-medium">Machine / resources</th><th className="px-4 py-3 text-right font-medium">Duration</th><th className="px-4 py-3 text-right font-medium">Log</th></tr></thead><tbody>{reports.slice().reverse().map((report) => {
        const testId = typeof report.run.labels?.testid === "string" ? report.run.labels.testid : null;
        return <tr key={report.run.run_id} className="border-t border-border hover:bg-muted/30"><td className="px-5 py-3"><button onClick={() => openRun(report.run.run_id)} className="font-medium text-primary hover:underline">{runName(report)}</button><div className="mt-0.5 font-mono text-xs text-muted-foreground">{report.run.run_id.slice(0, 12)}</div></td><td className="px-4 py-3"><StatusBadge status={runStatus(report)} /></td><td className="px-4 py-3 text-muted-foreground">{new Date(report.run.started_at).toLocaleString()}</td><td className="px-4 py-3 text-xs"><div>{report.resources?.machine ?? "localhost"}</div>{report.resources ? <div className="mt-0.5 font-mono text-muted-foreground">CPU max {report.resources.max_cpu_percent.toFixed(1)}% · RAM max {(report.resources.max_memory_bytes / 1048576).toFixed(1)} MiB</div> : <div className="text-muted-foreground">Resource data unavailable</div>}</td><td className="px-4 py-3 text-right font-mono">{formatDuration(report.run.duration_s)}</td><td className="px-4 py-3 text-right">{testId && <a href={`api/v1/tests/${testId}/log`} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1.5 text-xs text-primary hover:underline"><ExternalLink className="h-3.5 w-3.5" />Raw log</a>}</td></tr>;
      })}</tbody></table>}
    </section>

    <div className="flex flex-wrap gap-3">
      <select aria-label="Action filter" value={actionFilter} onChange={(event) => setActionFilter(event.target.value)} className="h-9 w-[220px] rounded-md border border-border bg-background px-3 text-sm"><option value="all">All actions</option>{actions.map((action) => <option key={action} value={action}>{action}</option>)}</select>
      {actionFilter !== "all" && <Button variant="outline" size="sm" onClick={() => setActionFilter("all")}>Clear filters</Button>}
    </div>
    <section className="rounded-lg border border-border bg-card p-6">
      <h2 className="mb-4 text-sm font-semibold">Activity</h2>
      <div className="overflow-hidden rounded-lg border border-border"><table className="w-full"><thead className="border-b border-border bg-muted/50"><tr><th className="w-44 px-4 py-3 text-left text-xs font-medium uppercase tracking-wider text-muted-foreground">Timestamp</th><th className="px-4 py-3 text-left text-xs font-medium uppercase tracking-wider text-muted-foreground">Action</th><th className="w-40 px-4 py-3 text-left text-xs font-medium uppercase tracking-wider text-muted-foreground">Actor</th><th className="px-4 py-3 text-left text-xs font-medium uppercase tracking-wider text-muted-foreground">Target</th><th className="w-28 px-4 py-3 text-left text-xs font-medium uppercase tracking-wider text-muted-foreground">Log</th></tr></thead><tbody className="divide-y divide-border">{filtered.length ? filtered.map((event, index) => <tr key={`${event.ts}-${index}`} className="hover:bg-muted/30"><td className="whitespace-nowrap px-4 py-3 font-mono text-xs text-muted-foreground">{new Date(event.ts).toLocaleString()}</td><td className="px-4 py-3"><ActionBadge action={event.action} /></td><td className="px-4 py-3 text-xs italic text-muted-foreground"><User className="mr-1 inline h-3 w-3" />system</td><td className="px-4 py-3 text-sm"><span className="font-medium">{event.name}</span><span className="ml-2 font-mono text-xs text-muted-foreground"><Server className="mr-1 inline h-3 w-3" />{event.id}</span></td><td className="px-4 py-3">{event.action.startsWith("run.") && <a aria-label={`Open log for ${event.name}`} href={`api/v1/tests/${event.id}/log`} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1 text-xs text-primary hover:underline"><ExternalLink className="h-3 w-3" />Open</a>}</td></tr>) : <tr><td colSpan={5} className="px-4 py-12 text-center text-muted-foreground">No activity recorded yet. Creating and running tests will appear here.</td></tr>}</tbody></table></div>
      {filtered.length > 0 && <p className="mt-3 text-xs text-muted-foreground">Showing {filtered.length} of {events.length} entries</p>}
    </section>
  </div>;
}
