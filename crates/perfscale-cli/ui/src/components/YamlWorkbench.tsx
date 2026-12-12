"use client";

import { useCallback, useMemo, useRef, useState } from "react";
import MonacoEditor, { type OnMount } from "@monaco-editor/react";
import { registerPerfscaleYamlCompletion } from "@/lib/monaco-yaml-completion";
import {
  TrendingUp,
  Minus,
  TrendingDown,
  Zap,
  Users,
  Clock,
  Layers,
  GripVertical,
  Braces,
  ShieldCheck,
  PlugZap,
  Radio,
  Database,
  DatabaseZap,
  FileInput,
  FileOutput,
  Rocket,
  LogOut,
  ArrowRightLeft,
  Package,
  Waves,
  Gauge,
  CircuitBoard,
  Search,
} from "lucide-react";

// ---------------------------------------------------------------------------
// Monaco Editor — loaded client-side only
// ---------------------------------------------------------------------------

type Editor = Parameters<OnMount>[0];

// ---------------------------------------------------------------------------
// Stage palette — click or drag snippets into the editor
// ---------------------------------------------------------------------------

export interface PaletteItem {
  id: string;
  label: string;
  hint: string;
  icon: React.ElementType;
  iconCls: string;
  /** Text inserted at the caret / drop position. Always ends with \n. */
  text: string;
}

