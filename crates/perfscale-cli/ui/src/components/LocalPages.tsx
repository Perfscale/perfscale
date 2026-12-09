import { useEffect, useState } from "react";
import { Check, Copy, HardDrive, Plus, Save, Server, Settings2, Trash2 } from "lucide-react";
import { getLocalInfo, getSettings, saveSettings, type LocalInfo, type LocalSettings } from "@/lib/local-api";

export function Machines() {
  const [machine, setMachine] = useState<LocalInfo | null>(null);
  useEffect(() => { void getLocalInfo().then(setMachine); }, []);
  return <div className="space-y-6">
    <div><h1 className="text-3xl font-bold">Machines</h1><p className="mt-1 text-muted-foreground">The local device running your tests.</p></div>
    <div className="overflow-hidden rounded-xl border border-border bg-card">
      <div className="flex items-center justify-between border-b border-border px-5 py-4"><div className="flex items-center gap-3"><div className="rounded-lg bg-muted p-2"><Server className="h-5 w-5" /></div><div><h2 className="font-semibold">{machine?.name ?? "localhost"}</h2><p className="text-xs text-muted-foreground">Built-in local executor</p></div></div><span className="inline-flex items-center gap-2 rounded-full bg-emerald-500/10 px-3 py-1 text-xs text-emerald-500"><span className="h-2 w-2 rounded-full bg-emerald-500" />Online</span></div>
      <dl className="grid gap-4 p-5 text-sm sm:grid-cols-2 lg:grid-cols-4">
        <div><dt className="text-xs text-muted-foreground">Operating system</dt><dd className="mt-1 font-mono">{machine?.os} / {machine?.arch}</dd></div>
        <div><dt className="text-xs text-muted-foreground">Perfscale</dt><dd className="mt-1 font-mono">v{machine?.version}</dd></div>
        <div><dt className="text-xs text-muted-foreground">Execution</dt><dd className="mt-1">Native YAML, k6, JMeter, Locust</dd></div>
        <div><dt className="text-xs text-muted-foreground">Storage</dt><dd className="mt-1 break-all font-mono text-xs">{machine?.data_dir}</dd></div>
      </dl>
    </div>
    <div className="rounded-xl border border-dashed border-border p-5 text-sm text-muted-foreground">This OSS workspace uses your current machine. Distributed agents and fleet management belong to Controlplane.</div>
  </div>;
}

export function Configurations() {
  const [settings, setSettings] = useState<LocalSettings | null>(null);
  const [saved, setSaved] = useState(false);
  useEffect(() => { void getSettings().then(setSettings); }, []);
  if (!settings) return null;
  const entries = Object.entries(settings.env);
  return <div className="space-y-6">
    <div className="flex items-center justify-between"><div><h1 className="text-3xl font-bold">Configurations</h1><p className="mt-1 text-muted-foreground">Local defaults and environment variables for your scenarios.</p></div><button onClick={() => { void saveSettings(settings).then(() => { setSaved(true); setTimeout(() => setSaved(false), 1500); }); }} className="inline-flex items-center gap-2 rounded-md bg-primary px-3 py-2 text-xs text-primary-foreground">{saved ? <Check className="h-4 w-4" /> : <Save className="h-4 w-4" />}Save</button></div>
    <section className="rounded-xl border border-border bg-card p-5"><h2 className="font-semibold">Default load profile</h2><div className="mt-4 flex flex-wrap gap-5 text-sm"><label className="flex items-center gap-2"><span className="text-muted-foreground">Virtual users</span><input type="number" min={1} value={settings.defaults.vus} onChange={(event) => setSettings({ ...settings, defaults: { ...settings.defaults, vus: Number(event.target.value) } })} className="w-28 rounded-md border border-border bg-background px-3 py-2 font-mono" /></label><label className="flex items-center gap-2"><span className="text-muted-foreground">Duration</span><input value={settings.defaults.duration} onChange={(event) => setSettings({ ...settings, defaults: { ...settings.defaults, duration: event.target.value } })} className="w-28 rounded-md border border-border bg-background px-3 py-2 font-mono" /></label></div></section>
    <section className="overflow-hidden rounded-xl border border-border bg-card"><div className="flex items-center justify-between border-b border-border px-5 py-4"><div><h2 className="font-semibold">Environment variables</h2><p className="mt-1 text-xs text-muted-foreground">Stored only in local settings.json</p></div><button onClick={() => { const key = prompt("Variable name"); if (key) setSettings({ ...settings, env: { ...settings.env, [key]: "" } }); }} className="inline-flex items-center gap-1.5 text-xs text-primary"><Plus className="h-4 w-4" />Add variable</button></div>
      {entries.length === 0 ? <p className="p-8 text-center text-sm text-muted-foreground">No variables configured</p> : entries.map(([key, value]) => <div key={key} className="flex items-center gap-3 border-b border-border px-5 py-3 last:border-0"><code className="w-56 shrink-0 text-xs">{key}</code><input type={key.toLowerCase().includes("key") || key.toLowerCase().includes("secret") ? "password" : "text"} value={value} onChange={(event) => setSettings({ ...settings, env: { ...settings.env, [key]: event.target.value } })} className="min-w-0 flex-1 rounded-md border border-border bg-background px-3 py-1.5 font-mono text-xs" /><button onClick={() => { const env = { ...settings.env }; delete env[key]; setSettings({ ...settings, env }); }} className="rounded p-1.5 text-muted-foreground hover:text-red-500"><Trash2 className="h-4 w-4" /></button></div>)}
    </section>
  </div>;
}

