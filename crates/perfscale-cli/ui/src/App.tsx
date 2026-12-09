import { useEffect, useState } from "react";
import { Activity, BookOpen, FlaskConical, Gauge, History, Radio, WifiOff } from "lucide-react";
import { Dashboard } from "@/components/Dashboard";
import { Docs } from "@/components/Docs";
import { Runs } from "@/components/Runs";
import { RunDetail } from "@/components/RunDetail";
import { TestsEditor } from "@/components/TestsEditor";
import { useServeState } from "@/hooks/useServeState";

type Route = { view: "overview" | "run" | "live" | "tests" | "docs"; id?: string; slug?: string | null };

function parseRoute(hash: string): Route {
  const run = /^#\/runs\/(.+)$/.exec(hash);
  if (run) return { view: "run", id: decodeURIComponent(run[1]) };
  if (hash === "#/live") return { view: "live" };
  if (hash === "#/tests") return { view: "tests" };
  const docs = /^#\/docs(?:\/(.+))?$/.exec(hash);
  if (docs) return { view: "docs", slug: docs[1] ?? null };
  return { view: "overview" };
}

const navigation = [
  { view: "overview", label: "Overview", href: "#/runs", icon: Gauge },
  { view: "tests", label: "Tests", href: "#/tests", icon: FlaskConical },
  { view: "live", label: "Live metrics", href: "#/live", icon: Radio },
  { view: "docs", label: "Documentation", href: "#/docs", icon: BookOpen },
] as const;

export function App() {
  const [route, setRoute] = useState<Route>(() => parseRoute(window.location.hash));
  const data = useServeState();
  useEffect(() => {
    const onHash = () => setRoute(parseRoute(window.location.hash));
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);
  const selectedReport = route.view === "run" ? data.reports.find((report) => report.run.run_id === route.id) : undefined;
  return (
    <div className="min-h-screen bg-background lg:grid lg:grid-cols-[240px_1fr]">
      <aside className="border-b border-border bg-card lg:fixed lg:inset-y-0 lg:left-0 lg:flex lg:w-60 lg:flex-col lg:border-b-0 lg:border-r">
        <div className="flex h-16 items-center gap-3 border-b border-border px-5">
          <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-primary text-primary-foreground"><Activity className="h-5 w-5" /></div>
          <div><div className="font-bold tracking-tight">perfscale</div><div className="text-[11px] text-muted-foreground">LOCAL WORKSPACE</div></div>
        </div>
        <nav className="flex gap-1 overflow-x-auto p-3 lg:flex-col">
          {navigation.map((item) => {
            const active = route.view === item.view || (route.view === "run" && item.view === "overview");
            return <a key={item.view} href={item.href} className={`flex items-center gap-3 whitespace-nowrap rounded-lg px-3 py-2.5 text-sm transition-colors ${active ? "bg-primary/10 font-medium text-primary" : "text-muted-foreground hover:bg-muted hover:text-foreground"}`}><item.icon className="h-4 w-4" />{item.label}</a>;
          })}
        </nav>
        <div className="mt-auto hidden p-4 lg:block">
          <div className="rounded-lg border border-border bg-muted/30 p-3">
            <div className="flex items-center gap-2 text-xs font-medium"><History className="h-3.5 w-3.5" /> Local storage</div>
            <p className="mt-1.5 text-[11px] leading-relaxed text-muted-foreground">Your runs stay on this machine. No cloud account required.</p>
          </div>
        </div>
      </aside>
      <main className="min-w-0 lg:col-start-2">
        <header className="flex h-16 items-center justify-between border-b border-border bg-background/95 px-5 backdrop-blur md:px-8">
          <div className="text-sm text-muted-foreground">{route.view === "run" ? "Run details" : route.view === "live" ? "Real-time telemetry" : route.view === "docs" ? "Offline documentation" : "Workspace"}</div>
          <div className={`flex items-center gap-2 text-xs ${data.connected ? "text-emerald-500" : "text-red-500"}`}>
            {data.connected ? <span className="h-2 w-2 rounded-full bg-emerald-500" /> : <WifiOff className="h-3.5 w-3.5" />}
            {data.connected ? "Local server connected" : "Disconnected"}
          </div>
        </header>
        <div className="mx-auto max-w-[1600px] p-5 md:p-8">
          {route.view === "overview" && <Runs reports={data.reports} openRun={(id) => { window.location.hash = `/runs/${encodeURIComponent(id)}`; }} />}
          {route.view === "run" && (selectedReport ? <RunDetail report={selectedReport} back={() => { window.location.hash = "/runs"; }} /> : <div className="py-20 text-center text-muted-foreground">Run not found in local history.</div>)}
          {route.view === "live" && <Dashboard data={data} />}
          {route.view === "tests" && <TestsEditor />}
          {route.view === "docs" && <Docs slug={route.slug} />}
        </div>
      </main>
    </div>
  );
}
