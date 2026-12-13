# RFC 011: Step debugger — `perfscale debug` over the Debug Adapter Protocol

- **Status**: Draft
- **Author**: Perfscale Team
- **Created**: 2026-12-12
- **Requires**: none
- **Related**: RFC 003 (composite step) — nested steps need step-into;
  RFC 004 (setup and teardown) — the debugger walks those lists too;
  RFC 009 (custom SDK steps) — wasm actions are opaque to step-into

## Summary

A `perfscale debug` command that runs one virtual user through one iteration
of a test **one step at a time**, pausing before each step and showing what
the step is about to send and what it got back: the interpolated `with:`,
the request and response, `check:` results, `outputs:` and the variables in
scope. The command speaks the
[Debug Adapter Protocol](https://microsoft.github.io/debug-adapter-protocol/)
(DAP) on stdio, so one adapter serves every editor; thin extensions for
VS Code, Zed and JetBrains IDEs only launch it. A new meta step,
`std/debug@v1`, is a breakpoint written in the test itself (the YAML
equivalent of JavaScript's `debugger;`): it pauses `perfscale debug` and is a
no-op everywhere else. `perfscale debug --agents` exposes the same session
to AI coding agents (Claude Code, Codex, …) as MCP tools, so an agent can
reproduce a failing step, inspect it and fix the YAML on its own. An interactive
terminal prompt covers users with no editor.

## Motivation

Today a failing test is debugged by re-running it and reading logs:

- `http_debug` prints failed requests, but only failed ones, only for HTTP,
  and only after the step ran.
- `${...}` interpolation is invisible: a wrong JSON path in `outputs:` or a
  typo in a variable name shows up as an empty string three steps later.
- `condition:` skips are silent by design (`execute_step` returns without
  output), which is right under load and confusing while authoring.
- Every re-run starts the whole scenario: setup, VUs, arrival stages.

Authoring and fixing a scenario is where users first meet perfscale. k6 has
no step debugger; JMeter's GUI "View Results Tree" is the closest thing and
is a frequently cited reason teams stay on JMeter. A debugger in the editor
the YAML is already open in is a differentiator, not parity.

## Goals

- Pause **before** every step of `setup`, `steps` and `teardown`; continue,
  step over, step into (composite/library steps), step out.
- Line breakpoints on a step in the YAML file, plus conditional breakpoints
  (`${status} != 200`) using the existing `condition:` evaluator.
- Debug sessions are never cut short by perfscale itself: always 1 VU and
  1 iteration, every timeout infinite (`--keep-timeouts` to opt out).
- Break without setting anything up: `--break-on-start` stops before the
  first step, `--break-on-fail` on the first failure, and a `std/debug@v1`
  step stops exactly where it is written — useful in a terminal, in CI, and
  in editors without breakpoint UI.
- At a pause, inspect: the step's raw and **interpolated** `with:`; after it
  runs, its output value, HTTP request/response (status, headers, body,
  timings), `check:` pass/fail per assertion, `outputs:` extraction result.
- Variables view: run variables, VU variables, previous steps' outputs,
  `__last__`; secrets masked exactly as in log lines (`ctx.secrets`).
- Evaluate an expression in the paused context (`${...}` / condition syntax)
  from the editor's debug console.
- One DAP adapter in the CLI; editor extensions contain no engine logic.
- AI coding agents drive the same debugger through MCP (`--agents`), with
  outputs sized for a model's context and secrets always masked.
- **Zero cost when not debugging**: no new branches, allocations or atomics
  on the `run` hot path.

## Non-goals

- Debugging under load. `debug` is always 1 VU, 1 iteration, no arrival
  stages, no thresholds gating, no remote/platform agents.
- Stepping *inside* an action (a single HTTP exchange, a gRPC stream, a wasm
  library call). An action is atomic; its inputs and outputs are visible.
- Editing a paused step's `with:` and re-sending (a likely v2, see Open
  questions).
- Debugging `--k6`, `--jmeter`, `--locust` wrapped scripts — those engines
  run their own code.
- Time-travel / reverse stepping.

## Detailed design

### CLI

```
perfscale debug -f test.yaml [-c config.yaml] [--dap | --agents]
                [--break-on-start] [--break-on-fail]
```

- Without `--dap`: interactive terminal prompt
  (`[n]ext [s]tep-into [c]ontinue [p]rint <expr> [q]uit`), printing the same
  panels the editor shows. Useful over SSH and in CI repro.
- With `--dap`: DAP over stdin/stdout; all human output goes to DAP `output`
  events, never to stdout (which would corrupt the protocol stream).
- `--break-on-start`: pause before the first step that will run (the first
  `setup` step, else the first `steps` entry) even when no breakpoint is set,
  so a session never runs to completion before the user can look. In DAP
  mode it is the default for `stopOnEntry` (see below); the launch argument
  overrides it.
- `--break-on-fail`: pause after any step whose action fails or whose
  `check:` fails, even without a breakpoint — the "why is this red" mode.
- Without any breakpoint, `std/debug@v1` step or `--break-on-*` flag the
  terminal mode still pauses at the first step and says why — a debugger that
  just runs the test is `perfscale run` with extra steps.
- The config is loaded as for `run`, then **always** overridden — none of
  this is configurable, because each one breaks interactive debugging:
  - `vus: 1`, `iterations: 1` — one VU to follow, one pass through the steps;
    `stages:` and `arrival:` are removed;
  - **every timeout is infinite**: the run `duration`, the per-step / per-
    request `timeout` (HTTP, gRPC, WebSocket, DB, pub/sub, LLM steps), the
    `setup` / `teardown` deadlines and `wait_until` limits. A user reading a
    response for ten minutes must not come back to a timed-out step or a run
    that ended on its own. A hung target is ended by the user (pause /
    terminate), not by a clock;
  - thresholds are evaluated and reported but never abort or fail the run.
  The overrides are printed at start (`debug: vus=1, iterations=1, timeouts=∞`)
  so nothing is silently different. `--keep-timeouts` restores the configured
  per-step timeouts for the one case that needs them: debugging a timeout.

### Engine: a separate driver, not a flag in the hot loop

`run_steps` (`crates/perfscale-core/src/step/runner.rs:129`) and
`execute_step` (`runner.rs:2262`) are tuned for throughput (`step_static`,
`lean_output`, sharded metrics). The debugger must not touch them.

Instead, `execute_step` is split at its natural seam:

1. **prepare** — condition evaluation, `step_params`, interpolation of
   `with:`;
2. **act** — `execute_action`;
3. **settle** — metrics, `check:`, `outputs:`, `__last__`.

`run_steps` keeps calling the three in a row (inlined, so the release build
is byte-for-byte the same work). A new `debug_steps` driver calls them with a
`DebugHook` between phases:

```rust
pub trait DebugHook {
    /// Before `prepare`. Returning `Pause` suspends until a DAP command.
    async fn before_step(&mut self, at: &StepRef, ctx: &Context) -> Resume;
    /// After `act` + `settle`, with everything the step produced.
    async fn after_step(&mut self, at: &StepRef, report: &StepReport, ctx: &Context) -> Resume;
}

pub enum Resume { Continue, StepOver, StepInto, StepOut, Abort }
```

`StepReport` carries the interpolated params, the action output value,
the optional `HttpSample` plus captured request/response, per-assertion
check results and extracted outputs. Capturing bodies happens only in the
debug driver (it forces `lean_output = false` and enables full capture), so
`run` never pays for it.

`StepRef` identifies a step by **path**, the same JSON-pointer style the
linter already uses for `LintIssue.location` (`/steps/2`,
`/setup/0`, `/steps/1/steps/0` for composites). DAP stack frames are built
from this path: frame 0 is the current step, outer frames are the
composite/list containing it.

### The `std/debug@v1` meta step

A breakpoint that lives in the test file, versioned with it, and works in
every client — the terminal prompt, any DAP editor, CI logs:

```yaml
steps:
  - name: login
    use: std/http@v1
    with: { url: "${BASE}/login", method: POST, body: { user: demo } }
    outputs: login

  - use: std/debug@v1              # pause here in `perfscale debug`
    with:
      message: "token issued?"     # optional, shown in the stop reason
    condition: "${login.status} != 200"   # optional — the usual step condition

  - name: orders
    use: std/http@v1
    with: { url: "${BASE}/orders", headers: { Authorization: "Bearer ${login.body.token}" } }
```

Semantics:

- **Meta step**: it performs no action, emits no metrics, never fails, does
  not touch `__last__` and has no `outputs:` / `check:` (lint rejects them).
  The standard step fields `name:` and `condition:` work as for any step, so
  a conditional pause needs no new syntax.
- **`perfscale debug`**: when reached (and its `condition:` holds), it stops
  like a breakpoint — DAP `stopped` with `reason: "breakpoint"` and
  `description: "std/debug@v1: <message>"`; the terminal prompt prints the
  message. Stepping onto it with `next` stops there too.
- **`perfscale run`, `serve`, agents, the platform**: **removed at load**,
  before VUs start — the step list the hot loop iterates does not contain it,
  so it costs nothing per iteration (not even a no-op dispatch). A run prints
  one line, `ignoring N std/debug@v1 step(s) (use perfscale debug)`, so a
  forgotten pause is visible.
- **Lint**: `perfscale lint` warns (not errors) on `std/debug@v1` in a test
  file, with `--deny-debug-steps` to make it an error for CI — the
  equivalent of a "no `debugger;` in main" lint rule.
- **WASM / platform runner**: accepted and stripped like in `run`; the
  platform editor may later surface it as a breakpoint in its own debugger.

### Agent mode (`--agents`)

Coding agents are now a common way tests get written and fixed, and an agent
debugging a test today can only re-run it and grep logs. `--agents` serves
the debug session as an **MCP server over stdio** — the protocol Claude
Code, Codex and other agents already speak, and the one `perfscale
init-agents` already writes configs for. It is a third front end over the
same `debug_steps` driver and `DebugHook` as the terminal and DAP modes: no
second engine.

```
perfscale debug --agents            # MCP server on stdio; the test is chosen per session
```

Tools (v1):

| Tool | Does |
|---|---|
| `debug_start` | `{ test, config?, break_on_start?, break_on_fail?, breakpoints? }` → session id; runs until the first stop |
| `debug_breakpoints` | Set / clear breakpoints by step path (`/steps/2`) or by step `name`, optional condition |
| `debug_continue` / `debug_step` | `continue`, `next`, `into`, `out` → the next stop (reason, step path, `StepReport` summary) |
| `debug_inspect` | The paused step: raw and interpolated `with:`, request, response status/headers, check results, outputs |
| `debug_body` | A response or request body by range (`offset`, `limit`), so large bodies are fetched only when needed |
| `debug_eval` | Evaluate a `${…}` / condition expression in the paused context |
| `debug_variables` | Run / VU variables and previous outputs (masked) |
| `debug_stop` | Run `teardown` (unless `abort`), end the session, return the run summary |

One-shot form for agents that prefer a single command to a session:

```
perfscale debug -f test.yaml --agents --break-on-fail --report json
```

runs to the first failure (or the end) and prints one JSON document — the
failing step's path, `StepReport`, the variables in scope and the summary —
then exits. It is what an agent's "reproduce the failure" step calls first.

Agent-specific rules:

- **Context budget**: every tool result is size-capped (bodies previewed to
  a few KiB, header and variable lists truncated with a count of what was
  left out); `debug_body` pages through the rest.
- **Secrets are always masked**, with no override in agent mode — anything
  in a tool result lands in the model's context and, through it, in
  transcripts and logs.
- **The agent sees the same stops as a human**: `std/debug@v1`,
  `--break-on-*` and breakpoints all work; the stop reason and the step's
  `name` are in every result so the agent can map it back to the YAML.
- **Session lifetime**: timeouts are still infinite (see above), but an
  agent session ends when the MCP client disconnects, and an idle session is
  closed after a generous limit (default 30 min, `--agent-idle`) so an
  abandoned agent cannot hold a VU and its connections forever.
- **`perfscale init-agents`** adds the debug server to the generated MCP
  config and a short skill: "reproduce with `--break-on-fail --report json`,
  inspect, edit the YAML, re-run".

### Source positions for breakpoints

`Step` has no line numbers and `serde_yaml` 0.9 does not expose spans. DAP
breakpoints are `(file, line)`. The adapter builds a **path ↔ line map**
once per session with a position-preserving YAML parser (`saphyr` or
`yaml-rust2`, used only by `debug`, behind a cargo feature) and maps:

- breakpoint line → the step whose mapping node starts on or encloses it;
- `StepRef` → line for the editor's "current line" highlight.

Imports (`import:`, v0.10) and composite steps defined in other files get
their own map per file; `StepRef` gains a `file` field.

### DAP surface (v1)

| DAP request | Meaning |
|---|---|
| `initialize` / `launch` | `launch` arguments: `program` (test file), `config`, `breakOnFail`, `env` |
| `setBreakpoints` | Line → step mapping above; unmapped lines are reported `verified: false` with a reason |
| `configurationDone` | Run starts; pauses before the first step if `stopOnEntry` (defaults to `--break-on-start`, `true` in the editor launch snippets) |
| `threads` | One thread: `VU 1` |
| `stackTrace` | Step path frames (`teardown › cleanup`, `steps › login`) |
| `scopes` / `variables` | Scopes: *Step* (raw `with:`, interpolated `with:`), *Result* (output, request, response, checks, outputs), *Run variables*, *VU variables*, *Previous outputs* |
| `next` / `stepIn` / `stepOut` / `continue` | Map to `Resume` |
| `evaluate` | Expression in the paused `Context`, via the existing interpolation / condition evaluator |
| `disconnect` / `terminate` | Run `teardown` (unless the user disconnects with "abort"), then exit |

Events: `stopped` (`reason: breakpoint | step | entry | exception`, where
`--break-on-start` is `entry`, a `std/debug@v1` step is `breakpoint` with its
message as `description`, and a failed step under `--break-on-fail` is
`exception`), `output` (log lines,
with the same `LogTag` categories), `terminated` with the end-of-run
summary as an `output` event.

Large bodies are exposed as a `variablesReference` child with a preview, so
the editor fetches a 5 MB response only when expanded.

### Editor extensions

All three only locate the `perfscale` binary and launch `perfscale debug
--dap`; none ship engine code.

- **VS Code**: `contributes.debuggers` with type `perfscale`, a
  `launch.json` snippet, `breakpoints` for `yaml` files that look like a
  perfscale test (has top-level `steps:`), and a "Debug this test" CodeLens
  above `steps:`. Published to the Marketplace and Open VSX.
- **Zed**: Zed speaks DAP natively; the extension registers a debug adapter
  (`perfscale debug --dap`) and a task template. No UI code.
- **JetBrains**: via [LSP4IJ](https://github.com/redhat-developer/lsp4ij)'s
  DAP support — a small plugin that declares the adapter and a run
  configuration type. No custom debugger UI.

The binary is found via `perfscale.path` setting → `PATH` → the npm
`@perfscale/exe` package in the workspace; the extension checks
`perfscale --version` supports `debug` and says which version is needed if
not.

## Benefits

- One implementation, three editors; new DAP clients (Neovim `nvim-dap`,
  Helix) work with a config snippet and no new code.
- Makes interpolation and `outputs:` mistakes visible at the step that
  causes them instead of three steps later.
- Reuses what exists: the condition/interpolation evaluator, `LintIssue`
  path addressing, secret masking, log tags.
- The terminal mode doubles as a reproducible bug-report tool
  (`perfscale debug --break-on-fail` output pasted into an issue).

## Drawbacks

- A second step driver to keep in sync with `run_steps`. Mitigated by the
  prepare/act/settle split: both drivers call the same three functions, and
  a test asserts `debug_steps` with an always-`Continue` hook produces the
  same outputs and metrics as `run_steps` on the example corpus.
- A position-aware YAML parser as a new (feature-gated) dependency.
- Three extensions to publish and keep compatible with CLI versions.

## Tradeoffs

- **Separate driver vs. a `debug: bool` in `execute_step`**: a flag is less
  code but adds a branch and keeps capture state alive on the hot path the
  0.32 work optimised. Separate driver chosen.
- **DAP vs. a custom JSON protocol**: custom would be simpler for perfscale
  but needs editor UI in three ecosystems. DAP gives breakpoints, stack,
  variables and console for free.
- **Pause before vs. after**: pausing before lets the user see the
  interpolated request before it is sent (and abort a destructive call);
  the `after_step` hook shows results. Both exist; "step over" stops before
  the next step, showing the previous step's result in the *Result* scope.

## Non-obvious pitfalls

- **stdout is the protocol.** Any `println!` reachable from a step (a
  library, `std/log`) would corrupt DAP framing. In `--dap` mode the log
  channel must be the only sink and must be wired to `output` events.
- **Timeouts while paused.** Infinite timeouts (above) cover perfscale's own
  clocks, not the other side's: connection-reuse pools and servers may close
  idle keep-alive connections while the user reads a response. The first request after a
  long pause may reconnect; the *Result* scope should show connect time so
  this is not mistaken for a server regression.
- **Secrets in variables.** Masking today applies to log lines. Variables,
  evaluate results and captured headers (`Authorization`) need the same
  masking, or the debugger becomes the easiest way to leak a token into a
  screen share.
- **`condition:` skips.** The engine returns early with no trace. The debug
  driver must still report the step as `skipped` with the evaluated
  condition, or step-over appears to jump.
- **Composite and imported steps** have no line in the root file; without a
  per-file map, breakpoints inside them silently never hit.
- **`setup` outputs** are shared run-wide. Re-running a single step (v2)
  must not re-run setup implicitly.
- **Agents can send real requests.** A paused session lets an agent step
  into a `DELETE` or a payment call against whatever the config targets.
  Agent mode inherits the run's environment like a human session does; the
  skill tells agents to inspect the interpolated request (`debug_inspect`)
  before `debug_step` on non-idempotent methods, and the platform can later
  add an allow-list of hosts for agent sessions.
- **A forgotten `std/debug@v1`** must never stall a load test. Stripping it
  at load (not skipping it per iteration) guarantees that, and the one-line
  notice plus the lint warning make it visible; `--deny-debug-steps` keeps
  it out of `main` for teams that want that.
- **`--break-on-start` with `setup`**: the first step is the first `setup`
  step, which may be a slow fixture; the stop reason must name the list
  (`setup › create-user`) so the user is not surprised it is not `steps[0]`.
- **wasm libraries** run on their own executor; a pause must not hold a
  wasm call mid-flight. Pauses happen only between actions, never inside.

## Alternatives

- **Better `http_debug` + `--step` prompt only (no DAP).** Cheaper, but no
  breakpoints, no editor integration, and it stays HTTP-centric.
- **Trace export + viewer.** Run normally, write a full per-step trace (JSON),
  inspect afterwards in an editor panel. Simpler engine-wise and useful on
  its own, but you cannot stop before a destructive request or evaluate
  expressions. Worth doing later as `perfscale run --trace`, reusing
  `StepReport`.
- **Language server first.** An LSP (completion, hover docs, diagnostics from
  the linter) is valuable and shares the YAML position map, but it is a
  separate feature; this RFC keeps the map reusable for it.

## Rollout

1. **Engine split** — prepare/act/settle in `execute_step`, parity test
   against `run_steps`, bench gate: no regression in the throughput suite
   beyond noise. (~2–3 days)
2. **`perfscale debug` terminal mode** — debug driver, `DebugHook`,
   `StepReport`, `--break-on-start`, `--break-on-fail`, the `std/debug@v1`
   meta step (registry entry, strip-at-load for every other runner, lint
   warning and `--deny-debug-steps`), secret masking of captured data.
   (~3–4 days)
3. **Agent mode** — `--agents` MCP server with the v1 tools, `--report
   json` one-shot, result size caps, `perfscale init-agents` config and
   skill. (~2–3 days)
4. **DAP adapter** — `--dap`, YAML position map, breakpoints, scopes,
   evaluate; conformance tested with the DAP test client. (~4–5 days)
5. **VS Code extension** (~1–2 days), **Zed** (~1 day), **JetBrains via
   LSP4IJ** (~2–3 days).
6. Docs (EN/RU): authoring guide "Debug a test step by step", extension
   READMEs; release notes.

Steps 1–3 ship in one minor release behind no flag (the command is new);
extensions follow as they are ready.

## Open questions

1. Allow editing a paused step's interpolated `with:` and re-sending it
   (DAP `setVariable` on the *Step* scope)? Very useful for API exploration;
   needs a rule for what "re-run" means for `outputs:` already consumed.
2. Should `debug` support picking a VU-specific data row (CSV/feeder) so a
   failure seen at VU 17 can be reproduced exactly?
3. ~~Is `stopOnEntry` the default in the editor?~~ Resolved:
   `--break-on-start` maps to `stopOnEntry`, on by default in the editor
   launch snippets, off by default on the CLI (where the terminal mode pauses
   at the first step anyway when nothing else would stop it).
4. Position-aware parser: `saphyr` vs `yaml-rust2` — pick by error message
   quality and maintenance, since it also seeds a future LSP.
5. Ship the terminal mode in the platform UI (YAML workbench) as a
   "Step through" button, reusing the same `StepReport` JSON?
6. Should `std/debug@v1` accept a `capture:` list (variables to print at the
   stop) so a CI run of `perfscale debug --break-on-fail` doubles as a
   structured trace, or is the `StepReport` already enough?
7. Agent mode: should `debug_step` refuse non-idempotent methods
   (`POST`/`PUT`/`PATCH`/`DELETE`) unless the agent passes `confirm: true`,
   or is that the agent's own policy to enforce?

## Success metrics

- Throughput suite in `bench.yml` shows no regression for `perfscale (yaml)`
  after step 1 (same ±15% gate the comparison table already uses).
- Parity test: `debug_steps` with an always-continue hook matches
  `run_steps` outputs and metric counts on every file in `examples/`.
- Within two releases: the VS Code extension has a measurable install base
  and "how do I debug my test" questions in issues/support drop.