const PALETTE: PaletteItem[] = [
  {
    id: "vus",
    label: "Virtual users",
    hint: "vus: 10",
    icon: Users,
    iconCls: "text-blue-500",
    text: "vus: 10\n",
  },
  {
    id: "duration",
    label: "Duration",
    hint: "duration: 5m",
    icon: Clock,
    iconCls: "text-muted-foreground",
    text: "duration: 5m\n",
  },
  {
    id: "stages",
    label: "Stages block",
    hint: "ramp-up → steady → ramp-down",
    icon: Layers,
    iconCls: "text-primary",
    text:
      "stages:\n" +
      "  - { duration: 1m, target: 50 }   # ramp-up\n" +
      "  - { duration: 5m, target: 50 }   # steady\n" +
      "  - { duration: 1m, target: 0 }    # ramp-down\n",
  },
  {
    id: "rampup",
    label: "Ramp-up stage",
    hint: "grow to target VUs",
    icon: TrendingUp,
    iconCls: "text-blue-500",
    text: "  - { duration: 1m, target: 50 }   # ramp-up\n",
  },
  {
    id: "steady",
    label: "Steady stage",
    hint: "hold at target VUs",
    icon: Minus,
    iconCls: "text-green-500",
    text: "  - { duration: 5m, target: 50 }   # steady\n",
  },
  {
    id: "rampdown",
    label: "Ramp-down stage",
    hint: "drain to target VUs",
    icon: TrendingDown,
    iconCls: "text-orange-500",
    text: "  - { duration: 1m, target: 0 }    # ramp-down\n",
  },
  {
    id: "spike",
    label: "Spike burst",
    hint: "sharp peak and back",
    icon: Zap,
    iconCls: "text-red-500",
    text:
      "  - { duration: 10s, target: 200 }  # spike\n" +
      "  - { duration: 30s, target: 200 }  # hold\n" +
      "  - { duration: 10s, target: 10 }   # recover\n",
  },
  {
    id: "arrival",
    label: "Arrival-rate block",
    hint: "open model · iterations/sec",
    icon: Gauge,
    iconCls: "text-cyan-500",
    text:
      "arrival:\n" +
      "  max_vus: 100\n" +
      "  pre_allocated_vus: 10\n" +
      "  stages:\n" +
      "    - { duration: 30s, rate: 5 }    # ramp to 5 it/s\n" +
      "    - { duration: 2m, rate: 20 }    # ramp to 20 it/s\n",
  },
  {
    id: "ratestage",
    label: "Rate stage",
    hint: "target iterations/sec",
    icon: Gauge,
    iconCls: "text-cyan-500",
    text: "    - { duration: 1m, rate: 20 }    # ramp to 20 it/s\n",
  },
  {
    id: "variables",
    label: "Variables",
    hint: "dsn / targets as ${{ vars.* }}",
    icon: Braces,
    iconCls: "text-purple-500",
    text:
      "variables:\n" +
      "  db_dsn: postgres://user:pass@host:5432/db\n" +
      "  grpc_target: grpcs://api.example.com:443\n",
  },
  {
    id: "shared-variables",
    label: "Shared variables",
    hint: "cross-VU state · set/get_shared_variable@v1",
    icon: ArrowRightLeft,
    iconCls: "text-fuchsia-500",
    text:
      "shared_variables:\n" +
      "  pending_orders: []\n" +
      "  approved_count: 0\n",
  },
  {
    id: "libraries",
    label: "Libraries",
    hint: "RFC 005 library declarations · fills in when the test has none",
    icon: Package,
    iconCls: "text-amber-500",
    text:
      "libraries:\n" +
      "  - use: \"@std/random@v1\"   # or ./lib.wasm | https://… (needs sha256) | git+<url>@<ref>#<path>\n" +
      "    as: random              # call as ${random.fn(...)}\n",
  },
  {
    id: "gpu",
    label: "GPU metrics",
    hint: "util/VRAM/temp/power into the run summary",
    icon: CircuitBoard,
    iconCls: "text-lime-600",
    text:
      "gpu:\n" +
      "  enabled: true        # sample GPU util/VRAM/temp/power into the run summary\n" +
      "  interval_ms: 1000\n" +
      "  source: nvidia-smi   # nvidia-smi | dcgm\n" +
      "  dcgm_url: http://127.0.0.1:9400/metrics  # source: dcgm only\n" +
      "  devices: [0]         # optional; default — every GPU the source reports\n",
  },
  {
    id: "during-run-metrics",
    label: "During-run metrics",
    hint: "live metric snapshots while the run is in progress",
    icon: Radio,
    iconCls: "text-rose-500",
    text:
      "report:\n" +
      "  during_run: true     # stream metric snapshots to the run page while the run is live\n" +
      "  interval_ms: 5000    # snapshot cadence\n" +
      "  batch_size: 500\n" +
      "  max_cpu_percent: 90  # above this host CPU the shipper queues snapshots, never drops them\n",
  },
  {
    id: "thresholds",
    label: "Thresholds gate",
    hint: "after: std/thresholds@v1",
    icon: ShieldCheck,
    iconCls: "text-emerald-500",
    text:
      "after:\n" +
      "  - name: slo gate\n" +
      "    use: std/thresholds@v1\n" +
      "    with:\n" +
      "      db_query_duration: [\"p95<500\"]\n" +
      "      db_query_failed: [\"rate<0.05\"]\n",
  },
  {
    id: "before-block",
    label: "Before (setup)",
    hint: "steps run once before load",
    icon: Rocket,
    iconCls: "text-sky-500",
    text:
      "before:\n" +
      "  - name: setup\n" +
      "    use: std/db-connect@v1\n" +
      "    with:\n" +
      "      driver: postgres\n" +
      "      dsn: ${{ vars.db_dsn }}\n" +
      "    outputs: conn\n",
  },
  {
    id: "after-block",
    label: "After (teardown)",
    hint: "steps run once after load",
    icon: LogOut,
    iconCls: "text-orange-500",
    text:
      "after:\n" +
      "  - name: teardown\n" +
      "    use: std/log@v1\n" +
      "    with:\n" +
      "      message: load finished\n",
  },
  {
    id: "grpc-connect",
    label: "gRPC connect",
    hint: "std/grpc-connect@v1 → conn",
    icon: PlugZap,
    iconCls: "text-violet-500",
    text:
      "  - name: grpc connect\n" +
      "    use: std/grpc-connect@v1\n" +
      "    with:\n" +
      "      url: grpcs://api.example.com:443\n" +
      "    outputs: conn\n",
  },
  {
    id: "grpc-call",
    label: "gRPC unary call",
    hint: "std/grpc-call@v1 on ${{ conn.id }}",
    icon: ArrowRightLeft,
    iconCls: "text-violet-500",
    text:
      "  - name: unary call\n" +
      "    use: std/grpc-call@v1\n" +
      "    with:\n" +
      "      id: ${{ conn.id }}\n" +
      "      method: pkg.Service/Method\n" +
      "      payload: { message: ping }\n",
  },
  {
    id: "grpc-stream",
    label: "gRPC stream",
    hint: "open → send → recv → close",
    icon: Waves,
    iconCls: "text-violet-600",
    text:
      "  - name: open stream\n" +
      "    use: std/grpc-stream-open@v1\n" +
      "    with:\n" +
      "      id: ${{ conn.id }}\n" +
      "      method: pkg.Service/Stream\n" +
      "    outputs: stream\n" +
      "  - name: send\n" +
      "    use: std/grpc-stream-send@v1\n" +
      "    with:\n" +
      "      id: ${{ stream.id }}\n" +
      "      payload: { message: evt }\n" +
      "  - name: recv\n" +
      "    use: std/grpc-stream-recv@v1\n" +
      "    with:\n" +
      "      id: ${{ stream.id }}\n" +
      "      timeout: 5000\n" +
      "  - name: close stream\n" +
      "    use: std/grpc-stream-close@v1\n" +
      "    with: { id: ${{ stream.id }} }\n",
  },
  {
    id: "ws-connect",
    label: "WebSocket connect",
    hint: "std/ws-connect@v1 → conn",
    icon: Radio,
    iconCls: "text-cyan-500",
    text:
      "  - name: ws connect\n" +
      "    use: std/ws-connect@v1\n" +
      "    with:\n" +
      "      url: wss://echo.example.com\n" +
      "    outputs: conn\n",
  },
  {
    id: "db-connect",
    label: "DB connect",
    hint: "std/db-connect@v1 → conn",
    icon: Database,
    iconCls: "text-amber-500",
    text:
      "  - name: db connect\n" +
      "    use: std/db-connect@v1\n" +
      "    with:\n" +
      "      driver: postgres\n" +
      "      dsn: ${{ vars.db_dsn }}\n" +
      "    outputs: conn\n",
  },
  {
    id: "db-query",
    label: "DB query",
    hint: "std/db-query@v1 on ${{ conn.id }}",
    icon: DatabaseZap,
    iconCls: "text-amber-600",
    text:
      "  - name: db query\n" +
      "    use: std/db-query@v1\n" +
      "    with:\n" +
      "      id: ${{ conn.id }}\n" +
      "      query: SELECT 1\n" +
      "      params: []\n",
  },
  {
    id: "file-read",
    label: "File read",
    hint: "std/file-read@v1 — needs allow_file_actions",
    icon: FileInput,
    iconCls: "text-teal-500",
    text:
      "  - name: read file\n" +
      "    use: std/file-read@v1\n" +
      "    with:\n" +
      "      path: ./payload.json\n" +
      "    outputs: file\n",
  },
  {
    id: "file-write",
    label: "File write",
    hint: "std/file-write@v1 — needs allow_file_actions",
    icon: FileOutput,
    iconCls: "text-teal-600",
    text:
      "  - name: write file\n" +
      "    use: std/file-write@v1\n" +
      "    with:\n" +
      "      path: ./out.txt\n" +
      "      content: hello\n",
  },
];

