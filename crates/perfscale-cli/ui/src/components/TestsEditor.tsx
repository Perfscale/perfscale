import { useEffect, useMemo, useState } from "react";
import { load, dump } from "js-yaml";
import { ArrowDown, ArrowUp, Braces, Check, Code2, Copy, FileCode2, Loader2, Play, Plus, Save, Search, Trash2, Wand2, X } from "lucide-react";
import { deleteTest, listTests, runTest, saveTest, type LocalTest } from "@/lib/tests-api";
import { listConfigurations, type ServerConfiguration } from "@/lib/config-api";
import { BUILTIN_CONFIGURATIONS, buildFlatStages } from "@/lib/configurations";
import { YamlWorkbench } from "@/components/YamlWorkbench";
import MonacoEditor from "@monaco-editor/react";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";

const templates: Record<LocalTest["type"], { name: string; code: string }> = {
  native: { name: "load-test.yaml", code: `steps:\n  - name: health check\n    use: std/http@v1\n    with:\n      method: GET\n      url: http://127.0.0.1:7999/health\n    check:\n      status: 200\n` },
  k6: { name: "load-test.js", code: `import http from "k6/http";\nimport { check, sleep } from "k6";\n\nexport const options = { vus: 1, duration: "30s" };\n\nexport default function () {\n  const response = http.get("http://127.0.0.1:7999/health");\n  check(response, { "status is 200": (r) => r.status === 200 });\n  sleep(1);\n}\n` },
  jmeter: { name: "load-test.jmx", code: `<?xml version="1.0" encoding="UTF-8"?>\n<jmeterTestPlan version="1.2">\n  <hashTree>\n    <TestPlan guiclass="TestPlanGui" testclass="TestPlan" testname="Perfscale Local Test" enabled="true">\n      <elementProp name="TestPlan.user_defined_variables" elementType="Arguments" guiclass="ArgumentsPanel" testclass="Arguments" testname="User Defined Variables" enabled="true"><collectionProp name="Arguments.arguments"/></elementProp>\n    </TestPlan>\n    <hashTree>\n      <ThreadGroup guiclass="ThreadGroupGui" testclass="ThreadGroup" testname="Local Users" enabled="true">\n        <stringProp name="ThreadGroup.num_threads">1</stringProp>\n        <stringProp name="ThreadGroup.duration">30</stringProp>\n        <boolProp name="ThreadGroup.scheduler">true</boolProp>\n        <elementProp name="ThreadGroup.main_controller" elementType="LoopController" guiclass="LoopControlPanel" testclass="LoopController" testname="Loop Controller" enabled="true"><boolProp name="LoopController.continue_forever">false</boolProp><stringProp name="LoopController.loops">1</stringProp></elementProp>\n      </ThreadGroup>\n      <hashTree>\n        <HTTPSamplerProxy guiclass="HttpTestSampleGui" testclass="HTTPSamplerProxy" testname="Health Check" enabled="true">\n          <stringProp name="HTTPSampler.domain">127.0.0.1</stringProp><stringProp name="HTTPSampler.port">7999</stringProp><stringProp name="HTTPSampler.path">/health</stringProp><stringProp name="HTTPSampler.method">GET</stringProp>\n        </HTTPSamplerProxy>\n        <hashTree/>\n      </hashTree>\n    </hashTree>\n  </hashTree>\n</jmeterTestPlan>\n` },
  locust: { name: "locustfile.py", code: `from locust import HttpUser, between, task\n\nclass LocalUser(HttpUser):\n    host = "http://127.0.0.1:7999"\n    wait_time = between(1, 2)\n\n    @task\n    def health(self):\n        with self.client.get("/health", catch_response=True) as response:\n            if response.status_code != 200:\n                response.failure("Unexpected health status")\n` },
};

type Step = { name?: string; use: string; with?: Record<string, unknown>; check?: Record<string, unknown>; outputs?: string };