export function Settings() {
  const [settings, setSettings] = useState<LocalSettings | null>(null);
  const [saved, setSaved] = useState(false);
  useEffect(() => { void getSettings().then(setSettings); }, []);
  if (!settings) return null;
  return <div className="max-w-4xl space-y-6"><div><h1 className="text-3xl font-bold">Settings</h1><p className="mt-1 text-muted-foreground">Preferences for this local workspace.</p></div>
    <section className="rounded-xl border border-border bg-card p-5"><div className="flex items-center gap-3"><Settings2 className="h-5 w-5 text-muted-foreground" /><div><h2 className="font-semibold">Appearance</h2><p className="text-xs text-muted-foreground">Choose the dashboard color theme.</p></div></div><div className="mt-4 flex gap-2">{(["system", "light", "dark"] as const).map((theme) => <button key={theme} onClick={() => { setSettings({ ...settings, theme }); document.documentElement.classList.toggle("dark", theme === "dark" || (theme === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches)); }} className={`rounded-md border px-4 py-2 text-sm capitalize ${settings.theme === theme ? "border-primary bg-primary/10 text-primary" : "border-border"}`}>{theme}</button>)}</div></section>
    <section className="rounded-xl border border-border bg-card p-5"><div className="flex items-center justify-between"><div><h2 className="font-semibold">Perfscale MCP</h2><p className="mt-1 text-xs text-muted-foreground">Connect this OSS installation to an AI-capable editor.</p></div><button onClick={() => { void navigator.clipboard.writeText(JSON.stringify({ mcpServers: { perfscale: { command: "perfscale", args: ["mcp"] } } }, null, 2)); setSaved(true); setTimeout(() => setSaved(false), 1500); }} className="inline-flex items-center gap-2 rounded-md border border-border px-3 py-1.5 text-xs">{saved ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}Copy config</button></div><pre className="mt-4 overflow-x-auto rounded-lg bg-zinc-950 p-4 font-mono text-xs text-zinc-300">{JSON.stringify({ mcpServers: { perfscale: { command: "perfscale", args: ["mcp"] } } }, null, 2)}</pre><p className="mt-3 text-xs text-muted-foreground">Add this server to Kimi Code, Claude Code, Cursor, or another MCP-compatible editor. The CLI must be available on PATH.</p></section>
    <section className="rounded-xl border border-border bg-card p-5"><div className="flex items-center gap-3"><HardDrive className="h-5 w-5 text-muted-foreground" /><div><h2 className="font-semibold">Local data</h2><p className="text-xs text-muted-foreground">Reports, test definitions, logs and settings never leave this machine unless you explicitly report them elsewhere.</p></div></div><button onClick={() => { void saveSettings(settings).then(() => { setSaved(true); setTimeout(() => setSaved(false), 1500); }); }} className="mt-5 inline-flex items-center gap-2 rounded-md bg-primary px-4 py-2 text-xs text-primary-foreground">{saved ? <Check className="h-4 w-4" /> : <Save className="h-4 w-4" />}Save settings</button></section>
  </div>;
}
