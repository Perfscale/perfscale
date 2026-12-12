import { Activity, AlertTriangle, ArrowLeft, CheckCircle2, Clock3, Timer, XCircle, Zap } from "lucide-react";
import type { RunReport } from "@/lib/reports";
import { formatDuration, formatNumber, latency, runErrorRate, runName, runRequests, runRps, runStatus } from "@/lib/reports";
import { StatCard, StatusBadge } from "@/components/Runs";

export function RunDetail({ report, back }: { report: RunReport; back: () => void }) {
  const failed = runStatus(report) === "failed";
  const errors = runErrorRate(report);
  return (
    <div className="space-y-6">
      <button onClick={back} className="inline-flex items-center gap-1.5 text-sm text-muted-foreground transition-colors hover:text-foreground"><ArrowLeft className="h-4 w-4" /> Run history</button>
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div>
          <div className="flex flex-wrap items-center gap-3"><h1 className="text-2xl font-bold">{runName(report)}</h1><StatusBadge status={runStatus(report)} /></div>
          <p className="mt-2 font-mono text-xs text-muted-foreground">{report.run.run_id}</p>
        </div>
        {failed ? <XCircle className="h-8 w-8 text-red-500" /> : <CheckCircle2 className="h-8 w-8 text-emerald-500" />}
      </div>
      <div className="flex flex-wrap gap-x-6 gap-y-2 text-sm text-muted-foreground">
        <span>Started <span className="text-foreground">{new Date(report.run.started_at).toLocaleString()}</span></span>
        <span>Engine <code className="rounded bg-muted px-1.5 py-0.5 text-xs text-foreground">{report.run.engine}</code></span>
        <span>Version <span className="font-mono text-xs text-foreground">{report.run.perfscale_version}</span></span>
        {report.run.vus !== undefined && <span>VUs <span className="font-mono text-foreground">{report.run.vus}</span></span>}
      </div>
      <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
        <StatCard label="Duration" value={formatDuration(report.run.duration_s)} icon={Clock3} />
        <StatCard label="Requests" value={formatNumber(runRequests(report), 0)} icon={Activity} />
        <StatCard label="Average RPS" value={`${formatNumber(runRps(report))}/s`} icon={Zap} />
        <StatCard label="Error rate" value={`${formatNumber(errors * 100, 2)}%`} icon={AlertTriangle} danger={errors >= 0.01} />
      </div>
      {report.resources && <div className="grid gap-4 sm:grid-cols-3"><StatCard label="Machine" value={report.resources.machine} sub={report.resources.runner_pid ? `Runner PID ${report.resources.runner_pid}` : "Local executor"} icon={Activity} /><StatCard label="Peak runner CPU" value={`${formatNumber(report.resources.max_cpu_percent, 1)}%`} icon={Zap} /><StatCard label="Peak runner RAM" value={`${formatNumber(report.resources.max_memory_bytes / 1048576, 1)} MiB`} icon={Activity} /></div>}
      <div className="grid gap-4 sm:grid-cols-3">
        {(["p50", "p95", "p99"] as const).map((q) => <StatCard key={q} label={`${q.toUpperCase()} latency`} value={latency(report, q) === undefined ? "—" : `${formatNumber(latency(report, q), 2)} ms`} icon={Timer} />)}
      </div>
      {!!report.verdicts?.length && (
        <section className="rounded-xl border border-border bg-card p-5">
          <h2 className="mb-4 font-semibold">Thresholds</h2>
          <div className="space-y-2">
            {report.verdicts.map((verdict, index) => (
              <div key={index} className="flex flex-wrap items-center justify-between gap-3 rounded-lg bg-muted/40 px-3 py-2.5 text-sm">
                <div className="flex items-center gap-3">{verdict.pass ? <CheckCircle2 className="h-4 w-4 text-emerald-500" /> : <XCircle className="h-4 w-4 text-red-500" />}<code>{verdict.threshold}</code><code className="text-muted-foreground">{verdict.expression}</code></div>
                <span className={`font-mono text-xs ${verdict.pass ? "text-emerald-500" : "text-red-500"}`}>{formatNumber(verdict.observed, 3)}</span>
              </div>
            ))}
          </div>
        </section>
      )}
      {!!report.steps?.length && (
        <section className="overflow-hidden rounded-xl border border-border bg-card">
          <h2 className="px-5 py-4 font-semibold">Steps</h2>
          <div className="overflow-x-auto"><table className="w-full text-sm">
            <thead className="bg-muted/40 text-left text-xs uppercase tracking-wider text-muted-foreground"><tr><th className="px-5 py-3 font-medium">Step</th><th className="px-4 py-3 text-right font-medium">Count</th><th className="px-4 py-3 text-right font-medium">Failed</th><th className="px-4 py-3 text-right font-medium">Rate</th><th className="px-4 py-3 text-right font-medium">p95</th></tr></thead>
            <tbody>{report.steps.map((step, index) => <tr key={index} className="border-t border-border"><td className="px-5 py-3"><div>{step.name}</div><code className="text-xs text-muted-foreground">{step.action}</code></td><td className="px-4 py-3 text-right font-mono">{formatNumber(step.count, 0)}</td><td className={`px-4 py-3 text-right font-mono ${step.failed ? "text-red-500" : ""}`}>{formatNumber(step.failed, 0)}</td><td className="px-4 py-3 text-right font-mono">{formatNumber(step.rate)}/s</td><td className="px-4 py-3 text-right font-mono">{formatNumber(step.duration.p95 * 1000, 2)} ms</td></tr>)}</tbody>
          </table></div>
        </section>
      )}
      {!!report.metrics?.length && (
        <section className="overflow-hidden rounded-xl border border-border bg-card">
          <h2 className="px-5 py-4 font-semibold">Metrics</h2>
          <div className="max-h-[32rem] overflow-auto"><table className="w-full text-sm">
            <thead className="sticky top-0 bg-card text-left text-xs uppercase tracking-wider text-muted-foreground"><tr><th className="px-5 py-3 font-medium">Metric</th><th className="px-4 py-3 font-medium">Family</th><th className="px-4 py-3 font-medium">Kind</th><th className="px-4 py-3 text-right font-medium">Value</th></tr></thead>
            <tbody>{report.metrics.filter((metric) => metric.recorded).map((metric) => <tr key={metric.name} className="border-t border-border"><td className="px-5 py-3 font-mono text-xs">{metric.name}</td><td className="px-4 py-3 text-muted-foreground">{metric.family}</td><td className="px-4 py-3 text-muted-foreground">{metric.kind}</td><td className="px-4 py-3 text-right font-mono">{formatNumber(metric.series?.[0]?.value ?? metric.series?.[0]?.count ?? metric.series?.[0]?.quantiles?.avg, 3)}</td></tr>)}</tbody>
          </table></div>
        </section>
      )}
    </div>
  );
}
