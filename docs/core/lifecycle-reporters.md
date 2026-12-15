# Tracing reporters (WASM)

Every WASM reporter receives `onReport` once with the canonical `report@v1` document. Its `steps[]` entries contain per-step invocation/failure counts, rates, duration aggregates and optional raw samples, so summary reporters have no per-event overhead.

Lifecycle tracing is a separate opt-in for diagnostics that need exact event order. Set `trace: true` on a `perfscale:reporter@0.2.0` component to observe the run from startup to the final report. Only then does it receive every event in one component instance, with guest state preserved until `onReport`. Without `trace`, a 0.2 component behaves like a 0.1 component and receives only `onReport`.

## Event order with `trace: true`

| Event | When it fires | Main payload fields |
|---|---|---|
| `onStart` | Once, before any setup step | `run_id`, `environment`, `configuration`, `scenario` |
| `onBefore` | Once before a nonempty `before:` block | `run_id` |
| `onIteration` | Before each VU iteration | `vu_id`, `iteration` |
| `onStep` | Before every action, including setup and teardown | `phase`, `step`, `action`, `vu_id`, `iteration` |
| `onStdout` | For each stdout line produced by an action, including `std/log@v1` | `phase`, `step`, `action`, `vu_id`, `iteration`, `text` |
| `onError` | Failed action, failed check, failed setup/teardown, or failed thresholds | `phase`, `step`, `action`, `error` |
| `onAfter` | Once before a nonempty `after:` block, including setup-failure paths | `run_id` |
| `onReport` | Once at the end with the canonical report | `report@v1`, `with.config`, `emit` |

A setup step appears after `onBefore`; a teardown step appears after `onAfter`. `onReport` is always the last lifecycle event delivered to that reporter.

`onStart.environment` includes OS and architecture. Environment-variable values are marked as masked rather than exposed. Configuration and scenario describe the executable YAML model, not free-form log text.

## One run, event by event

Suppose the config has one setup step, one HTTP step, and one teardown step. The host calls the reporter in this order:

```text
onStart                 → configuration + scenario
onBefore                → setup is about to start
onStep (phase=before)   → setup action
onIteration             → VU 1 starts iteration 1
onStep (phase=step)     → HTTP action
onStdout (phase=step)   → only when the action writes stdout
onError (phase=check)   → only if the inline check failed
onIteration             → VU 1 starts iteration 2
onStep (phase=step)     → HTTP action again
onAfter                 → teardown is about to start
onStep (phase=after)    → teardown action
onReport                → final report@v1
```

If a threshold fails, `onError (phase=thresholds)` follows the final metrics evaluation and precedes `onReport`. An action error and an inline-check error are separate events. `onBefore` and `onAfter` are skipped entirely when their YAML blocks are empty. `onError` is not a replacement for `onReport`: a failed run still produces the final document.

Payloads are structured JSON values; `onStdout.text` contains the original masked log line:

- `onStart`: run identity, environment, full load configuration, and scenario steps/before/after;
- `onBefore` / `onAfter`: only `run_id`;
- `onIteration`: `vu_id` and the 1-based `iteration`;
- `onStep`: lifecycle `phase`, `step` name, `action` ID, and, for VU steps, `vu_id` and `iteration`;
- `onStdout`: the same action context plus masked `text`. It captures action stdout, not engine summaries or stderr. The usual `quiet` filtering applies, and the normal console line is still emitted;
- `onError`: the same step context plus `error`, which can be a string or a structured JSON value.

The host serializes calls from concurrent VUs through the reporter's dedicated worker. A reporter never observes two simultaneous callbacks on one instance. Events are typed on the VU hot path, batched per iteration, and serialized to JSON by the worker. Up to four shard queues hold 8192 events in total, so a slow reporter does not backpressure VUs: when full, the oldest batch is dropped. `onReport` flushes every shard before running, and the host logs the dropped-event count.

## TypeScript example

Declare only the hooks you need; `onReport` remains required. The build selects the lifecycle world automatically when it finds lifecycle hooks.

```ts
import { defineReporter, type LifecycleReporterDefinition } from "@perfscale/library-sdk";

const events: string[] = [];

export default defineReporter({
  onStart(event) {
    events.push(`start ${event.run_id}: ${event.configuration.vus ?? "staged"}`);
  },
  onBefore() {
    events.push("before");
  },
  onIteration(event) {
    events.push(`iteration ${event.iteration}`);
  },
  onStep(event) {
    events.push(`step ${event.step} (${event.phase})`);
  },
  onStdout(event) {
    events.push(`stdout ${event.step}: ${event.text}`);
  },
  onError(event) {
    events.push(`error ${event.phase}`);
  },
  onAfter() {
    events.push("after");
  },
  onReport(report, _config, emit) {
    events.push(`report ${report.run.run_id}`);
    emit("events.txt", events.join("\n") + "\n");
    return `${events.length} events`;
  },
} as LifecycleReporterDefinition);
```

Build and run:

```sh
npx perfscale-library-build --kind reporter lifecycle.ts -o lifecycle.wasm
perfscale run -f test.yaml -c config.yaml
```

```yaml
# config.yaml
report:
  reporters:
    - use: wasm:./lifecycle.wasm
      trace: true
      with:
        output: ./artifacts/lifecycle
```

## Rust and Go

Use `wit/reporter-lifecycle/reporter.wit` with the `perfscale-lifecycle-reporter` world. Implement `reporter.on-report` plus the seven `lifecycle` methods. Rust uses `wit-bindgen`; Go uses `wit-bindgen-go` and `cm.Result`. The generated methods use snake case in Rust (`on_start`, `on_before`, …) and camel case in Go (`OnStart`, `OnBefore`, …).

The complete Rust fixture is [`crates/perfscale-library-sdk/examples/lifecycle-reporter`](https://github.com/Perfscale/perfscale/tree/main/crates/perfscale-library-sdk/examples/lifecycle-reporter).

## Property, fuzz, and mutation coverage

The lifecycle host tests generate deterministic event sequences and payloads: ordering and final-report invariants hold for every sequence. Unknown event names and malformed inputs return errors without panicking. The TypeScript SDK applies the same checks to its WIT glue, including malformed JSON and hook exceptions. Stryker mutation coverage for `src/lifecycle.ts` is 100%; the Rust host file is part of the `cargo mutants` CI matrix. These tests complement, rather than replace, the native runner integration test.

## State and errors

One component instance serves all events for one run. A reporter can count iterations, accumulate failed steps, and use that state in `onReport`. Events from concurrent VUs are serialized by the host. Reporter failures are logged but do not change the test's exit code. A failed action or threshold is an `onError` input, not a reporter failure.

`emit` is available during `onReport` and writes only traversal-safe relative paths under `with.output`. Lifecycle events carry structured data, not secret environment values. Do not print authorization headers or resolved secret outputs into event files.