const TEST_BLOCKS = [
  { id: "http", label: "HTTP request", hint: "std/http@v1", icon: Code2, iconCls: "text-blue-500", text: "  - name: HTTP request\n    use: std/http@v1\n    with:\n      method: GET\n      url: https://example.com/health\n    check:\n      status: 200\n" },
  { id: "ws", label: "WebSocket session", hint: "connect → send → recv → close", icon: Braces, iconCls: "text-cyan-500", text: "  - name: ws connect\n    use: std/ws-connect@v1\n    with:\n      url: wss://echo.example.com\n    outputs: ws\n  - name: ws send\n    use: std/ws-send@v1\n    with: { id: ${{ ws.id }}, send: hello }\n  - name: ws recv\n    use: std/ws-recv@v1\n    with: { id: ${{ ws.id }}, until_contains: hello }\n  - name: ws close\n    use: std/ws-close@v1\n    with: { id: ${{ ws.id }} }\n" },
  { id: "grpc", label: "gRPC unary", hint: "std/grpc-call@v1", icon: Braces, iconCls: "text-violet-500", text: "  - name: grpc connect\n    use: std/grpc-connect@v1\n    with:\n      url: grpcs://api.example.com:443\n      reflection: true\n    outputs: conn\n  - name: unary call\n    use: std/grpc-call@v1\n    with:\n      id: ${{ conn.id }}\n      method: pkg.Service/Method\n      payload: { message: ping }\n" },
  { id: "db", label: "DB query", hint: "connect + query", icon: Braces, iconCls: "text-amber-500", text: "  - name: db connect\n    use: std/db-connect@v1\n    with:\n      driver: postgres\n      dsn: ${{ vars.db_dsn }}\n    outputs: conn\n  - name: query\n    use: std/db-query@v1\n    with:\n      id: ${{ conn.id }}\n      query: SELECT 1\n" },
  { id: "tcp", label: "Raw TCP", hint: "persistent exchange", icon: Code2, iconCls: "text-emerald-500", text: "  - name: tcp connect\n    use: std/tcp-connect@v1\n    with: { target: 127.0.0.1:50052, scope: vu }\n    outputs: conn\n  - name: tcp exchange\n    use: std/tcp-exchange@v1\n    with: { id: ${{ conn.id }}, send: ping, until_contains: ping }\n" },
  { id: "sleep", label: "Sleep", hint: "think time", icon: Code2, iconCls: "text-muted-foreground", text: "  - name: think time\n    use: std/sleep@v1\n    with: { seconds: 1 }\n" },
  { id: "check", label: "Check", hint: "assert previous output", icon: Code2, iconCls: "text-emerald-500", text: "  - name: assert response\n    use: std/check@v1\n    with:\n      status: 200\n" },
  { id: "thresholds", label: "SLO thresholds", hint: "after: std/thresholds@v1", icon: Braces, iconCls: "text-emerald-500", text: "after:\n  - name: slo gate\n    use: std/thresholds@v1\n    with:\n      http_req_duration: [\"p95<500\"]\n      http_req_failed: [\"rate<0.01\"]\n" },
  { id: "variables", label: "Variables", hint: "static test variables", icon: Braces, iconCls: "text-purple-500", text: "variables:\n  api_url: https://api.example.com\n" },
  { id: "shared-variables", label: "Shared variables", hint: "cross-VU mutable state", icon: Braces, iconCls: "text-fuchsia-500", text: "shared_variables:\n  pending_orders: []\n  approved_count: 0\n" },
];

