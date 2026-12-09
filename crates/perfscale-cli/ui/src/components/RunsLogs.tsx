import { useEffect, useState } from "react";
import { ExternalLink, FileText, Info } from "lucide-react";
import type { RunReport } from "@/lib/reports";
import { formatDuration, runName, runStatus } from "@/lib/reports";
import { StatusBadge } from "@/components/Runs";

export function RunsLogs({ reports, openRun }: { reports: RunReport[]; openRun: (id: string) => void }) {
  const [events, setEvents] = useState<Array<{ ts: number; action: string; id: string; name: string }>>([]);
  useEffect(() => {
    const load = () => void fetch("api/v1/events").then((response) => response.json()).then((data) => setEvents(data.events ?? []));
    load();
    const timer = setInterval(load, 3000);
    return () => clearInterval(timer);
  }, []);
  return <div className="space-y-6">
    <div><h1 className="text-3xl font-bold">Runs & Logs</h1><p className="mt-1 text-muted-foreground">Execution history and raw output from local test runs.</p></div>
    {events.length > 0 && <section className="rounded-xl border border-border bg-card p-4"><h2 className="mb-3 text-sm font-semibold">System activity</h2><div className="max-h-56 space-y-2 overflow-y-auto">{events.slice().reverse().slice(0, 20).map((event, index) => <div key={`${event.ts}-${index}`} className="flex items-center gap-3 text-xs"><Info className="h-3.5 w-3.5 text-primary" /><span className="text-muted-foreground">{new Date(event.ts).toLocaleString()}</span><code className="rounded bg-muted px-1.5 py-0.5">{event.action}</code><span>{event.name}</span><span className="font-mono text-muted-foreground">{event.id}</span></div>)}</div></section>}
    <section className="overflow-hidden rounded-xl border border-border bg-card">
      {reports.length === 0 ? <div className="flex flex-col items-center gap-3 p-16 text-muted-foreground"><FileText className="h-10 w-10 opacity-30" /><p className="text-sm">Run a test from the Tests editor to collect logs.</p></div> : <table className="w-full text-sm"><thead className="bg-muted/40 text-left text-xs uppercase tracking-wider text-muted-foreground"><tr><th className="px-5 py-3 font-medium">Run</th><th className="px-4 py-3 font-medium">Status</th><th className="px-4 py-3 font-medium">Started</th><th className="px-4 py-3 text-right font-medium">Duration</th><th className="px-4 py-3 text-right font-medium">Log</th></tr></thead><tbody>{reports.slice().reverse().map((report) => {
        const testId = typeof report.run.labels?.testid === "string" ? report.run.labels.testid : null;
        return <tr key={report.run.run_id} className="border-t border-border"><td className="px-5 py-3"><button onClick={() => openRun(report.run.run_id)} className="font-medium text-primary hover:underline">{runName(report)}</button><div className="mt-0.5 font-mono text-xs text-muted-foreground">{report.run.run_id.slice(0, 12)}</div></td><td className="px-4 py-3"><StatusBadge status={runStatus(report)} /></td><td className="px-4 py-3 text-muted-foreground">{new Date(report.run.started_at).toLocaleString()}</td><td className="px-4 py-3 text-right font-mono">{formatDuration(report.run.duration_s)}</td><td className="px-4 py-3 text-right">{testId ? <a href={`api/v1/tests/${testId}/log`} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1.5 text-xs text-primary hover:underline"><ExternalLink className="h-3.5 w-3.5" />Raw log</a> : <span className="text-xs text-muted-foreground">External ingest</span>}</td></tr>;
      })}</tbody></table>}
    </section>
  </div>;
}
