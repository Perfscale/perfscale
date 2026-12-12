"use client";

import { useMemo, useState } from "react";
import * as yaml from "js-yaml";
import { ArrowDownToLine, GitBranch, Globe, Loader2, RefreshCw } from "lucide-react";

import { Button } from "@/components/ui/button";
import { resolveImport, type ResolveImportResult } from "@/lib/config-api";

/** The `import:` value shapes the engine accepts. */
type ImportSpec = string | { git: string; ref: string; file: string };

function parseImport(yamlText: string): {
  spec: ImportSpec | null;
  doc: Record<string, unknown> | null;
} {
  try {
    const doc = yaml.load(yamlText);
    if (!doc || typeof doc !== "object" || Array.isArray(doc)) {
      return { spec: null, doc: null };
    }
    const record = doc as Record<string, unknown>;
    const raw = record.import;
    if (typeof raw === "string" && raw.trim()) {
      return { spec: raw, doc: record };
    }
    if (raw && typeof raw === "object" && !Array.isArray(raw)) {
      const o = raw as Record<string, unknown>;
      if (
        typeof o.git === "string" &&
        typeof o.ref === "string" &&
        typeof o.file === "string"
      ) {
        return { spec: { git: o.git, ref: o.ref, file: o.file }, doc: record };
      }
    }
    return { spec: null, doc: null };
  } catch {
    return { spec: null, doc: null };
  }
}

function compact(value: unknown): string {
  if (value === undefined) return "—";
  if (typeof value === "string") return value;
  const s = JSON.stringify(value);
  return s.length > 60 ? `${s.slice(0, 57)}…` : s;
}

/**
 * Rows worth showing: every key the import contributes, plus every local key
 * that shadows one. UI-metadata keys the workbench stores next to the load
 * fields are noise here.
 */
const HIDDEN_KEYS = new Set(["import", "id", "name", "description", "tags", "rawYaml", "builtin"]);

/**
 * One-line marker for views that don't render YAML (the Visual tab): the
 * load profile shown may be partial — a base document contributes too.
 */
export function ImportBadge({ yamlText }: { yamlText: string }) {
  const { spec } = useMemo(() => parseImport(yamlText), [yamlText]);
  if (!spec) return null;
  return (
    <div className="mb-3 flex items-center gap-2 rounded-md border border-dashed px-2.5 py-1.5 text-xs text-muted-foreground">
      {typeof spec === "string" ? (
        <Globe className="h-3.5 w-3.5 shrink-0" />
      ) : (
        <GitBranch className="h-3.5 w-3.5 shrink-0" />
      )}
      <span className="truncate">
        extends{" "}
        <span className="font-mono">
          {typeof spec === "string" ? spec : `${spec.file} @ ${spec.ref} (${spec.git})`}
        </span>{" "}
        — values not set here come from the imported base (see the YAML tab to preview).
      </span>
    </div>
  );
}

/**
 * Shown under the YAML editor whenever the document has a valid top-level
 * `import:` — names the source and, on demand, fetches the flattened base
 * from the BFF so the user sees what the import contributes and which keys
 * their local document overrides.
 */
export function ImportPreview({ yamlText }: { yamlText: string }) {
  const { spec, doc } = useMemo(() => parseImport(yamlText), [yamlText]);
  // The outcome is keyed by the spec it was fetched for: editing the import
  // invalidates the preview (key mismatch), edits elsewhere keep it.
  const [outcome, setOutcome] = useState<{
    key: string;
    result: ResolveImportResult | null;
    error: string | null;
  } | null>(null);
  const [loading, setLoading] = useState(false);

  const specKey = useMemo(() => JSON.stringify(spec), [spec]);
  const result = outcome?.key === specKey ? outcome.result : null;
  const error = outcome?.key === specKey ? outcome.error : null;

  if (!spec || !doc) return null;

  async function handleResolve() {
    if (!doc) return;
    setLoading(true);
    const res = await resolveImport(doc);
    setLoading(false);
    setOutcome(
      res.ok
        ? { key: specKey, result: res.value, error: null }
        : { key: specKey, result: null, error: res.error },
    );
  }

  const rows = result
    ? Object.keys({ ...result.imported, ...result.resolved })
        .filter((k) => !HIDDEN_KEYS.has(k))
        .map((k) => ({
          key: k,
          imported: (result.imported as Record<string, unknown>)[k],
          effective: (result.resolved as Record<string, unknown>)[k],
        }))
        .filter((r) => r.imported !== undefined || r.effective !== undefined)
    : [];

  return (
    <div className="mt-3 rounded-lg border bg-muted/30 p-3 text-xs">
      <div className="flex items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-2 text-muted-foreground">
          {typeof spec === "string" ? (
            <Globe className="h-3.5 w-3.5 shrink-0" />
          ) : (
            <GitBranch className="h-3.5 w-3.5 shrink-0" />
          )}
          <span className="truncate font-mono">
            {typeof spec === "string" ? spec : `${spec.git} @ ${spec.ref} · ${spec.file}`}
          </span>
        </div>
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="h-7 shrink-0 gap-1.5 text-xs"
          onClick={handleResolve}
          disabled={loading}
        >
          {loading ? (
            <Loader2 className="h-3 w-3 animate-spin" />
          ) : result ? (
            <RefreshCw className="h-3 w-3" />
          ) : (
            <ArrowDownToLine className="h-3 w-3" />
          )}
          {result ? "Refresh" : "Preview import"}
        </Button>
      </div>

      {error && <p className="mt-2 whitespace-pre-wrap text-destructive">{error}</p>}

      {result && (
        <div className="mt-2">
          <table className="w-full border-collapse">
            <thead>
              <tr className="text-left text-muted-foreground">
                <th className="py-1 pr-3 font-medium">Key</th>
                <th className="py-1 pr-3 font-medium">From import</th>
                <th className="py-1 font-medium">Effective</th>
              </tr>
            </thead>
            <tbody className="font-mono">
              {rows.map((r) => {
                const overridden =
                  r.imported !== undefined &&
                  JSON.stringify(r.imported) !== JSON.stringify(r.effective);
                return (
                  <tr key={r.key} className="border-t border-border/50">
                    <td className="py-1 pr-3">{r.key}</td>
                    <td
                      className={`py-1 pr-3 ${overridden ? "text-muted-foreground line-through" : ""}`}
                    >
                      {compact(r.imported)}
                    </td>
                    <td className="py-1">{compact(r.effective)}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
          <p className="mt-1.5 text-muted-foreground">
            {result.importsResolved} import{result.importsResolved === 1 ? "" : "s"} resolved —
            struck-through values are overridden by this document.
          </p>
        </div>
      )}
    </div>
  );
}