const DND_MIME = "application/x-perfscale-snippet";

// ---------------------------------------------------------------------------
// Workbench: palette + Monaco editor with completion
// ---------------------------------------------------------------------------

interface YamlWorkbenchProps {
  value: string;
  onChange: (value: string) => void;
  theme: string;
  height?: number | `${number}%`;
  /** "side" renders the palette to the left (wide layouts); "top" renders
   * compact chips above the editor (dialogs). */
  palette?: "side" | "top";
  blocks?: PaletteItem[];
}

export function YamlWorkbench({
  value,
  onChange,
  theme,
  height = 320,
  palette = "side",
  blocks,
}: YamlWorkbenchProps) {
  const editorRef = useRef<Editor | null>(null);
  const [blockQuery, setBlockQuery] = useState("");

  // Match against everything the user might type — the label, the hint, and
  // the snippet body itself, so "grpc-stream-recv" or "std/thresholds" find
  // their blocks even when the label says something friendlier.
  const visibleBlocks = useMemo(() => {
    const q = blockQuery.trim().toLowerCase();
    if (!q) return blocks ?? PALETTE;
    return (blocks ?? PALETTE).filter((item) =>
      `${item.label} ${item.hint} ${item.text}`.toLowerCase().includes(q),
    );
  }, [blockQuery, blocks]);

  const handleMount: OnMount = useCallback((editor, monaco) => {
    editorRef.current = editor;
    registerPerfscaleYamlCompletion(monaco);
  }, []);

  /** Insert snippet text at the caret (click) or a given position (drop). */
  const insertText = useCallback(
    (text: string, position?: { lineNumber: number; column: number }) => {
      const editor = editorRef.current;
      if (!editor) return;
      const pos = position ?? editor.getPosition();
      if (!pos) return;
      // Whole-line snippets read best when inserted at a line start.
      const insertAtLineStart = text.trimStart().startsWith("-") || text.includes("\n");
      const range = {
        startLineNumber: pos.lineNumber,
        startColumn: insertAtLineStart ? 1 : pos.column,
        endLineNumber: pos.lineNumber,
        endColumn: insertAtLineStart ? 1 : pos.column,
      };
      editor.executeEdits("perfscale-palette", [{ range, text, forceMoveMarkers: true }]);
      editor.focus();
    },
    []
  );

  const handleDrop = useCallback(
    (e: React.DragEvent) => {
      const text = e.dataTransfer.getData(DND_MIME);
      if (!text) return;
      e.preventDefault();
      const editor = editorRef.current;
      const target = editor?.getTargetAtClientPoint(e.clientX, e.clientY);
      insertText(text, target?.position ?? undefined);
    },
    [insertText]
  );

  const blockSearch = (compact: boolean) => (
    <div
      className={
        compact
          ? "relative shrink-0"
          : "relative mx-1 mb-1"
      }
    >
      <Search className="pointer-events-none absolute left-2 top-1/2 h-3 w-3 -translate-y-1/2 text-muted-foreground/60" />
      <input
        type="text"
        value={blockQuery}
        onChange={(e) => setBlockQuery(e.target.value)}
        placeholder="Search blocks…"
        aria-label="Search building blocks"
        className={
          "rounded-md border bg-background/60 pl-6 pr-2 text-[11px] placeholder:text-muted-foreground/60 focus:outline-none focus:ring-1 focus:ring-ring " +
          (compact ? "h-[26px] w-36" : "h-7 w-[calc(100%)]")
        }
      />
    </div>
  );

  const paletteItems = (compact: boolean) =>
    visibleBlocks.map((item) => {
      const Icon = item.icon;
      return (
        <button
          key={item.id}
          type="button"
          draggable
          onDragStart={(e) => {
            e.dataTransfer.setData(DND_MIME, item.text);
            e.dataTransfer.effectAllowed = "copy";
          }}
          onClick={() => insertText(item.text)}
          title={`${item.hint} — click to insert at the caret, or drag into the editor`}
          className={
            compact
              ? "flex shrink-0 cursor-grab items-center gap-1.5 rounded-md border bg-muted/30 px-2 py-1 text-[11px] hover:bg-muted active:cursor-grabbing"
              : "group flex w-full cursor-grab items-center gap-2 rounded-md border border-transparent px-2 py-1.5 text-left hover:border-border hover:bg-muted/50 active:cursor-grabbing"
          }
        >
          {!compact && (
            <GripVertical className="h-3 w-3 shrink-0 text-muted-foreground/40 group-hover:text-muted-foreground" />
          )}
          <Icon className={`h-3.5 w-3.5 shrink-0 ${item.iconCls}`} />
          {compact ? (
            <span className="whitespace-nowrap">{item.label}</span>
          ) : (
            <span className="min-w-0">
              <span className="block truncate text-xs font-medium">{item.label}</span>
              <span className="block truncate text-[10px] text-muted-foreground">
                {item.hint}
              </span>
            </span>
          )}
        </button>
      );
    });

  const editor = (
    <div
      className="relative isolate z-0 h-full min-h-0 min-w-0 flex-1 overflow-hidden rounded-lg border"
      style={{ height: typeof height === "number" ? height : undefined }}
      onDragOver={(e) => {
        if (e.dataTransfer.types.includes(DND_MIME)) e.preventDefault();
      }}
      onDrop={handleDrop}
    >
      <div className="absolute inset-0">
        <MonacoEditor
        height="100%"
        language="yaml"
        value={value}
        theme={theme}
        onChange={(val) => onChange(val ?? "")}
        onMount={handleMount}
        options={{
          fontSize: 13,
          fontFamily:
            "'JetBrains Mono', 'Fira Code', 'Cascadia Code', Consolas, monospace",
          minimap: { enabled: false },
          scrollBeyondLastLine: false,
          lineNumbers: "on",
          wordWrap: "on",
          automaticLayout: true,
          tabSize: 2,
          padding: { top: 12, bottom: 12 },
          quickSuggestions: { other: true, comments: false, strings: true },
          suggestOnTriggerCharacters: true,
        }}
        />
      </div>
    </div>
  );

  const noMatches = (
    <p className="px-2 py-1.5 text-[11px] text-muted-foreground/70">
      No blocks match “{blockQuery.trim()}”.
    </p>
  );

  if (palette === "top") {
    return (
      <div className="space-y-2">
        <div className="flex items-center gap-1.5 overflow-x-auto pb-0.5">
          {blockSearch(true)}
          {visibleBlocks.length === 0 ? noMatches : paletteItems(true)}
        </div>
        {editor}
      </div>
    );
  }

  return (
    <div className={`flex min-h-0 gap-3 ${height === "100%" ? "h-full" : ""}`}>
      <div
        className={`flex w-44 shrink-0 flex-col self-start rounded-lg border bg-muted/10 p-1.5 ${height === "100%" ? "h-full" : ""}`}
        style={{ maxHeight: height }}
      >
        <div className="px-2 pb-1 pt-0.5 text-[10px] font-medium uppercase tracking-wider text-muted-foreground">
          Building blocks
        </div>
        {blockSearch(false)}
        <div className="min-h-0 flex-1 space-y-0.5 overflow-y-auto">
          {visibleBlocks.length === 0 ? noMatches : paletteItems(false)}
        </div>
        <p className="px-2 pb-1 pt-1.5 text-[10px] leading-snug text-muted-foreground/70">
          Click to insert at the caret, or drag into the editor.
        </p>
      </div>
      {editor}
    </div>
  );
}
