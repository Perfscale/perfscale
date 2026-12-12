import { useEffect, useState } from "react";
import { Toaster } from "sonner";
import { Activity, BarChart3, BookOpen, FileText, LayoutGrid, Play, Radio, Server, Settings, SettingsIcon, WifiOff } from "lucide-react";
import { MagicMetrics } from "@/components/MagicMetrics";
import { Docs } from "@/components/Docs";
import { RunDetail } from "@/components/RunDetail";
import { RunsLogs } from "@/components/RunsLogs";
import { TestsEditor } from "@/components/TestsEditor";
import { Machines, Settings as SettingsPage } from "@/components/LocalPages";
import { ConfigurationsPage } from "@/components/ConfigurationsPage";
import { useServeState } from "@/hooks/useServeState";

type Route = { view: "machines" | "configurations" | "tests" | "runs" | "run" | "live" | "settings" | "docs"; id?: string; slug?: string | null };

function parseRoute(hash: string): Route {
  if (hash === "#/machines" || hash === "#/" || hash === "") return { view: "machines" };
  if (hash === "#/configurations") return { view: "configurations" };
  if (hash === "#/tests") return { view: "tests" };
  const run = /^#\/runs\/(.+)$/.exec(hash);
  if (run) return { view: "run", id: decodeURIComponent(run[1]) };
  if (hash === "#/runs" || hash === "#/logs") return { view: "runs" };
  if (hash === "#/live") return { view: "live" };
  if (hash === "#/settings") return { view: "settings" };
  const docs = /^#\/docs(?:\/(.+))?$/.exec(hash);
  if (docs) return { view: "docs", slug: docs[1] ?? null };
  return { view: "machines" };
}

const navigation = [
  { view: "machines", label: "Machines", href: "#/machines", icon: Server },
  { view: "configurations", label: "Configurations", href: "#/configurations", icon: SettingsIcon },
  { view: "tests", label: "Tests", href: "#/tests", icon: Play },
  { view: "runs", label: "Runs & Logs", href: "#/runs", icon: FileText },
  { view: "live", label: "Metrics", href: "#/live", icon: BarChart3 },
  { view: "settings", label: "Settings", href: "#/settings", icon: Settings },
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
  const openRun = (id: string) => { window.location.hash = `/runs/${encodeURIComponent(id)}`; };
  return (
    <div className="min-h-screen bg-background">
      <Toaster richColors position="top-right" />
      <header className="sticky top-0 z-50 border-b border-border bg-background/95 backdrop-blur">
        <div className="flex h-14 items-center justify-between px-6">
          <div className="flex items-center gap-2"><a href="#/machines" className="flex items-center gap-2"><div className="flex h-7 w-7 items-center justify-center rounded-md bg-primary text-primary-foreground"><Activity className="h-4 w-4" /></div><span className="text-lg font-semibold">perfscale</span></a><span className="rounded bg-muted px-2 py-0.5 text-xs font-medium text-muted-foreground">Local workspace</span></div>
          <div className={`flex items-center gap-2 text-xs ${data.connected ? "text-emerald-500" : "text-red-500"}`}>{data.connected ? <span className="h-2 w-2 rounded-full bg-emerald-500" /> : <WifiOff className="h-3.5 w-3.5" />}{data.connected ? "Connected" : "Disconnected"}</div>
        </div>
        <nav className="flex items-center gap-1 overflow-x-auto border-t border-border px-6">
          {navigation.map((item) => {
            const active = route.view === item.view || (route.view === "run" && item.view === "runs");
            return <a key={item.view} href={item.href} className={`flex items-center gap-2 whitespace-nowrap border-b-2 px-3 py-3 text-sm font-medium transition-colors ${active ? "border-primary text-foreground" : "border-transparent text-muted-foreground hover:text-foreground"}`}><item.icon className="h-4 w-4" />{item.label}</a>;
          })}
          <a href="#/docs" className={`ml-auto flex items-center gap-2 whitespace-nowrap border-b-2 px-3 py-3 text-sm font-medium ${route.view === "docs" ? "border-primary text-foreground" : "border-transparent text-muted-foreground hover:text-foreground"}`}><LayoutGrid className="h-4 w-4" />Resource Hub</a>
        </nav>
      </header>
      <main className="mx-auto max-w-[1700px] p-5 md:p-8">
        {route.view === "machines" && <Machines />}
        {route.view === "configurations" && <ConfigurationsPage />}
        {route.view === "tests" && <TestsEditor />}
        {route.view === "runs" && <RunsLogs reports={data.reports} openRun={openRun} />}
        {route.view === "run" && (selectedReport ? <RunDetail report={selectedReport} back={() => { window.location.hash = "/runs"; }} /> : <div className="py-20 text-center text-muted-foreground">Run not found in local history.</div>)}
        {route.view === "live" && <MagicMetrics reports={data.reports} />}
        {route.view === "settings" && <SettingsPage />}
        {route.view === "docs" && <Docs slug={route.slug} />}
      </main>
      <footer className="flex items-center justify-center gap-2 border-t border-border py-4 text-xs text-muted-foreground"><Radio className="h-3 w-3" />Local execution · local storage · no account required</footer>
    </div>
  );
}
