"use client";

import { useState, useEffect, useMemo } from "react";
import { useTheme } from "@/lib/use-theme";
import { toast } from "sonner";
import * as yaml from "js-yaml";
import {
  AreaChart,
  Area,
  XAxis,
  YAxis,
  CartesianGrid,
  Tooltip,
  ResponsiveContainer,
  ReferenceArea,
} from "recharts";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Badge } from "@/components/ui/badge";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Tabs, TabsList, TabsTrigger, TabsContent } from "@/components/ui/tabs";
import {
  Users,
  Zap,
  Flame,
  Activity,
  Moon,
  Plus,
  Lock,
  Pencil,
  Trash2,
  X,
  TrendingUp,
  TrendingDown,
  Minus,
  Copy,
  AlertTriangle,
} from "lucide-react";
import {
  BUILTIN_CONFIGURATIONS,
  clearCustomConfigurations,
  loadCustomConfigurations,
  buildFlatStages,
  type Configuration,
  type Stage,
} from "@/lib/configurations";
import {
  createConfiguration,
  deleteConfiguration,
  listConfigurations,
  updateConfiguration,
  type ServerConfiguration,
} from "@/lib/config-api";
import { YamlWorkbench } from "./YamlWorkbench";
import { ImportBadge, ImportPreview } from "./ImportPreview";

// ---------------------------------------------------------------------------
// Server mapping — configurations live in the workspace (BFF), not in
// localStorage. The whole UI-side Configuration object is stored in the
// server row's `config` JSON; the BFF strips UI metadata when a run
// resolves it.
// ---------------------------------------------------------------------------

function rowToUi(row: ServerConfiguration): Configuration {
  const cfg = row.config as Partial<Configuration>;
  return {
    ...cfg,
    id: row.id,
    name: row.name,
    description: cfg.description ?? "",
    vus: typeof cfg.vus === "number" ? cfg.vus : parseInt(String(cfg.vus ?? 1)) || 1,
    duration: typeof cfg.duration === "string" ? cfg.duration : "1m",
    builtin: false,
  };
}

function toServerConfig(c: Configuration): Record<string, unknown> {
  // Everything except the identity travels in the config JSON.
  const rest = { ...c } as Record<string, unknown>;
  delete rest.id;
  delete rest.builtin;
  return rest;
}

// ---------------------------------------------------------------------------
// Duration helpers
// ---------------------------------------------------------------------------

function parseDurationToSec(d: string): number {
  if (!d) return 0;
  const s = d.trim();
  if (s.endsWith("h")) return (parseFloat(s) || 0) * 3600;
  if (s.endsWith("m")) return (parseFloat(s) || 0) * 60;
  if (s.endsWith("s")) return parseFloat(s) || 0;
  return parseFloat(s) || 0;
}

function formatSec(sec: number): string {
  if (sec <= 0) return "0s";
  if (sec >= 3600 && sec % 3600 === 0) return `${sec / 3600}h`;
  if (sec >= 60 && sec % 60 === 0) return `${sec / 60}m`;
  if (sec >= 60) return `${(sec / 60).toFixed(1)}m`;
  return `${sec}s`;
}

function formatDuration(d: string): string {
  if (!d) return "—";
  return formatSec(parseDurationToSec(d));
}

// ---------------------------------------------------------------------------
// Builtin icon map
// ---------------------------------------------------------------------------

const BUILTIN_META: Record<
  string,
  { icon: React.ElementType; color: string; badge: string }
> = {
  debug: {
    icon: Zap,
    color: "text-blue-500",
    badge: "bg-blue-500/10 text-blue-500 border-blue-500/20",
  },
  smoke: {
    icon: Activity,
    color: "text-green-500",
    badge: "bg-green-500/10 text-green-500 border-green-500/20",
  },
  load: {
    icon: Users,
    color: "text-yellow-500",
    badge: "bg-yellow-500/10 text-yellow-500 border-yellow-500/20",
  },
  stress: {
    icon: Flame,
    color: "text-orange-500",
    badge: "bg-orange-500/10 text-orange-500 border-orange-500/20",
  },
  spike: {
    icon: Zap,
    color: "text-red-500",
    badge: "bg-red-500/10 text-red-500 border-red-500/20",
  },
  soak: {
    icon: Moon,
    color: "text-purple-500",
    badge: "bg-purple-500/10 text-purple-500 border-purple-500/20",
  },
};

// ---------------------------------------------------------------------------
// Stage row type (string values for inputs)
// ---------------------------------------------------------------------------

interface StageRow {
  duration: string;
  target: string;
}

// ---------------------------------------------------------------------------
// Chart helpers
// ---------------------------------------------------------------------------

interface PhaseRange {
  t1: number;
  t2: number;
  phase: "rampup" | "steady" | "rampdown";
}

