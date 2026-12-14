# Custom reporters (WASM)

A custom reporter turns a finished run into the format your team needs: a compact text summary, a CI annotation, an internal JSON envelope, or several files at once. It runs once after the load stops and receives the same canonical `report@v1` document as the built-in JSON reporter.

Use a custom reporter for **end-of-run output**. For live Prometheus or OTLP samples, use the [streaming reporters](metrics.md#streaming-reporters-prometheus-remote-write-and-otlp). For data generated inside a step, use a [custom step](custom-steps.md) or a [value-generator library](libraries.md).

## 1. Write the reporter

The TypeScript SDK parses the report and gives you three inputs: the `report@v1` object, your `with.config` value, and `emit` for writing files.

```ts
import { defineReporter } from "@perfscale/library-sdk";

export default defineReporter({
  name: "team-summary",
  onReport(report, config, emit) {
    const steps = report.steps ?? [];
    const verdicts = report.verdicts ?? [];
    const lines = [
      `run ${report.run.run_id} (${report.run.engine}, ${report.run.duration_s}s)`,
      ...steps.map(
        (step) =>
          `${step.name}: ${step.count} calls, ${step.failed} failed, ` +
          `p95 ${(step.duration.p95 * 1000).toFixed(1)}ms`,
      ),
      ...verdicts.map(
        (verdict) =>
          `${verdict.pass ? "PASS" : "FAIL"} ${verdict.threshold} ` +
          `${verdict.expression} (observed ${verdict.observed})`,
      ),
    ];

    emit("summary.txt", lines.join("\n") + "\n");
    if ((config as { includeRaw?: boolean }).includeRaw === true) {
      emit("report.json", JSON.stringify(report, null, 2));
    }

    const failed = verdicts.filter((verdict) => !verdict.pass).length;
    return `${steps.length} steps, ${failed} failed thresholds`;
  },
});
```

Install and build the component. Node.js 24 or newer is required by the TypeScript SDK:

```sh
npm install @perfscale/library-sdk
npx perfscale-library-build --kind reporter team-summary.ts -o team-summary.wasm
```

`onReport` may return a one-line summary or nothing. Throwing an error reports a delivery failure. The reporter runs after the test outcome is already known, so a reporter error is logged and counted but **does not change the run's exit code**.

## 2. Configure the report

```yaml
# config.yaml
vus: 10
duration: 30s
report:
  reporters:
    - use: wasm:./team-summary.wasm
      with:
        output: ./artifacts/perfscale
        config:
          includeRaw: true
```

Run the same scenario as usual:

```sh
perfscale lint test.yaml config.yaml
perfscale run -f test.yaml -c config.yaml
cat artifacts/perfscale/summary.txt
```

| Parameter | Meaning |
|---|---|
| `use` | `wasm:` followed by the component path, relative to the declaring YAML file |
| `with.output` | Output directory; default `./perfscale-report-<module>` |
| `with.config` | Any JSON value passed unchanged to `onReport`; default `{}` |

You can list a WASM reporter next to built-in JSON, JUnit, HTML, and streaming reporters. Each reporter has its own configuration and output directory.

## 3. Understand `report@v1`

The document describes the whole run rather than one HTTP response:

- `schemaVersion` is `report@v1`;
- `run` contains `run_id`, engine, timings, duration, and labels;
- `steps` contains per-step count, rate, failures, and duration quantiles **in seconds**;
- `verdicts` contains threshold expressions, observed values, and pass/fail results;
- `metrics` describes registered metric families and their recorded values.

Multiply duration quantiles by 1000 for milliseconds. Do not parse the human-oriented terminal summary when the canonical document is available.

## Output safety

A reporter receives no general WASI filesystem or network access. Every file goes through `emit(name, contents)` into `with.output`:

- absolute paths are rejected;
- `..`, empty, and `.` path components are rejected;
- backslash traversal is rejected;
- missing parent directories are created by the host.

`emit("nested/summary.txt", text)` is valid. `emit("../secret", text)` fails. This confinement lets you run third-party reporters without giving them arbitrary host-file writes.

## Test without WASM

The SDK includes a host-side harness. `testReport` returns the summary and a map of emitted files, so you can test formatting without compiling or starting a load run.

```ts
import assert from "node:assert/strict";
import { testReport, type ReportV1 } from "@perfscale/library-sdk";
import reporter from "./team-summary.ts";

const report = {
  schemaVersion: "report@v1",
  run: { run_id: "smoke-1", engine: "native", duration_s: 1 },
  steps: [],
  verdicts: [],
} as ReportV1;

const { summary, files } = testReport(reporter, report, { includeRaw: true });
assert.match(summary, /0 steps/);
assert.ok(files["summary.txt"].includes("smoke-1"));
assert.ok(files["report.json"]);
```

Run your language's normal tests, then verify the actual component with `perfscale lint` and a short run. For a complete reporter fixture, see [`examples/summary`](https://github.com/Perfscale/sdk-libraries/tree/main/ts/examples/summary) in the SDK repository and the Rust reporter example in the perfscale repository.

## Choosing built-in or custom

| Need | Choice |
|---|---|
| Canonical machine-readable report | `std/report/json@v1` |
| CI test cases and threshold failures | `std/report/junit@v1` |
| Offline human-readable dashboard | `std/report/html@v1` |
| Prometheus or OpenTelemetry during the run | `std/report/prometheus-rw@v1`, `std/report/otel@v1` |
| Your own text/JSON layout or several derived files | `wasm:./your-reporter.wasm` |

WASM reporters are native-only; they are not available in the WebAssembly engine builds. See [WebAssembly targets and limits](../wasm.md).