export function TestsEditor() {
  const [tests, setTests] = useState<LocalTest[]>([]);
  const [selectedId, setSelectedId] = useState("");
  const [search, setSearch] = useState("");
  const [newEngine, setNewEngine] = useState<LocalTest["type"]>("native");
  const [tab, setTab] = useState<"code" | "visual">("code");
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState("");
  const [runOpen, setRunOpen] = useState(false);
  const [runLogs, setRunLogs] = useState("");
  const [running, setRunning] = useState(false);
  const [configurations, setConfigurations] = useState<ServerConfiguration[]>([]);
  const [selectedConfigId, setSelectedConfigId] = useState("");
  const selected = tests.find((test) => test.id === selectedId) ?? null;
  const filtered = tests.filter((test) => test.name.toLowerCase().includes(search.toLowerCase()));
  const steps = useMemo(() => {
    if (!selected || selected.type !== "native") return null;
    try {
      const doc = load(selected.code) as { steps?: Step[] };
      return Array.isArray(doc?.steps) ? doc.steps : null;
    } catch { return null; }
  }, [selected?.code, selected?.type]);

  useEffect(() => {
    void listTests().then((items) => {
      setTests(items);
      setSelectedId((current) => current || items[0]?.id || "");
    }).catch((error: Error) => setNotice(error.message));
  }, []);

  function patchSelected(patch: Partial<LocalTest>) {
    if (!selected) return;
    setTests((items) => items.map((test) => test.id === selected.id ? { ...test, ...patch } : test));
    setDirty(true);
  }

  function createTest() {
    const id = `draft-${Date.now()}`;
    const example = templates[newEngine];
    const test: LocalTest = { id, name: example.name, type: newEngine, updated_at: "", code: example.code, config: { vus: 1, duration: "30s", host: "http://127.0.0.1:7999" } };
    setTests((items) => [test, ...items]);
    setSelectedId(id);
    setDirty(true);
  }

  async function persist(): Promise<LocalTest | null> {
    if (!selected) return null;
    setSaving(true);
    setNotice("");
    try {
      const saved = await saveTest({ ...selected, id: selected.id.startsWith("draft-") ? "" : selected.id });
      setTests((items) => items.map((test) => test.id === selected.id ? saved : test));
      setSelectedId(saved.id);
      setDirty(false);
      setNotice("Saved to local storage");
      return saved;
    } catch (error) { setNotice((error as Error).message); }
    finally { setSaving(false); }
    return null;
  }

  async function duplicate() {
    if (!selected) return;
    const copy = { ...selected, id: "", name: selected.name.replace(/(\.[^.]+)?$/, "-copy$1") };
    try {
      const saved = await saveTest(copy);
      setTests((items) => [saved, ...items]);
      setSelectedId(saved.id);
    } catch (error) { setNotice((error as Error).message); }
  }

  function run() {
    if (!selected) return;
    setRunLogs("");
    setRunning(false);
    void listConfigurations().then((custom) => {
      const builtins: ServerConfiguration[] = BUILTIN_CONFIGURATIONS.map((item) => ({
        id: item.id,
        name: item.name,
        config: item.rampUpStages?.length || item.rampDownStages?.length || item.steadyDuration
          ? { stages: buildFlatStages(item.rampUpStages ?? [], item.steadyDuration ?? "", item.vus, item.rampDownStages ?? []) }
          : { vus: item.vus, duration: item.duration, stages: item.stages },
      }));
      const items = [...builtins, ...custom];
      setConfigurations(items);
      setSelectedConfigId((current) => items.some((item) => item.id === current) ? current : items[0]?.id ?? "");
    }).catch((error: Error) => setNotice(error.message));
    setRunOpen(true);
  }

  async function startExecution() {
    if (!selected) return;
    const current = dirty ? await persist() : selected;
    if (!current || current.id.startsWith("draft-")) return;
    setRunning(true);
    setRunLogs("Starting local process…\n");
    try {
      await runTest(current.id, configurations.find((item) => item.id === selectedConfigId)?.config ?? current.config);
      setNotice("Run started — results will appear in Runs");
      const timer = setInterval(async () => {
        const response = await fetch(`api/v1/tests/${current.id}/log`);
        const text = response.ok ? await response.text() : "Waiting for process output…";
        setRunLogs(text);
        if (text.includes("[system] Done") || text.includes("thresholds:")) {
          clearInterval(timer);
          setRunning(false);
        }
      }, 500);
    } catch (error) {
      setRunning(false);
      setRunLogs((error as Error).message);
    }
  }

  async function remove() {
    if (!selected) return;
    try {
      if (!selected.id.startsWith("draft-")) await deleteTest(selected.id);
      setTests((items) => items.filter((test) => test.id !== selected.id));
      setSelectedId("");
    } catch (error) { setNotice((error as Error).message); }
  }

  function updateSteps(next: Step[]) {
    if (!selected) return;
    patchSelected({ code: dump({ ...((load(selected.code) || {}) as object), steps: next }, { lineWidth: -1 }) });
  }

  return (
    <div className="-m-5 flex h-[calc(100vh-7rem)] flex-col md:-m-8">
      <div className="flex items-center justify-between border-b border-border px-5 py-3">
        <div><h1 className="text-xl font-bold">Tests</h1><p className="text-xs text-muted-foreground">Scenarios synchronized with local storage</p></div>
        <div className="flex gap-2">
          <button onClick={run} disabled={!selected} className="inline-flex items-center gap-2 rounded-md border border-border px-3 py-1.5 text-xs hover:bg-muted disabled:opacity-40"><Play className="h-3.5 w-3.5" />Run</button>
          <div className="flex overflow-hidden rounded-md border border-primary bg-primary"><select aria-label="New test engine" value={newEngine} onChange={(event) => setNewEngine(event.target.value as LocalTest["type"])} className="bg-primary px-2 text-xs text-primary-foreground outline-none"><option value="native">Native YAML</option><option value="k6">k6</option><option value="jmeter">JMeter</option><option value="locust">Locust</option></select><button onClick={createTest} className="inline-flex items-center gap-2 border-l border-primary-foreground/20 px-3 py-1.5 text-xs font-medium text-primary-foreground"><Plus className="h-3.5 w-3.5" />New test</button></div>
        </div>
      </div>
      <div className="flex min-h-0 flex-1">
        <aside className="flex w-64 shrink-0 flex-col border-r border-border bg-muted/20">
          <div className="border-b border-border p-3"><div className="relative"><Search className="absolute left-2.5 top-2.5 h-3.5 w-3.5 text-muted-foreground" /><input value={search} onChange={(event) => setSearch(event.target.value)} placeholder="Search tests…" className="h-8 w-full rounded-md border border-border bg-background pl-8 pr-2 text-xs outline-none focus:border-primary" /></div></div>
          <div className="flex-1 overflow-y-auto">
            {filtered.map((test) => <button key={test.id} onClick={() => setSelectedId(test.id)} className={`w-full border-b border-border px-3 py-3 text-left hover:bg-muted/50 ${selectedId === test.id ? "bg-muted" : ""}`}><div className="truncate text-sm font-medium">{test.name}</div><div className="mt-1 flex items-center gap-2"><span className="rounded border border-emerald-500/20 bg-emerald-500/10 px-1.5 py-0.5 text-[10px] text-emerald-500">{test.type}</span><span className="text-[10px] text-muted-foreground">{test.updated_at ? new Date(Number(test.updated_at)).toLocaleDateString() : "Draft"}</span></div></button>)}
            {filtered.length === 0 && <p className="p-6 text-center text-xs text-muted-foreground">No tests found</p>}
          </div>
        </aside>
        {selected ? <section className="flex min-w-0 flex-1 flex-col">
          <div className="flex items-center justify-between border-b border-border px-4 py-2.5">
            <div className="flex min-w-0 items-center gap-2"><FileCode2 className="h-4 w-4 text-muted-foreground" /><input aria-label="Test file name" value={selected.name} onChange={(event) => patchSelected({ name: event.target.value })} className="min-w-0 bg-transparent text-sm font-semibold outline-none" /><span className="rounded border border-emerald-500/20 bg-emerald-500/10 px-2 py-0.5 text-[10px] text-emerald-500">{selected.type}</span></div>
            <div className="flex items-center gap-1">
              {notice && <span className="mr-2 flex items-center gap-1 text-xs text-muted-foreground"><Check className="h-3 w-3" />{notice}</span>}
              <button onClick={duplicate} title="Duplicate" className="rounded p-2 text-muted-foreground hover:bg-muted hover:text-foreground"><Copy className="h-4 w-4" /></button>
              <button onClick={remove} title="Delete" className="rounded p-2 text-muted-foreground hover:bg-muted hover:text-red-500"><Trash2 className="h-4 w-4" /></button>
              <button onClick={persist} disabled={saving || !dirty} className="ml-1 inline-flex items-center gap-1.5 rounded-md bg-primary px-3 py-1.5 text-xs text-primary-foreground disabled:opacity-40">{saving ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Save className="h-3.5 w-3.5" />}Save</button>
            </div>
          </div>
          <div className="flex items-center gap-1 border-b border-border px-3 py-1.5">
            <button onClick={() => setTab("code")} className={`flex items-center gap-1.5 rounded px-3 py-1.5 text-xs ${tab === "code" ? "bg-muted font-medium" : "text-muted-foreground"}`}><Code2 className="h-3.5 w-3.5" />Code</button>
            <button onClick={() => setTab("visual")} className={`flex items-center gap-1.5 rounded px-3 py-1.5 text-xs ${tab === "visual" ? "bg-muted font-medium" : "text-muted-foreground"}`}><Wand2 className="h-3.5 w-3.5" />Visual</button>
            <span className="ml-auto text-[10px] text-muted-foreground">{dirty ? "Unsaved changes" : "Synchronized"}</span>
          </div>
          {tab === "code" ? <div className="relative isolate min-h-0 min-w-0 flex-1 overflow-hidden bg-[#1e1e1e]">{selected.type === "native" ? <YamlWorkbench value={selected.code} onChange={(code) => patchSelected({ code })} theme="vs-dark" height="100%" blocks={TEST_BLOCKS} /> : <MonacoEditor height="100%" path={selected.id || selected.name} language={{ k6: "javascript", jmeter: "xml", locust: "python" }[selected.type]} value={selected.code} theme="vs-dark" onChange={(code) => patchSelected({ code: code ?? "" })} options={{ minimap: { enabled: false }, fontSize: 13, automaticLayout: true, wordWrap: "on", scrollBeyondLastLine: false }} />}</div> : <VisualSteps steps={steps} onChange={updateSteps} />}
        </section> : <div className="flex flex-1 flex-col items-center justify-center gap-3 text-muted-foreground"><Braces className="h-10 w-10 opacity-30" /><p className="text-sm">Create a test to start editing</p></div>}
        <TestEnvPanel engine={selected?.type ?? "native"} />
      </div>
      <Dialog open={runOpen} onOpenChange={setRunOpen}>
        <DialogContent className="max-w-2xl">
          <DialogHeader><DialogTitle>Start Load Test</DialogTitle><DialogDescription>Choose a test and configuration. The test runs on this machine.</DialogDescription></DialogHeader>
          <div className="space-y-5 py-1">
            <div className="space-y-2"><p className="text-sm font-medium">Test</p><div className="flex items-center gap-2 rounded-md border border-border px-3 py-2 text-sm"><span className="rounded border border-blue-500/20 bg-blue-500/10 px-1.5 py-0.5 text-[10px] text-blue-500">{selected?.type}</span>{selected?.name}</div></div>
            <div className="space-y-2"><p className="text-sm font-medium">Configuration</p><div className="grid grid-cols-3 gap-2">{configurations.map((item) => <button key={item.id} onClick={() => setSelectedConfigId(item.id)} className={`rounded-md border px-3 py-2 text-left text-xs transition-colors ${selectedConfigId === item.id ? "border-primary bg-primary/5 text-primary" : "border-border hover:border-muted-foreground/40"}`}><div className="font-semibold">{item.name}</div><div className="mt-0.5 text-muted-foreground">{configSummary(item.config)}</div></button>)}</div></div>
            <div className="flex items-center gap-2 text-xs text-muted-foreground"><span className="h-1.5 w-1.5 rounded-full bg-emerald-500" />Local executor · localhost</div>
          </div>
          {(running || runLogs) && <pre className="h-64 overflow-auto rounded-md bg-zinc-950 p-4 font-mono text-xs text-zinc-300">{runLogs || "Waiting for output…"}</pre>}
          <DialogFooter><Button variant="outline" onClick={() => setRunOpen(false)}>Close</Button><Button onClick={startExecution} disabled={running || !selected}><Play className="h-4 w-4" />{running ? "Running…" : "Start Test"}</Button></DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}

function configSummary(config: Record<string, unknown>): string {
  const stages = Array.isArray(config.stages) ? config.stages.length : 0;
  if (stages) return `${stages} stage${stages === 1 ? "" : "s"}`;
  const arrival = config.arrival as { max_vus?: number } | undefined;
  if (arrival) return `Arrival rate · max ${arrival.max_vus ?? "auto"} VUs`;
  return `${Number(config.vus ?? 1)} VUs · ${String(config.duration ?? "30s")}`;
}

function TestEnvPanel({ engine }: { engine: LocalTest["type"] }) {
  const [vars, setVars] = useState<Array<{ key: string; value: string; visibility?: string }>>([]);
  const [copied, setCopied] = useState("");
  useEffect(() => {
    void fetch("api/v1/settings").then((response) => response.json()).then((settings) => {
      setVars(Object.entries(settings.env ?? {}).map(([key, value]) => {
        const entry = value as { value?: string; visibility?: string } | string;
        return typeof entry === "string" ? { key, value: entry } : { key, value: entry.value ?? "", visibility: entry.visibility };
      }));
    });
  }, []);
  return <aside className="flex w-60 shrink-0 flex-col border-l border-border bg-muted/10">
    <div className="border-b border-border px-3 py-2.5"><p className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">Environment</p><p className="mt-1 text-[10px] text-muted-foreground">Click a variable to copy its reference</p></div>
    <div className="flex-1 overflow-y-auto">{vars.length === 0 ? <p className="p-4 text-xs text-muted-foreground">No variables. Add them in Configurations.</p> : vars.map((entry) => {
      const reference = engine === "k6" ? `__ENV.${entry.key}` : `\${{ env.${entry.key} }}`;
      return <button key={entry.key} onClick={() => { void navigator.clipboard.writeText(reference); setCopied(entry.key); setTimeout(() => setCopied(""), 1200); }} className="w-full border-b border-border px-3 py-2.5 text-left hover:bg-muted/40"><div className="flex items-center justify-between gap-2"><code className="truncate text-xs font-semibold">{entry.key}</code>{copied === entry.key ? <Check className="h-3 w-3 text-emerald-500" /> : <Copy className="h-3 w-3 text-muted-foreground" />}</div><p className="mt-1 truncate font-mono text-[10px] text-muted-foreground">{entry.visibility === "hidden" ? "••••••••" : entry.visibility === "masked" ? `••••${entry.value.slice(-4)}` : entry.value}</p></button>;
    })}</div>
    <a href="#/configurations" className="border-t border-border px-3 py-2 text-center text-[11px] text-primary hover:underline">Manage variables</a>
  </aside>;
}

function VisualSteps({ steps, onChange }: { steps: Step[] | null; onChange: (steps: Step[]) => void }) {
  if (!steps) return <div className="flex flex-1 items-center justify-center p-8 text-sm text-muted-foreground">Fix the YAML in Code to use the visual editor.</div>;
  return <div className="flex-1 overflow-y-auto p-5">
    <div className="mx-auto max-w-3xl space-y-3">
      {steps.map((step, index) => <div key={index} className="rounded-lg border border-border bg-card p-4">
        <div className="flex items-center gap-2"><span className="font-mono text-xs text-muted-foreground">#{index + 1}</span><input value={step.name ?? ""} onChange={(event) => onChange(steps.map((item, i) => i === index ? { ...item, name: event.target.value } : item))} className="min-w-0 flex-1 bg-transparent text-sm font-medium outline-none" /><code className="rounded bg-muted px-2 py-1 text-[10px]">{step.use}</code></div>
        {"url" in (step.with ?? {}) && <input value={String(step.with?.url ?? "")} onChange={(event) => onChange(steps.map((item, i) => i === index ? { ...item, with: { ...item.with, url: event.target.value } } : item))} className="mt-3 w-full rounded border border-border bg-background px-2 py-1.5 font-mono text-xs" />}
        <div className="mt-3 flex justify-end gap-1">
          <button disabled={index === 0} onClick={() => { const next = [...steps]; [next[index - 1], next[index]] = [next[index], next[index - 1]]; onChange(next); }} className="rounded p-1.5 text-muted-foreground hover:bg-muted disabled:opacity-30"><ArrowUp className="h-3.5 w-3.5" /></button>
          <button disabled={index === steps.length - 1} onClick={() => { const next = [...steps]; [next[index], next[index + 1]] = [next[index + 1], next[index]]; onChange(next); }} className="rounded p-1.5 text-muted-foreground hover:bg-muted disabled:opacity-30"><ArrowDown className="h-3.5 w-3.5" /></button>
          <button onClick={() => { const next = [...steps]; next.splice(index + 1, 0, structuredClone(step)); onChange(next); }} className="rounded p-1.5 text-muted-foreground hover:bg-muted"><Copy className="h-3.5 w-3.5" /></button>
          <button onClick={() => onChange(steps.filter((_, i) => i !== index))} className="rounded p-1.5 text-muted-foreground hover:bg-muted hover:text-red-500"><X className="h-3.5 w-3.5" /></button>
        </div>
      </div>)}
      <button onClick={() => onChange([...steps, { name: "HTTP request", use: "std/http@v1", with: { method: "GET", url: "http://127.0.0.1:7999/health" }, check: { status: 200 } }])} className="flex w-full items-center justify-center gap-2 rounded-lg border border-dashed border-border py-3 text-xs text-muted-foreground hover:bg-muted"><Plus className="h-3.5 w-3.5" />Add step</button>
    </div>
  </div>;
}