function buildChartData(
  rampUpStages: StageRow[],
  steadyDuration: string,
  peakVUs: string,
  simpleDuration: string,   // fallback: used in simple mode AND as steady when steadyDuration is empty
  rampDownStages: StageRow[]
): {
  points: Array<{ timeSec: number; vus: number }>;
  phaseRanges: PhaseRange[];
} {
  const hasRamp = rampUpStages.length > 0 || rampDownStages.length > 0;
  const hasSteadyExplicit = parseDurationToSec(steadyDuration) > 0;

  // ── Simple mode: no staged profile at all ─────────────────────────────────
  // Show a flat line so the chart is never empty.
  if (!hasRamp && !hasSteadyExplicit) {
    const dur = parseDurationToSec(simpleDuration);
    const vus = parseInt(peakVUs) || 0;
    if (dur <= 0 || vus <= 0) return { points: [], phaseRanges: [] };
    return {
      points: [{ timeSec: 0, vus }, { timeSec: dur, vus }],
      phaseRanges: [{ t1: 0, t2: dur, phase: "steady" }],
    };
  }

  // ── Staged mode ───────────────────────────────────────────────────────────
  // If steadyDuration is not explicitly set, fall back to simpleDuration so
  // the chart always shows the "body" of the test between ramp phases.
  const effectiveSteady = steadyDuration.trim() || simpleDuration.trim();

  const points: Array<{ timeSec: number; vus: number }> = [];
  const phaseRanges: PhaseRange[] = [];
  let t = 0;
  let currentVUs = 0;

  // ── Ramp Up ───────────────────────────────────────────────────────────────
  if (rampUpStages.length > 0) {
    const t1 = t;
    if (points.length === 0) points.push({ timeSec: 0, vus: 0 });

    for (const s of rampUpStages) {
      const dur = parseDurationToSec(s.duration);
      if (dur > 0) {
        t += dur;
        currentVUs = parseInt(s.target) || 0;
        points.push({ timeSec: t, vus: currentVUs });
      }
    }
    if (t > t1) phaseRanges.push({ t1, t2: t, phase: "rampup" });
  }

  // ── Steady State ──────────────────────────────────────────────────────────
  const steadyDur = parseDurationToSec(effectiveSteady);
  if (steadyDur > 0) {
    const steadyVUs =
      rampUpStages.length > 0 ? currentVUs : parseInt(peakVUs) || 0;

    if (points.length === 0) {
      // No ramp-up → flat line starting at steadyVUs
      points.push({ timeSec: 0, vus: steadyVUs });
    }

    currentVUs = steadyVUs;
    const t1 = t;
    t += steadyDur;
    points.push({ timeSec: t, vus: currentVUs });
    phaseRanges.push({ t1, t2: t, phase: "steady" });
  }

  // ── Ramp Down ─────────────────────────────────────────────────────────────
  if (rampDownStages.length > 0) {
    if (points.length === 0) points.push({ timeSec: 0, vus: currentVUs });
    const t1 = t;
    for (const s of rampDownStages) {
      const dur = parseDurationToSec(s.duration);
      if (dur > 0) {
        t += dur;
        currentVUs = parseInt(s.target) || 0;
        points.push({ timeSec: t, vus: currentVUs });
      }
    }
    if (t > t1) phaseRanges.push({ t1, t2: t, phase: "rampdown" });
  }

  return { points, phaseRanges };
}

// ---------------------------------------------------------------------------
// Load profile chart (recharts)
// ---------------------------------------------------------------------------

const PHASE_COLORS = {
  rampup: "#3b82f6",
  steady: "#22c55e",
  rampdown: "#f97316",
};

