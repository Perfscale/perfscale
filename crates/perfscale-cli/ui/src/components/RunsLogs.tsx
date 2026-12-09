import { ExternalLink, FileText } from "lucide-react";
import type { RunReport } from "@/lib/reports";
import { formatDuration, runName, runStatus } from "@/lib/reports";
import { StatusBadge } from "@/components/Runs";

export function RunsLogs({ reports, openRun }: { reports: RunReport[]; openRun: (id: string) => void }) {
  return <div className="space-y-6">
    <div><h1 className="text-3xl font-bold">Runs & Logs</h1><p className="mt-1 text-muted-foreground">Execution history and raw output from local test runs.</p></div>
    <section className="overflow-hidden rounded-xl border border-border bg-card">
      {reports.length === 0 ? <div className="flex flex-col items-center gap-3 p-16 text-muted-foreground"><FileText className="h-10 w-10 opacity-30" /><p className="text-sm">Run a test from the Tests editor to collect logs.</p></div> : <table className="w-full text-sm"><thead className="bg-muted/40 text-left text-xs uppercase tracking-wider text-muted-foreground"><tr><th className="px-5 py-3 font-medium">Run</th><th className="px-4 py-3 font-medium">Status</th><th className="px-4 py-3 font-medium">Started</th><th className="px-4 py-3 text-right font-medium">Duration</th><th className="px-4 py-3 text-right font-medium">Log</th></tr></thead><tbody>{reports.slice().reverse().map((report) => {
        const testId = typeof report.run.labels?.testid === "string" ? report.run.labels.testid : null;
        return <tr key={report.run.run_id} className="border-t border-border"><td className="px-5 py-3"><button onClick={() => openRun(report.run.run_id)} className="font-medium text-primary hover:underline">{runName(report)}</button><div className="mt-0.5 font-mono text-xs text-muted-foreground">{report.run.run_id.slice(0, 12)}</div></td><td className="px-4 py-3"><StatusBadge status={runStatus(report)} /></td><td className="px-4 py-3 text-muted-foreground">{new Date(report.run.started_at).toLocaleString()}</td><td className="px-4 py-3 text-right font-mono">{formatDuration(report.run.duration_s)}</td><td className="px-4 py-3 text-right">{testId ? <a href={`api/v1/tests/${testId}/log`} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1.5 text-xs text-primary hover:underline"><ExternalLink className="h-3.5 w-3.5" />Raw log</a> : <span className="text-xs text-muted-foreground">External ingest</span>}</td></tr>;
      })}</tbody></table>}
    </section>
  </div>;
}
