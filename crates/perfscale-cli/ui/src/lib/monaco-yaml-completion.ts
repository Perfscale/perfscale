import type { OnMount } from "@monaco-editor/react";
import { ensureProModules, getCachedProModules } from "./pro-modules";

// ---------------------------------------------------------------------------
// YAML completion for the perfscale config/test YAML format
// ---------------------------------------------------------------------------

type Monaco = Parameters<OnMount>[1];

let completionRegistered = false;

/**
 * Register the perfscale YAML completion provider once per page (Monaco
 * completion providers are global per language, so every yaml model — the
 * configurations workbench and the tests editor alike — picks it up).
 *
 * Also warms up the RFC 008 pro module catalog (one fetch per session,
 * lib/pro-modules): provideCompletionItems is synchronous, so pro action
 * snippets appear only once the cached promise has resolved; before that —
 * or when the endpoint is unavailable — completion stays std-only.
 */
export function registerPerfscaleYamlCompletion(monaco: Monaco) {
  if (completionRegistered) return;
  completionRegistered = true;

  void ensureProModules();

  type ProvideArgs = Parameters<
    Parameters<
      typeof monaco.languages.registerCompletionItemProvider
    >[1]["provideCompletionItems"]
  >;

  monaco.languages.registerCompletionItemProvider("yaml", {
    triggerCharacters: [" ", "-", ":"],
    provideCompletionItems(model: ProvideArgs[0], position: ProvideArgs[1]) {
      const word = model.getWordUntilPosition(position);
      const range = {
        startLineNumber: position.lineNumber,
        endLineNumber: position.lineNumber,
        startColumn: word.startColumn,
        endColumn: word.endColumn,
      };
      const kind = monaco.languages.CompletionItemKind;
      const snippetRule =
        monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet;
      const line = model.getLineContent(position.lineNumber);
      const beforeCursor = line.slice(0, position.column - 1);
      const property = beforeCursor.match(/^\s*([\w-]+)\s*:\s*([^#]*)$/)?.[1];
      const valueRange = {
        startLineNumber: position.lineNumber,
        endLineNumber: position.lineNumber,
        startColumn: line.indexOf(":") + 2,
        endColumn: position.column,
      };
      const valueSuggestion = (label: string, documentation: string) => ({
        label,
        kind: kind.Value,
        documentation,
        insertText: label,
        range: valueRange,
      });

      if (property === "use") {
        const actions = [
          "std/http@v1", "std/grpc-connect@v1", "std/grpc-call@v1",
          "std/ws-connect@v1", "std/ws-send@v1", "std/ws-recv@v1", "std/ws-close@v1",
          "std/db-connect@v1", "std/db-query@v1", "std/tcp-connect@v1",
          "std/tcp-exchange@v1", "std/udp-send@v1", "std/sleep@v1",
          "std/check@v1", "std/thresholds@v1", "std/log@v1",
        ];
        return { suggestions: actions.map((action) => ({ ...valueSuggestion(action, `Perfscale action ${action}`), insertText: ` ${action}` })) };
      }

      if (property === "method") {
        return { suggestions: ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"].map((method) => valueSuggestion(method, `HTTP ${method} request method`)) };
      }

      const textBefore = model.getValueInRange({
        startLineNumber: Math.max(1, position.lineNumber - 16),
        startColumn: 1,
        endLineNumber: position.lineNumber,
        endColumn: position.column,
      });
      const currentAction = [...textBefore.matchAll(/^\s*use:\s*(\S+)/gm)].at(-1)?.[1];
      const insideWith = /^\s*with:\s*$/m.test(textBefore) && !/^\s{0,3}[\w-]+:/.test(beforeCursor);
      if (currentAction && !insideWith && !property && /^\s{4,}\S*/.test(beforeCursor)) {
        return { suggestions: [
          ["name", "Human-readable step name.", "name: ${1:request}"],
          ["use", "Perfscale action identifier.", "use: ${1:std/http@v1}"],
          ["with", "Action-specific input mapping.", "with:\n    ${1}"],
          ["check", "Assertions applied to the step result.", "check:\n    status: ${1:200}"],
          ["outputs", "Name used to expose this step's outputs to later steps.", "outputs: ${1:response}"],
        ].map(([label, documentation, insertText]) => ({ label, kind: kind.Property, documentation, insertText, insertTextRules: snippetRule, range })) };
      }

      if (insideWith && currentAction === "std/http@v1" && !property) {
        return { suggestions: [
          ["method", "HTTP request method: GET, POST, PUT, PATCH, DELETE, HEAD or OPTIONS.", "method: ${1|GET,POST,PUT,PATCH,DELETE,HEAD,OPTIONS|}"],
          ["url", "Absolute HTTP(S) target URL.", "url: ${1:https://example.com}"],
          ["headers", "Request headers as a YAML mapping.", "headers:\n  Content-Type: ${1:application/json}"],
          ["body", "Optional request body.", "body: ${1}"],
          ["timeout", "Request timeout in milliseconds.", "timeout: ${1:30000}"],
        ].map(([label, documentation, insertText]) => ({ label, kind: kind.Property, documentation, insertText, insertTextRules: snippetRule, range })) };
      }

      const suggestions = [
        {
          label: "vus",
          kind: kind.Property,
          documentation: "Number of concurrent virtual users (fallback when no stages).",
          insertText: "vus: ${1:10}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "duration",
          kind: kind.Property,
          documentation: "Test duration, e.g. 30s / 5m / 1h (fallback when no stages).",
          insertText: "duration: ${1:5m}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "stages",
          kind: kind.Property,
          documentation:
            "Staged load profile — ramping-vus stages executed in order. Do not combine with `duration`.",
          insertText:
            "stages:\n  - { duration: ${1:1m}, target: ${2:50} }\n  - { duration: ${3:5m}, target: ${2:50} }\n  - { duration: ${4:1m}, target: ${5:0} }",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "stage (duration/target)",
          kind: kind.Snippet,
          documentation: "One ramping stage: hold/ramp toward `target` VUs over `duration`.",
          insertText: "- { duration: ${1:1m}, target: ${2:50} }",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "arrival",
          kind: kind.Property,
          documentation:
            "Arrival-rate load profile (native engine only) — open model: the engine starts `rate` iterations/sec, scaling VUs up to max_vus. Do not combine with vus/duration/stages.",
          insertText:
            "arrival:\n  max_vus: ${1:100}\n  pre_allocated_vus: ${2:10}\n  stages:\n    - { duration: ${3:30s}, rate: ${4:5} }\n    - { duration: ${5:2m}, rate: ${6:20} }",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "rate stage (duration/rate)",
          kind: kind.Snippet,
          documentation:
            "One arrival-rate stage: ramp toward `rate` iterations/sec over `duration` (nested under arrival.stages).",
          insertText: "- { duration: ${1:1m}, rate: ${2:20} }",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "gpu",
          kind: kind.Property,
          documentation:
            "GPU metrics sampling for the run (native engine) — utilization/VRAM/temperature/power land in the run summary. Best-effort: no GPU or missing nvidia-smi logs a warning, never fails the run.",
          insertText:
            "gpu:\n  enabled: ${1|true,false|}\n  interval_ms: ${2:1000}\n  source: ${3|nvidia-smi,dcgm|}\n  dcgm_url: ${4:http://127.0.0.1:9400/metrics}\n  devices: [${5:0}]",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "gpu (minimal)",
          kind: kind.Snippet,
          documentation:
            "GPU metrics with defaults: nvidia-smi source, 1s sampling, every GPU the driver reports.",
          insertText: "gpu:\n  enabled: true",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "variables",
          kind: kind.Property,
          documentation:
            "Static variables exposed to steps as ${{ vars.* }} — put DSNs/targets here (gRPC, DB).",
          insertText:
            "variables:\n  ${1:db_dsn}: ${2:postgres://user:pass@host:5432/db}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "shared_variables",
          kind: kind.Property,
          documentation:
            "Shared mutable state across VUs (std/set_shared_variable@v1, std/get_shared_variable@v1) — declaration is mandatory; the type is inferred from the initial value.",
          insertText:
            "shared_variables:\n  ${1:pending_orders}: ${2:[]}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "libraries",
          kind: kind.Property,
          documentation:
            "Library declarations (RFC 005) — @std/name@v1 builtins, local .wasm, https:// (needs sha256), git+<url>@<ref>#<path>. Call as ${alias.fn(...)}; the agent enforces fleet policy on the list.",
          insertText:
            "libraries:\n  - use: \"${1:@std/random@v1}\"\n    as: ${2:random}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "before",
          kind: kind.Property,
          documentation:
            "Setup steps run once before the load starts (outputs visible as ${{ config.* }}).",
          insertText:
            "before:\n  - name: ${1:setup}\n    use: ${2:std/log@v1}\n    with:\n      message: ${3:starting}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "after (thresholds gate)",
          kind: kind.Property,
          documentation:
            "Teardown steps run once after the load stops — the home of std/thresholds@v1 SLO gates (works for http/ws/grpc/db metrics).",
          insertText:
            "after:\n  - name: ${1:slo gate}\n    use: std/thresholds@v1\n    with:\n      ${2:db_query_duration}: [\"${3:p95<500}\"]\n      ${4:db_query_failed}: [\"${5:rate<0.05}\"]",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "allow_file_actions",
          kind: kind.Property,
          documentation:
            "Allow filesystem steps (std/file-read@v1, std/file-write@v1, multipart file parts), confined to the agent's FS root.",
          insertText: "allow_file_actions: ${1|true,false|}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "allow_process_actions",
          kind: kind.Property,
          documentation:
            "Allow process steps (std/child_process@v1, std/kill_process@v1).",
          insertText: "allow_process_actions: ${1|true,false|}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "report (during-run)",
          kind: kind.Property,
          documentation:
            "During-run metrics streaming: cumulative metric snapshots (quantiles, counters, GPU gauges) ship to the platform while the run is in progress, so the run page updates live instead of only at the end. Batching is CPU-gated — above max_cpu_percent of host CPU the shipper holds batches and queues snapshots (never drops them) instead of stealing cycles from the VUs, then ships everything in order on recovery.",
          insertText:
            "report:\n  during_run: ${1|true,false|}\n  interval_ms: ${2:5000}\n  batch_size: ${3:500}\n  max_cpu_percent: ${4:90}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "report (minimal)",
          kind: kind.Snippet,
          documentation:
            "During-run metrics streaming with defaults (5s cadence, CPU-gated batching).",
          insertText: "report:\n  during_run: true",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "import",
          kind: kind.Property,
          documentation:
            "Inherit a base document (deep-merge: objects merge, scalars/arrays here win). " +
            "A relative path, an http(s):// URL, or a git source — remote imports need the " +
            "runner's --allow-remote-import flag; a document cannot enable the network itself.",
          insertText: "import: ${1:../shared/_base.yaml}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "import (git ref)",
          kind: kind.Snippet,
          documentation:
            "Import a file from any git remote at a pinned ref (tag/branch/SHA). " +
            "Tags and SHAs cache forever; branches revalidate after a short TTL. " +
            "Requires --allow-remote-import on the runner.",
          insertText:
            "import:\n  git: ${1:git@gitlab.example.com:group/repo.git}\n  ref: ${2:v1.2.0}\n  file: ${3:perf/config/_base.yaml}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "step: grpc-connect",
          kind: kind.Snippet,
          documentation:
            "std/grpc-connect@v1 — open a gRPC channel; reference it later as ${{ conn.id }}. Put in `before:` (shared) or `steps:` (per-VU).",
          insertText:
            "- name: ${1:grpc connect}\n  use: std/grpc-connect@v1\n  with:\n    url: ${2:grpcs://api.example.com:443}\n  outputs: ${3:conn}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "step: ws-connect",
          kind: kind.Snippet,
          documentation:
            "std/ws-connect@v1 — open a WebSocket; reference it later as ${{ conn.id }}. Put in `before:` (shared) or `steps:` (per-VU).",
          insertText:
            "- name: ${1:ws connect}\n  use: std/ws-connect@v1\n  with:\n    url: ${2:wss://echo.example.com}\n  outputs: ${3:conn}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "step: db-connect",
          kind: kind.Snippet,
          documentation:
            "std/db-connect@v1 — open a DB connection; reference it later as ${{ conn.id }}. Keep the DSN in `variables:` or env.",
          insertText:
            "- name: ${1:db connect}\n  use: std/db-connect@v1\n  with:\n    driver: ${2:postgres}\n    dsn: ${3:\\${{ vars.db_dsn \\}}}\n  outputs: ${4:conn}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "step: db-query",
          kind: kind.Snippet,
          documentation:
            "std/db-query@v1 — run a query on a connection from std/db-connect@v1 (${{ conn.id }}).",
          insertText:
            "- name: ${1:db query}\n  use: std/db-query@v1\n  with:\n    id: ${2:\\${{ conn.id \\}}}\n    query: ${3:SELECT 1}\n    params: [${4}]",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "step: file-read",
          kind: kind.Snippet,
          documentation:
            "std/file-read@v1 — read a file from the agent's FS root. Requires `allow_file_actions: true` in the config.",
          insertText:
            "- name: ${1:read file}\n  use: std/file-read@v1\n  with:\n    path: ${2:./payload.json}\n  outputs: ${3:file}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "step: file-write",
          kind: kind.Snippet,
          documentation:
            "std/file-write@v1 — write a file under the agent's FS root. Requires `allow_file_actions: true` in the config.",
          insertText:
            "- name: ${1:write file}\n  use: std/file-write@v1\n  with:\n    path: ${2:./out.txt}\n    content: ${3:hello}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "before (setup block)",
          kind: kind.Snippet,
          documentation:
            "Setup section — steps here run ONCE before the load starts. Connections (grpc/ws/db) usually live here; outputs are visible to steps as ${{ config.* }}.",
          insertText:
            "before:\n  - name: ${1:setup}\n    use: ${2:std/db-connect@v1}\n    with:\n      ${3:driver}: ${4:postgres}\n    outputs: ${5:conn}",
          insertTextRules: snippetRule,
          range,
        },
        {
          label: "after (teardown block)",
          kind: kind.Snippet,
          documentation:
            "Teardown section — steps here run ONCE after the load stops (cleanup, std/thresholds@v1 SLO gates).",
          insertText:
            "after:\n  - name: ${1:teardown}\n    use: ${2:std/log@v1}\n    with:\n      message: ${3:done}",
          insertTextRules: snippetRule,
          range,
        },
      ];
      const proSuggestions = getCachedProModules().flatMap((m) =>
        m.actions.map((action) => {
          const short = action.replace(/^pro\//, "").replace(/@v\d+$/, "");
          return {
            label: `step: ${short} (pro)`,
            kind: kind.Snippet,
            documentation:
              `${action} — ${m.description}` +
              (m.allowed ? "" : " Not unlocked by the current tenant plan."),
            insertText: `- name: \${1:${short}}\n  use: ${action}\n  with:\n    \${2}`,
            insertTextRules: snippetRule,
            range,
          };
        }),
      );
      return { suggestions: [...suggestions, ...proSuggestions] };
    },
  });
}