function LoadProfileChart({
  rampUpStages,
  steadyDuration,
  peakVUs,
  duration,
  rampDownStages,
}: {
  rampUpStages: StageRow[];
  steadyDuration: string;
  peakVUs: string;
  /** Simple/fallback duration — shown as steady state when steadyDuration is not set. */
  duration: string;
  rampDownStages: StageRow[];
}) {
  // The stage arrays are rebuilt by the parent on every render, so memo on
  // their serialized content instead of identity.
  const rampUpKey = JSON.stringify(rampUpStages);
  const rampDownKey = JSON.stringify(rampDownStages);
  const { points, phaseRanges } = useMemo(
    () => buildChartData(rampUpStages, steadyDuration, peakVUs, duration, rampDownStages),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [rampUpKey, steadyDuration, peakVUs, duration, rampDownKey]
  );

  const totalSec = points.length > 0 ? points[points.length - 1].timeSec : 0;
  const peakVUsVal =
    points.length > 0 ? Math.max(...points.map((p) => p.vus)) : 0;

  if (points.length < 2) {
    return (
      <div className="rounded-lg border border-dashed h-36 flex items-center justify-center bg-muted/10">
        <p className="text-xs text-muted-foreground">
          Set VUs and Duration above to preview the load profile
        </p>
      </div>
    );
  }

  return (
    <div className="rounded-lg border overflow-hidden">
      {/* Header */}
      <div className="flex items-center justify-between px-3 py-2 border-b bg-muted/30">
        <span className="text-xs font-medium">Preview</span>
        <div className="flex items-center gap-3 text-[10px] text-muted-foreground">
          {totalSec > 0 && <span>Total: {formatSec(totalSec)}</span>}
          {peakVUsVal > 0 && <span>Peak: {peakVUsVal} VUs</span>}
          <div className="flex items-center gap-2.5">
            {phaseRanges.some((r) => r.phase === "rampup") && (
              <span className="flex items-center gap-1">
                <span
                  className="w-2 h-2 rounded-sm inline-block"
                  style={{ background: PHASE_COLORS.rampup }}
                />
                Ramp Up
              </span>
            )}
            {phaseRanges.some((r) => r.phase === "steady") && (
              <span className="flex items-center gap-1">
                <span
                  className="w-2 h-2 rounded-sm inline-block"
                  style={{ background: PHASE_COLORS.steady }}
                />
                Steady
              </span>
            )}
            {phaseRanges.some((r) => r.phase === "rampdown") && (
              <span className="flex items-center gap-1">
                <span
                  className="w-2 h-2 rounded-sm inline-block"
                  style={{ background: PHASE_COLORS.rampdown }}
                />
                Ramp Down
              </span>
            )}
          </div>
        </div>
      </div>

      {/* Chart */}
      <div className="px-2 pt-2 pb-1 bg-card">
        <ResponsiveContainer width="100%" height={150}>
          <AreaChart
            data={points}
            margin={{ top: 6, right: 12, bottom: 0, left: 0 }}
          >
            <defs>
              <linearGradient id="vuFill" x1="0" y1="0" x2="0" y2="1">
                <stop
                  offset="5%"
                  stopColor="hsl(var(--primary))"
                  stopOpacity={0.3}
                />
                <stop
                  offset="95%"
                  stopColor="hsl(var(--primary))"
                  stopOpacity={0.03}
                />
              </linearGradient>
            </defs>

            <CartesianGrid strokeDasharray="3 3" strokeOpacity={0.12} />

            {/* Phase background zones */}
            {phaseRanges.map((r, i) => (
              <ReferenceArea
                key={i}
                x1={r.t1}
                x2={r.t2}
                fill={PHASE_COLORS[r.phase]}
                fillOpacity={0.09}
                strokeOpacity={0}
              />
            ))}

            <XAxis
              dataKey="timeSec"
              type="number"
              domain={["dataMin", "dataMax"]}
              tickFormatter={formatSec}
              tick={{ fontSize: 9, opacity: 0.5 }}
              axisLine={{ opacity: 0.2 }}
              tickLine={{ opacity: 0.2 }}
              allowDecimals={false}
            />
            <YAxis
              tick={{ fontSize: 9, opacity: 0.5 }}
              axisLine={{ opacity: 0.2 }}
              tickLine={{ opacity: 0.2 }}
              width={32}
              label={{
                value: "VUs",
                angle: -90,
                position: "insideLeft",
                fontSize: 8,
                opacity: 0.4,
                offset: 8,
              }}
            />
            <Tooltip
              formatter={(v: number) => [`${v} VUs`, "VUs"]}
              labelFormatter={(t: number) => `t = ${formatSec(t)}`}
              contentStyle={{
                fontSize: 11,
                backgroundColor: "hsl(var(--popover))",
                border: "1px solid hsl(var(--border))",
                borderRadius: "6px",
                color: "hsl(var(--popover-foreground))",
              }}
              wrapperStyle={{ outline: "none" }}
              cursor={{ stroke: "hsl(var(--muted-foreground))", strokeWidth: 1, strokeDasharray: "3 3" }}
            />

            <Area
              type="linear"
              dataKey="vus"
              stroke="hsl(var(--primary))"
              strokeWidth={2}
              fill="url(#vuFill)"
              dot={{ fill: "hsl(var(--primary))", r: 3, strokeWidth: 0 }}
              activeDot={{ r: 4, strokeWidth: 0 }}
              isAnimationActive={false}
            />
          </AreaChart>
        </ResponsiveContainer>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Phase section stage editor (Ramp Up / Ramp Down)
// ---------------------------------------------------------------------------

function PhaseSectionEditor({
  title,
  icon,
  stages,
  placeholder,
  onChange,
}: {
  title: string;
  icon: React.ReactNode;
  stages: StageRow[];
  placeholder: string;
  onChange: (next: StageRow[]) => void;
}) {
  function addStage() {
    onChange([...stages, { duration: "1m", target: placeholder }]);
  }
  function update(i: number, field: keyof StageRow, value: string) {
    onChange(stages.map((s, idx) => (idx === i ? { ...s, [field]: value } : s)));
  }
  function remove(i: number) {
    onChange(stages.filter((_, idx) => idx !== i));
  }

  return (
    <div className="space-y-1.5">
      {/* Section header */}
      <div className="flex items-center justify-between">
        <div className="flex items-center gap-1.5 text-xs font-medium">
          {icon}
          {title}
        </div>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="h-6 px-2 text-xs gap-1"
          onClick={addStage}
        >
          <Plus className="h-3 w-3" />
          Add
        </Button>
      </div>

      {stages.length > 0 ? (
        <div className="border rounded-md overflow-hidden">
          <table className="w-full">
            <thead>
              <tr className="bg-muted/50 border-b">
                <th className="p-1.5 pl-2 text-left text-[10px] font-medium text-muted-foreground w-5">
                  #
                </th>
                <th className="p-1.5 text-left text-[10px] font-medium text-muted-foreground">
                  Duration
                </th>
                <th className="p-1.5 text-left text-[10px] font-medium text-muted-foreground">
                  Target&nbsp;VUs
                </th>
                <th className="w-7" />
              </tr>
            </thead>
            <tbody>
              {stages.map((s, i) => (
                <tr key={i} className="border-b last:border-0">
                  <td className="p-1.5 pl-2 text-[10px] text-muted-foreground tabular-nums">
                    {i + 1}
                  </td>
                  <td className="p-1">
                    <Input
                      className="h-6 text-xs font-mono px-1.5"
                      placeholder="1m"
                      value={s.duration}
                      onChange={(e) => update(i, "duration", e.target.value)}
                    />
                  </td>
                  <td className="p-1">
                    <Input
                      className="h-6 text-xs font-mono px-1.5"
                      type="number"
                      min="0"
                      max="10000"
                      placeholder={placeholder}
                      value={s.target}
                      onChange={(e) => update(i, "target", e.target.value)}
                    />
                  </td>
                  <td className="p-1 text-right">
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon"
                      className="h-6 w-6 text-muted-foreground hover:text-destructive"
                      onClick={() => remove(i)}
                    >
                      <X className="h-3 w-3" />
                    </Button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <button
          type="button"
          onClick={addStage}
          className="w-full border border-dashed rounded-md py-3 text-[11px] text-muted-foreground hover:text-foreground hover:border-foreground/30 transition-colors text-center"
        >
          No stages — click to add
        </button>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Config form data
// ---------------------------------------------------------------------------

interface ConfigFormData {
  name: string;
  description: string;
  vus: string;
  duration: string;
  tags: string[];
  // Structured load profile
  rampUpStages: StageRow[];
  steadyDuration: string;
  rampDownStages: StageRow[];
}

const EMPTY_FORM: ConfigFormData = {
  name: "",
  description: "",
  vus: "10",
  duration: "5m",
  tags: [],
  rampUpStages: [],
  steadyDuration: "",
  rampDownStages: [],
};

// ---------------------------------------------------------------------------
// Config form
// ---------------------------------------------------------------------------

function ConfigForm({
  data,
  onChange,
}: {
  data: ConfigFormData;
  onChange: (next: ConfigFormData) => void;
}) {
  const [tagInput, setTagInput] = useState("");

  function addTag() {
    const t = tagInput.trim();
    if (t && !data.tags.includes(t)) onChange({ ...data, tags: [...data.tags, t] });
    setTagInput("");
  }

  // Derive peak VUs for "steady" label
  const peakVUs = useMemo(() => {
    if (data.rampUpStages.length > 0) {
      const last = data.rampUpStages[data.rampUpStages.length - 1];
      return parseInt(last.target) || 0;
    }
    return parseInt(data.vus) || 0;
  }, [data.rampUpStages, data.vus]);

  const hasProfile =
    data.rampUpStages.length > 0 ||
    data.steadyDuration.trim() ||
    data.rampDownStages.length > 0;

  return (
    <div className="space-y-5 py-1">
      {/* Name */}
      <div className="space-y-1.5">
        <Label htmlFor="cfg-name">Configuration name *</Label>
        <Input
          id="cfg-name"
          placeholder="e.g. API Burst Test"
          value={data.name}
          onChange={(e) => onChange({ ...data, name: e.target.value })}
        />
      </div>

      {/* Description */}
      <div className="space-y-1.5">
        <Label htmlFor="cfg-desc">Description</Label>
        <Input
          id="cfg-desc"
          placeholder="Short description"
          value={data.description}
          onChange={(e) => onChange({ ...data, description: e.target.value })}
        />
      </div>

      {/* Simple VUs + Duration (fallback when no load profile) */}
      <div className="grid grid-cols-2 gap-4">
        <div className="space-y-1.5">
          <Label htmlFor="cfg-vus">
            {hasProfile ? "Initial / Peak VUs" : "Virtual Users *"}
          </Label>
          <Input
            id="cfg-vus"
            type="number"
            min="1"
            max="10000"
            placeholder="10"
            value={data.vus}
            onChange={(e) => onChange({ ...data, vus: e.target.value })}
          />
          <p className="text-[11px] text-muted-foreground">
            {hasProfile
              ? "Used as steady-state target if no ramp-up is defined"
              : "Concurrent virtual users"}
          </p>
        </div>

        <div className="space-y-1.5">
          <Label htmlFor="cfg-duration">
            {hasProfile ? "Fallback duration" : "Duration *"}
          </Label>
          <Input
            id="cfg-duration"
            placeholder="5m"
            value={data.duration}
            onChange={(e) => onChange({ ...data, duration: e.target.value })}
          />
          <p className="text-[11px] text-muted-foreground">
            {hasProfile
              ? "Used only when no staged profile is set"
              : "e.g. 30s, 5m, 1h"}
          </p>
        </div>
      </div>

      {/* ── Load Profile Builder ─────────────────────────────────────────── */}
      <div className="space-y-3">
        <Label>Load Profile</Label>

        {/* Ramp Up */}
        <PhaseSectionEditor
          title="Ramp Up"
          icon={<TrendingUp className="h-3.5 w-3.5 text-blue-500" />}
          stages={data.rampUpStages}
          placeholder="50"
          onChange={(rampUpStages) => {
            // Auto-fill steady duration from the Duration field the first time
            // a stage is added so the chart immediately shows a complete profile.
            const steadyDuration =
              !data.steadyDuration.trim() && rampUpStages.length > 0 && data.duration.trim()
                ? data.duration
                : data.steadyDuration;
            onChange({ ...data, rampUpStages, steadyDuration });
          }}
        />

        {/* Steady State separator */}
        <div className="flex items-center gap-3">
          <div className="flex-1 h-px bg-border" />
          <div className="flex items-center gap-2 rounded-md border bg-muted/30 px-3 py-1.5">
            <Minus className="h-3.5 w-3.5 text-green-500 shrink-0" />
            <span className="text-xs text-muted-foreground shrink-0">Steady</span>
            <Input
              className="w-16 h-6 text-xs text-center font-mono px-1.5"
              placeholder="5m"
              value={data.steadyDuration}
              onChange={(e) =>
                onChange({ ...data, steadyDuration: e.target.value })
              }
            />
            {peakVUs > 0 && data.steadyDuration.trim() && (
              <span className="text-[10px] text-muted-foreground shrink-0">
                @ {peakVUs}&nbsp;VUs
              </span>
            )}
          </div>
          <div className="flex-1 h-px bg-border" />
        </div>

        {/* Ramp Down */}
        <PhaseSectionEditor
          title="Ramp Down"
          icon={<TrendingDown className="h-3.5 w-3.5 text-orange-500" />}
          stages={data.rampDownStages}
          placeholder="0"
          onChange={(rampDownStages) => {
            // Same auto-fill for steady duration when ramp-down is added first
            const steadyDuration =
              !data.steadyDuration.trim() && rampDownStages.length > 0 && data.duration.trim()
                ? data.duration
                : data.steadyDuration;
            onChange({ ...data, rampDownStages, steadyDuration });
          }}
        />
      </div>

      {/* ── Preview chart ────────────────────────────────────────────────── */}
      <LoadProfileChart
        rampUpStages={data.rampUpStages}
        steadyDuration={data.steadyDuration}
        peakVUs={data.vus}
        duration={data.duration}
        rampDownStages={data.rampDownStages}
      />

      {/* ── Tags ─────────────────────────────────────────────────────────── */}
      <div className="space-y-1.5">
        <Label>Tags</Label>
        <div className="flex gap-2">
          <Input
            placeholder="Add tag…"
            value={tagInput}
            onChange={(e) => setTagInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                addTag();
              }
            }}
          />
          <Button type="button" variant="secondary" onClick={addTag}>
            Add
          </Button>
        </div>
        {data.tags.length > 0 && (
          <div className="flex flex-wrap gap-1.5 pt-1">
            {data.tags.map((tag) => (
              <Badge key={tag} variant="secondary" className="gap-1">
                {tag}
                <X
                  className="h-3 w-3 cursor-pointer hover:text-destructive"
                  onClick={() =>
                    onChange({ ...data, tags: data.tags.filter((t) => t !== tag) })
                  }
                />
              </Badge>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Helper: generate ID
// ---------------------------------------------------------------------------

function generateId() {
  return `custom-${Date.now().toString(36)}-${Math.random()
    .toString(36)
    .slice(2, 7)}`;
}

// ---------------------------------------------------------------------------
// Main component
// ---------------------------------------------------------------------------

/** Serialize a configuration to perfscale `config.yaml` form. Simple presets
 * emit `vus`/`duration`; staged profiles add a `stages:` block. */
function configToYaml(cfg: Configuration): string {
  const lines: string[] = [];
  lines.push(cfg.description ? `# ${cfg.name} — ${cfg.description}` : `# ${cfg.name}`);
  if (cfg.builtin) lines.push(`# built-in preset (id: ${cfg.id})`);
  lines.push(`vus: ${cfg.vus}`);
  lines.push(`duration: ${cfg.duration}`);

  const flat = buildFlatStages(
    cfg.rampUpStages ?? [],
    cfg.steadyDuration ?? "",
    cfg.vus,
    cfg.rampDownStages ?? [],
  );
  const stages = flat.length ? flat : (cfg.stages ?? []);
  if (stages.length) {
    lines.push("");
    lines.push("# staged load profile (ramp-up → steady → ramp-down)");
    lines.push("stages:");
    for (const s of stages) lines.push(`  - { duration: ${s.duration}, target: ${s.target} }`);
  }
  return lines.join("\n");
}

function toStageRow(s: Stage): StageRow {
  return { duration: s.duration, target: String(s.target) };
}

function toStage(r: StageRow): Stage {
  return { duration: r.duration.trim() || "1m", target: parseInt(r.target) || 0 };
}

/** Serialize dialog form state with the same generator as configToYaml. */
function formDataToYaml(form: ConfigFormData): string {
  return configToYaml({
    id: "custom",
    name: form.name.trim() || "Custom configuration",
    description: form.description.trim(),
    vus: parseInt(form.vus) || 1,
    duration: form.duration.trim() || "5m",
    rampUpStages:
      form.rampUpStages.length > 0 ? form.rampUpStages.map(toStage) : undefined,
    steadyDuration: form.steadyDuration.trim() || undefined,
    rampDownStages:
      form.rampDownStages.length > 0 ? form.rampDownStages.map(toStage) : undefined,
  });
}

/** Clear every staged-profile field so stale stages never leak into run payloads. */
function clearStagedFields(cfg: Configuration): Configuration {
  cfg.stages = undefined;
  cfg.rampUpStages = undefined;
  cfg.steadyDuration = undefined;
  cfg.rampDownStages = undefined;
  return cfg;
}

/**
 * Apply raw user-edited YAML to a configuration. The raw text is always kept
 * in `rawYaml`; when it parses to a mapping, `vus`/`duration`/`stages` are
 * synced for the list and labels. Returns a parser warning when the text is
 * not a valid YAML mapping (saved as free text).
 */
/** Signature of the load-profile fields of the edit form — used to detect
 * rename/re-tag-only saves that must not discard a config's raw YAML. */
function profileSignature(f: ConfigFormData): string {
  return JSON.stringify([
    f.vus,
    f.duration,
    f.rampUpStages,
    f.steadyDuration,
    f.rampDownStages,
  ]);
}

function applyYamlToConfig(
  cfg: Configuration,
  raw: string
): { config: Configuration; warning: string | null } {
  const next: Configuration = { ...cfg, rawYaml: raw };
  clearStagedFields(next);

  let parsed: unknown;
  try {
    parsed = yaml.load(raw);
  } catch (e) {
    const msg = e instanceof Error ? e.message.split("\n")[0] : String(e);
    return { config: next, warning: msg };
  }

  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    return { config: next, warning: "document is not a YAML mapping" };
  }

  const obj = parsed as Record<string, unknown>;
  if (typeof obj.vus === "number") next.vus = obj.vus;
  if (typeof obj.duration === "string") next.duration = obj.duration;

  // The YAML's `import` travels in the config JSON too, so the BFF can
  // validate import-only configs and flatten the chain at run time. Removed
  // from the YAML → removed from the config.
  next.import = undefined;
  if (typeof obj.import === "string" && obj.import.trim()) {
    next.import = obj.import;
  } else if (obj.import && typeof obj.import === "object" && !Array.isArray(obj.import)) {
    const imp = obj.import as Record<string, unknown>;
    if (
      typeof imp.git === "string" &&
      typeof imp.ref === "string" &&
      typeof imp.file === "string"
    ) {
      next.import = { git: imp.git, ref: imp.ref, file: imp.file };
    }
  }

  if (Array.isArray(obj.stages)) {
    const stages: Stage[] = [];
    for (const s of obj.stages) {
      if (s && typeof s === "object" && !Array.isArray(s)) {
        const rec = s as Record<string, unknown>;
        const duration =
          typeof rec.duration === "string"
            ? rec.duration
            : typeof rec.duration === "number"
              ? String(rec.duration)
              : null;
        if (duration !== null && typeof rec.target === "number") {
          stages.push({ duration, target: rec.target });
        }
      }
    }
    if (stages.length > 0) next.stages = stages;
  }

  return { config: next, warning: null };
}

export function ConfigurationsTable() {
  const [custom, setCustom] = useState<Configuration[]>([]);
  const [createOpen, setCreateOpen] = useState(false);
  const [editTarget, setEditTarget] = useState<Configuration | null>(null);
  const [form, setForm] = useState<ConfigFormData>(EMPTY_FORM);
  const [selectedId, setSelectedId] = useState<string>(BUILTIN_CONFIGURATIONS[0]?.id ?? "");

  // Detail-pane YAML editor: null = no unsaved edits (show last saved value)
  const [detailYaml, setDetailYaml] = useState<string | null>(null);
  const [detailWarning, setDetailWarning] = useState<string | null>(null);

  // Create/Edit dialog YAML tab
  const [dialogTab, setDialogTab] = useState<string>("visual");
  const [dialogYaml, setDialogYaml] = useState("");
  const [dialogYamlDirty, setDialogYamlDirty] = useState(false);
  const [dialogYamlSeeded, setDialogYamlSeeded] = useState(false);
  // Load-profile snapshot taken when the Edit dialog opens
  const [editProfileSig, setEditProfileSig] = useState("");

  const { resolvedTheme } = useTheme();
  const monacoTheme = resolvedTheme === "light" ? "vs" : "vs-dark";

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const server = await listConfigurations();
      if (cancelled) return;

      // One-time migration: configurations used to live in localStorage.
      // An empty workspace with local configs imports them, then the local
      // copy is dropped — the server is the single source of truth.
      if (server.length === 0) {
        const local = loadCustomConfigurations();
        if (local.length > 0) {
          for (const c of local) {
            await createConfiguration(c.name, toServerConfig(c));
          }
          clearCustomConfigurations();
          const migrated = await listConfigurations();
          if (cancelled) return;
          setCustom(migrated.map(rowToUi));
          toast.success(`Imported ${local.length} local configuration(s) to the workspace`);
          return;
        }
      }
      setCustom(server.map(rowToUi));
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  /** Optimistic full-list sync: apply locally, then diff against the
   * previous list and mirror creates/updates/deletes to the server. A local
   * `custom-*` id is replaced by the server's uuid once created. */
  function persist(next: Configuration[]) {
    const prev = custom;
    setCustom(next);
    void (async () => {
      const prevMap = new Map(prev.map((c) => [c.id, c]));
      const nextMap = new Map(next.map((c) => [c.id, c]));

      for (const c of next) {
        if (!prevMap.has(c.id)) {
          const res = await createConfiguration(c.name, toServerConfig(c));
          if (res.ok) {
            const serverId = res.value.id;
            setCustom((cur) => cur.map((x) => (x.id === c.id ? { ...x, id: serverId } : x)));
            setSelectedId((sel) => (sel === c.id ? serverId : sel));
          } else {
            toast.error(res.error);
            setCustom((cur) => cur.filter((x) => x.id !== c.id));
          }
        } else if (prevMap.get(c.id) !== c) {
          const res = await updateConfiguration(c.id, {
            name: c.name,
            config: toServerConfig(c),
          });
          if (!res.ok) {
            toast.error(res.error);
            setCustom((cur) => cur.map((x) => (x.id === c.id ? prevMap.get(c.id)! : x)));
          }
        }
      }
      for (const p of prev) {
        if (!nextMap.has(p.id)) {
          const res = await deleteConfiguration(p.id);
          if (!res.ok) {
            toast.error(res.error);
            setCustom((cur) => [...cur, p]);
          }
        }
      }
    })();
  }

  function resetDialogYamlState() {
    setDialogTab("visual");
    setDialogYaml("");
    setDialogYamlDirty(false);
    setDialogYamlSeeded(false);
  }

  function handleDialogTabChange(tab: string) {
    if (tab === "yaml" && !dialogYamlSeeded) {
      // Seed the editor on first switch: from the config's raw YAML when
      // editing one that has it, otherwise from the current visual form.
      setDialogYaml(editTarget?.rawYaml ?? formDataToYaml(form));
      setDialogYamlSeeded(true);
    }
    setDialogTab(tab);
  }

  // ── Create ──────────────────────────────────────────────────────────────
  function openCreate() {
    setForm(EMPTY_FORM);
    resetDialogYamlState();
    setCreateOpen(true);
  }

  function handleCreate() {
    // YAML is authoritative when the user edited the YAML tab
    if (dialogYamlDirty) {
      if (!form.name.trim()) return;
      const base: Configuration = {
        id: generateId(),
        name: form.name.trim(),
        description: form.description.trim(),
        vus: parseInt(form.vus) || 1,
        duration: form.duration.trim() || "5m",
        tags: form.tags.length ? form.tags : undefined,
      };
      const { config, warning } = applyYamlToConfig(base, dialogYaml);
      if (warning) {
        toast.warning(`Saved as free text — not valid YAML mapping: ${warning}`);
      }
      persist([...custom, config]);
      setCreateOpen(false);
      return;
    }

    if (!form.name.trim() || !form.vus || !form.duration.trim()) return;

    const rampUpStages =
      form.rampUpStages.length > 0 ? form.rampUpStages.map(toStage) : undefined;
    const rampDownStages =
      form.rampDownStages.length > 0 ? form.rampDownStages.map(toStage) : undefined;
    const steadyDuration = form.steadyDuration.trim() || undefined;

    const config: Configuration = {
      id: generateId(),
      name: form.name.trim(),
      description: form.description.trim(),
      vus: parseInt(form.vus) || 1,
      duration: form.duration.trim(),
      tags: form.tags.length ? form.tags : undefined,
      rampUpStages,
      steadyDuration,
      rampDownStages,
    };
    persist([...custom, config]);
    setCreateOpen(false);
  }

  // ── Edit ────────────────────────────────────────────────────────────────
  function openEdit(cfg: Configuration) {
    setEditTarget(cfg);
    resetDialogYamlState();

    // Convert legacy flat `stages` → rampUpStages if new fields not present
    const rampUpStages =
      cfg.rampUpStages?.map(toStageRow) ??
      (cfg.stages ? cfg.stages.map(toStageRow) : []);

    const nextForm: ConfigFormData = {
      name: cfg.name,
      description: cfg.description ?? "",
      vus: String(cfg.vus),
      duration: cfg.duration,
      tags: cfg.tags ?? [],
      rampUpStages,
      steadyDuration: cfg.steadyDuration ?? "",
      rampDownStages: cfg.rampDownStages?.map(toStageRow) ?? [],
    };
    setForm(nextForm);
    setEditProfileSig(profileSignature(nextForm));
  }

  function handleEdit() {
    if (!editTarget || !form.name.trim()) return;

    // YAML is authoritative when the user edited the YAML tab
    if (dialogYamlDirty) {
      const target = custom.find((c) => c.id === editTarget.id);
      if (!target) return;
      const base: Configuration = {
        ...target,
        name: form.name.trim(),
        description: form.description.trim(),
        vus: parseInt(form.vus) || target.vus,
        duration: form.duration.trim() || target.duration,
        tags: form.tags.length ? form.tags : undefined,
      };
      const { config, warning } = applyYamlToConfig(base, dialogYaml);
      if (warning) {
        toast.warning(`Saved as free text — not valid YAML mapping: ${warning}`);
      }
      persist(custom.map((c) => (c.id === editTarget.id ? config : c)));
      setEditTarget(null);
      return;
    }

    const rampUpStages =
      form.rampUpStages.length > 0 ? form.rampUpStages.map(toStage) : undefined;
    const rampDownStages =
      form.rampDownStages.length > 0 ? form.rampDownStages.map(toStage) : undefined;
    const steadyDuration = form.steadyDuration.trim() || undefined;

    // Rename/re-tag only (load profile untouched): keep the user-authored
    // YAML — it is the run-payload source of truth and must not be lost.
    const profileUntouched = profileSignature(form) === editProfileSig;

    persist(
      custom.map((c) =>
        c.id === editTarget.id
          ? profileUntouched && c.rawYaml
            ? {
                ...c,
                name: form.name.trim(),
                description: form.description.trim(),
                tags: form.tags.length ? form.tags : undefined,
              }
            : {
                ...c,
                name: form.name.trim(),
                description: form.description.trim(),
                vus: parseInt(form.vus) || c.vus,
                duration: form.duration.trim(),
                tags: form.tags.length ? form.tags : undefined,
                rampUpStages,
                steadyDuration,
                rampDownStages,
                // clear legacy field on save
                stages: undefined,
                // visual form is authoritative — drop stale raw YAML
                rawYaml: undefined,
              }
          : c
      )
    );
    setEditTarget(null);
  }

  // ── Delete ──────────────────────────────────────────────────────────────
  function handleDelete(id: string) {
    persist(custom.filter((c) => c.id !== id));
  }

  const total = BUILTIN_CONFIGURATIONS.length + custom.length;
  // In YAML mode (editor touched) only the name is required
  const canCreate = dialogYamlDirty
    ? !!form.name.trim()
    : !!form.name.trim() && !!form.vus && !!form.duration.trim();

  const allConfigs = [...BUILTIN_CONFIGURATIONS, ...custom];
  const selected = allConfigs.find((c) => c.id === selectedId) ?? allConfigs[0];

  // ── Detail-pane YAML editor ─────────────────────────────────────────────
  const detailSavedYaml = selected
    ? selected.rawYaml ?? configToYaml(selected)
    : "";
  const detailDraft = detailYaml ?? detailSavedYaml;
  const detailDirty = detailDraft !== detailSavedYaml;

  const detailId = selected?.id;
  // Reset local dirty state whenever the selection changes — render-time
  // adjustment instead of an effect (react.dev "You Might Not Need an Effect").
  const [prevDetailId, setPrevDetailId] = useState(detailId);
  if (prevDetailId !== detailId) {
    setPrevDetailId(detailId);
    setDetailYaml(null);
    setDetailWarning(null);
  }

  function handleYamlSave() {
    if (!selected || selected.builtin) return;
    const raw = detailYaml ?? detailSavedYaml;
    const { config: updated, warning } = applyYamlToConfig(selected, raw);
    persist(custom.map((c) => (c.id === selected.id ? updated : c)));
    setDetailWarning(
      warning ? `Saved as free text — not valid YAML mapping: ${warning}` : null
    );
    setDetailYaml(null);
  }

  function handleYamlReset() {
    setDetailYaml(null);
  }

  function handleDuplicate(cfg: Configuration) {
    const copy: Configuration = {
      id: generateId(),
      name: `${cfg.name} (copy)`,
      description: cfg.description,
      vus: cfg.vus,
      duration: cfg.duration,
    };
    persist([...custom, copy]);
    setSelectedId(copy.id);
  }

  function ListItem({ cfg }: { cfg: Configuration }) {
    const meta = cfg.builtin ? (BUILTIN_META[cfg.id] ?? BUILTIN_META.debug) : null;
    const Icon = meta?.icon ?? Users;
    const active = selected?.id === cfg.id;
    return (
      <button
        onClick={() => setSelectedId(cfg.id)}
        className={`flex w-full items-center gap-2.5 px-3 py-2 text-left transition-colors ${
          active ? "bg-muted" : "hover:bg-muted/40"
        }`}
      >
        <div className="shrink-0 rounded-md bg-muted p-1.5">
          <Icon className={`h-3.5 w-3.5 ${meta?.color ?? "text-muted-foreground"}`} />
        </div>
        <div className="min-w-0 flex-1">
          <div className="truncate text-sm font-medium">{cfg.name}</div>
          <div className="truncate text-[11px] text-muted-foreground">
            {cfg.vus} VUs · {formatDuration(cfg.duration)}
          </div>
        </div>
        {cfg.builtin && <Lock className="h-3 w-3 shrink-0 text-muted-foreground" />}
      </button>
    );
  }

  // Load-profile chart props derived from the selected config.
  const detailRampUp = (selected?.rampUpStages ?? selected?.stages ?? []).map(toStageRow);
  const detailRampDown = (selected?.rampDownStages ?? []).map(toStageRow);

  // Shared Visual | YAML tabs for the Create and Edit dialogs (only one
  // dialog is open at a time, so they can share the same state).
  const dialogTabs = (
    <Tabs value={dialogTab} onValueChange={handleDialogTabChange}>
      <TabsList>
        <TabsTrigger value="visual">Visual</TabsTrigger>
        <TabsTrigger value="yaml">YAML</TabsTrigger>
      </TabsList>

      <TabsContent value="visual">
        <ConfigForm data={form} onChange={setForm} />
      </TabsContent>

      <TabsContent value="yaml">
        <div className="space-y-4 py-1">
          <div className="space-y-1.5">
            <Label htmlFor="cfg-yaml-name">Configuration name *</Label>
            <Input
              id="cfg-yaml-name"
              placeholder="e.g. API Burst Test"
              value={form.name}
              onChange={(e) => setForm({ ...form, name: e.target.value })}
            />
          </div>
          <YamlWorkbench
            value={dialogYaml}
            onChange={(val) => {
              setDialogYaml(val);
              setDialogYamlDirty(true);
            }}
            theme={monacoTheme}
            height={300}
            palette="top"
          />
          <ImportPreview yamlText={dialogYaml} />
          <p className="text-[11px] text-muted-foreground">
            perfscale OSS <code>config.yaml</code> format. Once edited, the YAML
            becomes the source of truth for this configuration.
          </p>
        </div>
      </TabsContent>
    </Tabs>
  );

  return (
    <>
      {/* Toolbar */}
      <div className="flex items-center justify-between">
        <p className="text-sm text-muted-foreground">
          {total} configuration{total !== 1 ? "s" : ""}
          {custom.length > 0 && (
            <span className="ml-1 text-muted-foreground/60">
              ({BUILTIN_CONFIGURATIONS.length} built-in, {custom.length} custom)
            </span>
          )}
        </p>
        <Button className="gap-2" onClick={openCreate}>
          <Plus className="h-4 w-4" />
          Add configuration
        </Button>
      </div>

      {/* Master–detail: list on the left, YAML/Visual editor on the right */}
      <div className="grid gap-4 lg:grid-cols-[280px_1fr]">
        {/* List */}
        <div className="max-h-[72vh] overflow-y-auto rounded-lg border">
          <div className="border-b bg-muted/30 px-3 py-1.5 text-[10px] font-medium uppercase tracking-wider text-muted-foreground">
            Built-in
          </div>
          {BUILTIN_CONFIGURATIONS.map((cfg) => (
            <ListItem key={cfg.id} cfg={cfg} />
          ))}
          <div className="border-y bg-muted/30 px-3 py-1.5 text-[10px] font-medium uppercase tracking-wider text-muted-foreground">
            Custom
          </div>
          {custom.length > 0 ? (
            custom.map((cfg) => <ListItem key={cfg.id} cfg={cfg} />)
          ) : (
            <button
              onClick={openCreate}
              className="w-full px-3 py-3 text-left text-[11px] text-muted-foreground hover:text-foreground"
            >
              + Add a custom configuration
            </button>
          )}
        </div>

        {/* Detail */}
        <div className="rounded-lg border">
          {selected ? (
            <>
              {/* Header */}
              <div className="flex items-start justify-between gap-3 border-b px-4 py-3">
                <div className="min-w-0">
                  <div className="flex items-center gap-2">
                    <span className="font-semibold">{selected.name}</span>
                    {selected.builtin ? (
                      <Badge variant="secondary" className="text-[10px]">
                        built-in
                      </Badge>
                    ) : (
                      selected.tags?.map((t) => (
                        <Badge key={t} variant="secondary" className="text-[10px]">
                          {t}
                        </Badge>
                      ))
                    )}
                  </div>
                  {selected.description && (
                    <p className="mt-0.5 text-xs text-muted-foreground">{selected.description}</p>
                  )}
                </div>
                {selected.builtin ? (
                  <span className="flex shrink-0 items-center gap-1 text-[11px] text-muted-foreground">
                    <Lock className="h-3 w-3" /> managed
                  </span>
                ) : (
                  <div className="flex shrink-0 gap-1">
                    <Button variant="ghost" size="sm" className="h-7 gap-1" onClick={() => openEdit(selected)}>
                      <Pencil className="h-3.5 w-3.5" /> Edit
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      className="h-7 gap-1 text-destructive hover:text-destructive"
                      onClick={() => {
                        handleDelete(selected.id);
                        setSelectedId(BUILTIN_CONFIGURATIONS[0]?.id ?? "");
                      }}
                    >
                      <Trash2 className="h-3.5 w-3.5" /> Delete
                    </Button>
                  </div>
                )}
              </div>

              {/* Tabs: YAML | Visual */}
              <div className="p-4">
                <Tabs defaultValue="yaml">
                  <TabsList className="mb-4">
                    <TabsTrigger value="yaml">YAML</TabsTrigger>
                    <TabsTrigger value="visual">Visual</TabsTrigger>
                  </TabsList>

                  <TabsContent value="yaml">
                    {selected.builtin ? (
                      <>
                        <pre className="overflow-x-auto rounded-lg border bg-muted/30 p-4 text-xs leading-relaxed">
                          <code className="font-mono">{configToYaml(selected)}</code>
                        </pre>
                        <div className="mt-2 flex items-center justify-between gap-3">
                          <p className="text-[11px] text-muted-foreground">
                            perfscale OSS <code>config.yaml</code> format. Pass it with{" "}
                            <code>-c</code>, or select this configuration when starting a run.
                          </p>
                          <Button
                            variant="ghost"
                            size="sm"
                            className="h-7 shrink-0 gap-1.5 text-xs"
                            onClick={() => handleDuplicate(selected)}
                          >
                            <Copy className="h-3.5 w-3.5" /> Duplicate to edit
                          </Button>
                        </div>
                      </>
                    ) : (
                      <>
                        <YamlWorkbench
                          value={detailDraft}
                          onChange={setDetailYaml}
                          theme={monacoTheme}
                          height={360}
                          palette="side"
                        />
                        {detailWarning && (
                          <div className="mt-2 flex items-start gap-1.5 text-[11px] text-amber-600 dark:text-amber-500">
                            <AlertTriangle className="mt-px h-3.5 w-3.5 shrink-0" />
                            <span>{detailWarning}</span>
                          </div>
                        )}
                        <ImportPreview yamlText={detailDraft} />
                        <div className="mt-3 flex items-center gap-2">
                          <Button size="sm" onClick={handleYamlSave} disabled={!detailDirty}>
                            Save YAML
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            onClick={handleYamlReset}
                            disabled={!detailDirty}
                          >
                            Reset
                          </Button>
                        </div>
                        <p className="mt-2 text-[11px] text-muted-foreground">
                          perfscale OSS <code>config.yaml</code> format. Pass it with{" "}
                          <code>-c</code>, or select this configuration when starting a run.
                        </p>
                      </>
                    )}
                  </TabsContent>

                  <TabsContent value="visual">
                    <ImportBadge yamlText={detailDraft} />
                    <LoadProfileChart
                      rampUpStages={detailRampUp}
                      steadyDuration={selected.steadyDuration ?? ""}
                      peakVUs={String(selected.vus)}
                      duration={selected.duration}
                      rampDownStages={detailRampDown}
                    />
                  </TabsContent>
                </Tabs>
              </div>
            </>
          ) : (
            <div className="flex h-full items-center justify-center py-20 text-sm text-muted-foreground">
              Select a configuration.
            </div>
          )}
        </div>
      </div>

      {/* Built-in note */}
      <p className="text-xs text-muted-foreground">
        <Lock className="h-3 w-3 inline mr-1 mb-0.5" />
        Built-in presets are managed by the platform and appear in the{" "}
        <strong>Start Load Test</strong> dialog alongside your custom configurations.
      </p>

      {/* ── Create dialog ── */}
      <Dialog open={createOpen} onOpenChange={setCreateOpen}>
        <DialogContent className="max-w-xl max-h-[92vh] overflow-y-auto">
          <DialogHeader>
            <DialogTitle>New Configuration</DialogTitle>
            <DialogDescription>
              Define a load profile with ramp-up, steady-state, and ramp-down phases.
            </DialogDescription>
          </DialogHeader>
          {dialogTabs}
          <DialogFooter>
            <Button variant="outline" onClick={() => setCreateOpen(false)}>
              Cancel
            </Button>
            <Button onClick={handleCreate} disabled={!canCreate}>
              Create Configuration
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* ── Edit dialog ── */}
      <Dialog
        open={!!editTarget}
        onOpenChange={(o) => {
          if (!o) setEditTarget(null);
        }}
      >
        <DialogContent className="max-w-xl max-h-[92vh] overflow-y-auto">
          <DialogHeader>
            <DialogTitle>Edit Configuration</DialogTitle>
            <DialogDescription>
              Update the load profile for{" "}
              <strong>{editTarget?.name}</strong>.
            </DialogDescription>
          </DialogHeader>
          {dialogTabs}
          <DialogFooter>
            <Button variant="outline" onClick={() => setEditTarget(null)}>
              Cancel
            </Button>
            <Button onClick={handleEdit} disabled={!canCreate}>
              Save Changes
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}
