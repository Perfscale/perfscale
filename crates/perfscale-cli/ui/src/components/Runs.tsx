import { Activity, AlertTriangle, ArrowRight, CheckCircle2, Clock3, Inbox, XCircle, Zap } from "lucide-react";
import type { RunReport } from "@/lib/reports";
import { formatDuration, formatNumber, runErrorRate, runName, runRequests, runRps, runStatus } from "@/lib/reports";

export function StatusBadge({ status }: { status: "passed" | "failed" }) {
  const failed = status === "failed";
  return (
    <span className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-xs font-medium ${failed ? "border-red-500/20 bg-red-500/10 text-red-500" : "border-emerald-500/20 bg-emerald-500/10 text-emerald-500"}`}>
      {failed ? <XCircle className="h-3.5 w-3.5" /> : <CheckCircle2 className="h-3.5 w-3.5" />}
      {failed ? "Failed" : "Passed"}
    </span>
  );
}

export function StatCard({ label, value, sub, icon: Icon, danger }: { label: string; value: string; sub?: string; icon: typeof Activity; danger?: boolean }) {
  return (
    <div className="rounded-xl border border-border bg-card p-5 shadow-sm">
      <div className="flex items-start justify-between">
        <div>
          <p className="mb-1 text-xs uppercase tracking-wider text-muted-foreground">{label}</p>
          <p className={`font-mono text-2xl font-bold ${danger ? "text-red-500" : ""}`}>{value}</p>
          {sub && <p className="mt-1 text-xs text-muted-foreground">{sub}</p>}
        </div>
        <div className="rounded-lg bg-muted p-2"><Icon className="h-4 w-4 text-muted-foreground" /></div>
      </div>
    </div>
  );
}

export function Runs({ reports, openRun }: { reports: RunReport[]; openRun: (id: string) => void }) {
  const latest = reports.at(-1);
  const failed = reports.filter((report) => runStatus(report) === "failed").length;
  const totalRequests = reports.reduce((sum, report) => sum + runRequests(report), 0);
  return (
    <div className="space-y-6">
      <div>
        <h1 className="text-2xl font-bold">Overview</h1>
        <p className="mt-1 text-sm text-muted-foreground">Local load testing, without an account or external control plane.</p>
      </div>
      <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
        <StatCard label="Runs" value={formatNumber(reports.length, 0)} sub={`${failed} failed`} icon={Activity} />
        <StatCard label="Requests" value={formatNumber(totalRequests, 0)} sub="Across saved runs" icon={Zap} />
        <StatCard label="Latest RPS" value={latest ? formatNumber(runRps(latest)) : "—"} sub={latest ? runName(latest) : "No runs yet"} icon={Clock3} />
        <StatCard label="Latest errors" value={latest ? `${formatNumber(runErrorRate(latest) * 100, 2)}%` : "—"} sub="Most recent run" icon={AlertTriangle} danger={!!latest && runErrorRate(latest) >= 0.01} />
      </div>
      <section className="overflow-hidden rounded-xl border border-border bg-card">
        <div className="border-b border-border px-5 py-4">
          <h2 className="font-semibold">Run history</h2>
          <p className="mt-0.5 text-xs text-muted-foreground">Stored locally in .perfscale/serve/runs.jsonl</p>
        </div>
        {reports.length === 0 ? (
          <div className="flex flex-col items-center gap-3 px-6 py-16 text-center text-muted-foreground">
            <Inbox className="h-10 w-10 opacity-40" />
            <p className="max-w-xl text-sm">Run a test with <code className="rounded bg-muted px-1.5 py-0.5">--report http://localhost:7999</code> and its report will appear here.</p>
          </div>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-sm">
              <thead className="bg-muted/40 text-left text-xs uppercase tracking-wider text-muted-foreground">
                <tr><th className="px-5 py-3 font-medium">Test</th><th className="px-4 py-3 font-medium">Status</th><th className="px-4 py-3 font-medium">Started</th><th className="px-4 py-3 text-right font-medium">Duration</th><th className="px-4 py-3 text-right font-medium">RPS</th><th className="px-4 py-3 text-right font-medium">Errors</th><th className="w-10" /></tr>
              </thead>
              <tbody>
                {reports.slice().reverse().map((report) => (
                  <tr key={report.run.run_id} className="cursor-pointer border-t border-border transition-colors hover:bg-muted/40" onClick={() => openRun(report.run.run_id)}>
                    <td className="px-5 py-3.5"><div className="font-medium">{runName(report)}</div><div className="mt-0.5 font-mono text-xs text-muted-foreground">{report.run.engine} · {report.run.run_id.slice(0, 12)}</div></td>
                    <td className="px-4 py-3.5"><StatusBadge status={runStatus(report)} /></td>
                    <td className="whitespace-nowrap px-4 py-3.5 text-muted-foreground">{new Date(report.run.started_at).toLocaleString()}</td>
                    <td className="px-4 py-3.5 text-right font-mono">{formatDuration(report.run.duration_s)}</td>
                    <td className="px-4 py-3.5 text-right font-mono">{formatNumber(runRps(report))}</td>
                    <td className={`px-4 py-3.5 text-right font-mono ${runErrorRate(report) >= 0.01 ? "text-red-500" : ""}`}>{formatNumber(runErrorRate(report) * 100, 2)}%</td>
                    <td className="px-3"><ArrowRight className="h-4 w-4 text-muted-foreground" /></td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>
    </div>
  );
}
