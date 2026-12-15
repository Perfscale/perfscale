# YAML reference

Two files drive a native run: the **test definition** (`-f`) describes *what*
to do; the **config** (`-c`) describes *how much load* to apply.

Both are validated against JSON Schemas before execution — errors point at
the offending field path, not a raw parser dump. The schemas live in
[`schema/`](../schema/) and can drive editor autocomplete via a modeline:

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/Perfscale/perfscale/main/schema/test.schema.json
```

## Test definition (`-f test.yaml`)

A single `steps` array. Each virtual user (VU) executes the whole list in a
loop until the configured duration expires. An optional top-level `import:`
inherits a base document — see
[Composing documents](#composing-documents-import). An optional top-level
`libraries:` declares value-generator libraries for `${alias.fn(...)}`
tokens — see [Libraries](#libraries-libraries).

```yaml
steps:
  - name: login                     # optional label used in log output
    use: std/http@v1                # required — action ID
    with:                           # action parameters (see below)
      method: POST
      url: https://api.example.com/login
      body:
        user: demo
    check:                          # optional inline assertions
      status: 200
      duration_ms_lt: 500
    outputs: login                  # optional — store output for later steps
```

### Step fields

| Field | Required | Description |
|---|---|---|
| `use` | yes | Action ID: `std/http@v1`, `std/graphql@v1`, `std/tcp@v1`, `std/udp@v1`, `std/tcp-connect@v1`, `std/tcp-send@v1`, `std/tcp-exchange@v1`, `std/tcp-recv@v1`, `std/tcp-close@v1`, `std/udp-connect@v1`, `std/udp-send@v1`, `std/udp-exchange@v1`, `std/udp-recv@v1`, `std/udp-close@v1`, `std/pubsub@v1`, `std/llm@v1`, `std/ws@v1`, `std/ws-connect@v1`, `std/ws-send@v1`, `std/ws-recv@v1`, `std/ws-ping@v1`, `std/ws-close@v1`, `std/grpc@v1`, `std/grpc-connect@v1`, `std/grpc-call@v1`, `std/grpc-stream-open@v1`, `std/grpc-stream-send@v1`, `std/grpc-stream-recv@v1`, `std/grpc-stream-close@v1`, `std/db-connect@v1`, `std/db-query@v1`, `std/db-tx-begin@v1`, `std/db-tx-commit@v1`, `std/db-tx-rollback@v1`, `std/db-close@v1`, `std/db-tpcab-init@v1`, `std/db-tpcab@v1`, `std/check@v1`, `std/random@v1`, `std/sleep@v1`, `std/log@v1`, `std/file-read@v1`, `std/read-json@v1`, `std/pick@v1`, `std/file-write@v1`, `std/child_process@v1`, `std/kill_process@v1`, `std/thresholds@v1`, `std/set_shared_variable@v1`, `std/get_shared_variable@v1` (short aliases `http`, `graphql`, `tcp`, `udp`, `tcp-connect`, `tcp-send`, `tcp-exchange`, `tcp-recv`, `tcp-close`, `udp-connect`, `udp-send`, `udp-exchange`, `udp-recv`, `udp-close`, `pubsub`, `llm`, `ws`, `ws-connect`, `ws-send`, `ws-recv`, `ws-ping`, `ws-close`, `grpc`, `grpc-connect`, `grpc-call`, `grpc-stream-open`, `grpc-stream-send`, `grpc-stream-recv`, `grpc-stream-close`, `db-connect`, `db-query`, `db-tx-begin`, `db-tx-commit`, `db-tx-rollback`, `db-close`, `db-tpcab-init`, `db-tpcab`, `check`, `random`, `sleep`, `log`, `file-read`, `read-json`, `pick`, `file-write`, `child_process`, `kill_process`, `thresholds`, `set_shared_variable`, `get_shared_variable` also work). `uses:` is accepted as an alias for `use:` |
| `name` | no | Human-readable label shown in log lines |
| `with` | no | Action parameters — see [Actions](core/actions.md) |
| `check` | no | Assertions on this step's output — same keys as `std/check@v1` |
| `outputs` | no | Variable name to store the step output under |
| `severity` | no | `std/thresholds@v1` only: what a violated gate becomes — `fail` (default; the run exits non-zero), `warn`, or `info` |
| `message` | no | `std/thresholds@v1` only: custom label appended to the violation summary (interpolated) |
| `abort_on_fail` | no | `std/thresholds@v1` `after:` steps only (default `false`): k6-style mid-run abort — while the VUs run, a monitor re-evaluates the gate against the metrics collected so far every 250ms, and a violated `severity: fail` gate stops all load early (between steps; `after:` teardown, reporters and the summary still run). See [Threshold abort and failure diagnostics](#threshold-abort-and-failure-diagnostics) |
| `http_debug` | no | Only with `abort_on_fail: true` on an `after:` `std/thresholds@v1` step: `error` (currently the only mode) logs one masked `http_debug: {…}` JSON line per failed step action and per failed `check:` during the VU phase — VU id, iteration, interpolated request params (payload included) and the response output (body included). Successful requests/checks emit nothing |
| `labels` | no | Step-level metric labels (scalars; `${{ inputs.* }}` / `${{ env.* }}` interpolated once before the run): stamped on every metric series the step emits for the streaming reporters, with merge priority step > reporter > run. `run_id` and `worker` are reserved (engine-set) |
| `if` / `when` | no | Run the step only when the condition holds — see [Conditional steps](#conditional-steps-if--when) |

### Conditional steps (`if:` / `when:`)

`if:` and `when:` are equivalent aliases; declaring both on one step is a
parse error. The step is skipped unless its condition holds. `${{ … }}`
placeholders and `${…}` generator tokens expand first; the result is a
comparison (`==`, `!=`, `<`, `<=`, `>`, `>=` — numeric when both sides are
numbers, string otherwise; quote literals with `'…'` if you like) or a bare
value, false when empty, `false`, `0` or `null`. Clauses combine with `&&`
and `||` (`&&` binds tighter, no parentheses). A skipped step produces no
output, records no metrics and leaves `__last__` untouched.

```yaml
steps:
  - use: std/random@v1
    when: "${{ __iter__ }} == 0"
    with: { type: float, min: 0, max: 5 }
    outputs: startup_delay
  - use: std/sleep@v1
    when: "${{ __iter__ }} == 0"                 # first iteration only
    with: { seconds: "${{ startup_delay }}" }
  - use: std/http@v1
    with: { url: "https://api.example.com/feed" }
    outputs: feed
  - use: std/random@v1
    with: { type: float, min: 0, max: 1 }
    outputs: like_roll
  - use: std/http@v1
    when: "${{ feed.status }} == 200 && ${{ like_roll }} < 0.15"
    with: { method: POST, url: "https://api.example.com/like" }
```

### Variables (`${{ ... }}`)

Steps pass data to later steps through GitHub-Actions-style placeholders.
A step stores its output under the name given by `outputs:`; any **string
value** in a later step's `with:` or `check:` can then reference it:

| Expression | Resolves to |
|---|---|
| `${{ name }}` | The whole stored output, stringified |
| `${{ name.field }}` | One field of a stored object (e.g. `.status`, `.body`, `.duration_ms`) |
| `${{ name.a.b }}` | Nested path — one JSON level per `.`, e.g. `${{ resp.headers.x-request-id }}` |
| `${{ name.arr.0 }}` / `${{ name.arr[0] }}` | Array indexing — a numeric segment indexes an array; dot and bracket syntax are interchangeable |
| `${{ name.body.a[0].b }}` | A path that continues past a *string* leaf parses it as JSON on demand — e.g. an HTTP `body` — and walks into the document |
| `${{ __last__ }}` / `${{ __last__.field }}` | The immediately preceding step's output — always available, no `outputs:` needed |
| `${{ config.<name>.<field> }}` | Output of a config-file `before:` setup step (see [Config](#config--c-configyaml)) |
| `${{ vars.<key> }}` | A static value from the config file's `variables:` block |
| `${{ inputs.<name> }}` | A resolved typed input from the config file's `inputs:` block (see [Typed inputs](#typed-inputs-inputs)) |
| `${{ env.NAME }}` | Process environment variable `NAME` — for secrets (`api_key`, tokens, DSNs) that must not live in the YAML |
| `${{ __vu__ }}` / `${{ __iter__ }}` | This VU's 1-based id and its 0-based iteration (k6's `__VU` / `__ITER`). A stored output of the same name wins |

For `std/http@v1` the stored output is
`{ "status": <int>, "body": <string>, "duration_ms": <float>, "headers": <object> }`
— header names lowercase, so a session/token header from response 1 can flow
into request 2:

```yaml
steps:
  - use: std/http@v1
    with: { url: "https://api.example.com/first" }
    outputs: r1
  - use: std/http@v1
    with:
      url: "https://api.example.com/second"
      headers:
        x-session: "${{ r1.headers.x-session }}"
```

```yaml
steps:
  - name: login
    use: std/http@v1
    with:
      method: POST
      url: "https://api.example.com/token"
      body: { user: demo }
    outputs: auth                          # ← stored as `auth`

  - name: fetch profile
    use: std/http@v1
    with:
      url: "https://api.example.com/me"
      headers:
        authorization: "Bearer ${{ auth.body }}"   # nested values work
    check:
      body_contains: "${{ auth.body }}"            # check values too

  - use: std/log@v1
    with:
      message: "login took ${{ auth.duration_ms }}ms → ${{ auth.status }}"
```

Rules and edge cases:

- Placeholders work in string values at **any depth** of `with`/`check` —
  nested objects (headers), array elements, bodies. Keys are never
  interpolated.
- Whitespace inside the braces is ignored: `${{auth.status}}` ≡
  `${{ auth.status }}`.
- A **missing variable or field resolves to an empty string** — the run does
  not fail. Gate on the value with `check:` when absence should be an error.
  **Exception:** `${{ env.NAME }}` with `NAME` unset **fails the step** with
  `env var 'NAME' is not set` before the action runs — a silently empty
  `api_key` would surface as a confusing 401 from the API instead.
- `${{ env.NAME }}` reads the process environment of the `perfscale` run
  (everything after `env.` is the variable name). `env` is a reserved
  prefix: a stored output literally named `env` is shadowed by it. Resolved
  values are substituted into step parameters only — the engine never
  writes them to logs or summaries itself. It also records every resolved
  `env.*` value into a run-scoped registry and **masks it in the run log**:
  values of 4+ characters are replaced with `***` wherever they occur
  (inside URLs and DSNs too), shorter values only as whole tokens — so a
  secret that slips into a request URL or a `std/log@v1` message still
  cannot leak into the output. This is why `env.*` is the right channel
  for secrets.
- Path segments descend one JSON object level per `.` — header names with
  dots in them cannot be addressed (rare; everything else works).
- A numeric segment indexes an array (`${{ resp.items.0 }}`), and a string
  that holds JSON — an HTTP `body` — is parsed when the path continues past
  it: `${{ feed.body.posts.0.id }}` reads straight into the response.
- Placeholders are resolved per virtual user, per iteration — each VU sees
  the outputs of its own step chain, never another VU's.
- Steps without any `${{` are executed as-is: the engine skips the
  interpolation pass entirely, so plain steps pay zero overhead for this
  feature.
- YAML quoting: both plain (`Bearer ${{ auth.body }}`) and quoted
  (`"${{ auth.body }}"`) scalars work; quote when the value starts with a
  character YAML treats specially (`{`, `[`, `*`, …).

## Config (`-c config.yaml`)

```yaml
vus: 10          # virtual users, default 1
duration: 5m     # "30s", "500ms", "1.5s", "1m", "5m30s", "1h" — default "1m"

report:          # optional — serve forwarding + end-of-run reports
  url: http://localhost:7999
  during_run: true      # also stream cumulative snapshots while running
  labels:               # run labels stamped on the report's run identity
    testid: smoke
  reporters:            # end-of-run reports (report@v1) — step-style use:/with:
    - use: std/report/json@v1
      with: { path: report.json }
    - use: std/report/junit@v1
      with: { path: junit.xml }
    - use: std/report/html@v1      # self-contained dark HTML page, offline-friendly
      with: { path: report.html }
    - use: std/report/json@v1
      with:
        url: https://collector.example.com/reports   # HTTP push
        headers: { Authorization: "Bearer ${REPORT_TOKEN}" }  # ${VAR} resolved host-side, never logged
        max_samples: 10000    # raw per-step samples to include (default 100000, 0 disables)
    - use: wasm:./reporters/summary.wasm   # onReport only (0.1 and 0.2 components)
      with:
        output: ./reports      # where the guest's emit-file writes land (default ./perfscale-report-<module>)
        config: { style: short }  # free-form, handed to the guest verbatim
    - use: std/report/prometheus-rw@v1     # streaming: Prometheus remote write
      during_run: true          # engine-owned keys sit next to use:
      interval_ms: 5000
      labels: { env: staging }  # reporter labels (step > reporter > run)
      max_series: 10000         # cardinality guard (default 10000)
      with:
        url: http://alloy:8429/api/v1/metrics/write
        histogram: classic      # classic (_bucket{le}) | native
        retry: { max_attempts: 5, backoff: 1s..30s }
        max_pending: 24         # bounded queue; overflow drops the OLDEST snapshot
        final_timeout: 30s      # bound on the synchronous final flush
    - use: std/report/otel@v1             # streaming: OTLP/gRPC collector
      during_run: true
      with: { endpoint: http://otel-collector:4317 }
    - use: std/report/serve@v1            # streaming: a perfscale serve target
      during_run: true
      with: { url: http://localhost:7999 }

gpu:             # optional — GPU metrics during the run (native engine)
  enabled: true
  interval_ms: 1000
  source: nvidia-smi
```

| Field | Default | Description |
|---|---|---|
| `vus` | `1` | Concurrent virtual users (fixed profile) |
| `duration` | `1m` | Wall-clock run length; bare numbers are seconds; sub-second values (`"500ms"`, `"1.5s"`) are honored by the native engine |
| `stages` | — | Ramping-VU profile (k6-style): list of `{ duration, target }` stages. Overrides `vus`/`duration`; mutually exclusive with `arrival`. Native engine only |
| `arrival` | — | Arrival-rate profile (open model): `{ max_vus, pre_allocated_vus?, co_correct?, stages: [{ duration, rate }] }` — hold an iterations/sec rate. Mutually exclusive with `stages`. Native engine only |
| `report.url` | — | A `perfscale serve` base URL; the CLI `--report` flag overrides it |
| `report.during_run` | `false` | Also stream cumulative metric snapshots during the run (batched POSTs to `<url>/api/v1/metrics`), not just the summary at the end — see [During-run metrics](core/metrics.md#during-run-metrics-reportduring_run). Native engine only |
| `report.interval_ms` | `5000` | During-run snapshot/flush interval, milliseconds (min 100) |
| `report.batch_size` | `500` | Flush a batch once it holds this many samples |
| `report.max_cpu_percent` | `90` | CPU gate (serve streaming): while host CPU% ≥ this, delivery pauses and snapshots pile into the bounded queue (drop-oldest past `max_pending`); `0` disables; inert off-Linux |
| `report.max_ram_percent` | `0` | RAM gate: pause delivery while host memory utilization% ≥ this; `0` disables |
| `report.max_disk_percent` | `0` | Disk gate: pause delivery while utilization% of the filesystem containing the working directory ≥ this; `0` disables |
| `report.max_network_mbps` | `0` | Network gate: pause delivery while combined host receive/transmit throughput in decimal Mbit/s ≥ this; `0` disables |
| `report.max_pending` | `24` | Bounded backlog for the legacy serve stream: overflow drops the OLDEST snapshot/batch and counts it in `perfscale_report_dropped_snapshots_total` (values are cumulative — the next snapshot restores them) |
| `report.labels` | — | Run labels (key → value) stamped on the `report@v1` run identity |
| `report.reporters` | — | Reporters: `[{ use, during_run?, trace?, interval_ms?, labels?, max_series?, max_samples?, with }]`. `trace: true` is the WASM-only opt-in to [lifecycle tracing](core/lifecycle-reporters.md); by default every WASM component receives only `onReport` with per-step `report@v1.steps[]` aggregates. The engine keys sit next to `use:`: `during_run` opts a streaming reporter into during-run export (final-only reporters reject it), `interval_ms` overrides the snapshot interval per reporter, `labels` are reporter-level labels, `max_series` (default 10000) caps output series (overflow counted in `perfscale_report_dropped_series_total{reporter}`), `max_samples` caps raw per-step samples (moved out of `with:`; the legacy `with.max_samples` still reads). Streaming built-ins: `std/report/serve@v1` (the `report.url` path as a reporter), `std/report/prometheus-rw@v1` (`with.url`, `with.histogram: classic\|native`) and `std/report/otel@v1` (`with.endpoint`, OTLP/gRPC) — see [Streaming reporters](core/metrics.md#streaming-reporters-prometheus-remote-write-and-otlp). Delivery knobs in `with:` (streaming only — rejected on final-only reporters): `retry: { max_attempts, backoff: "1s..30s" }`, `batch_size` (default the run-level `report.batch_size`; batches never exceed it — an oversized snapshot splits), `max_pending`, `final_timeout: "30s"` (at close the backlog coalesces to the terminal cumulative snapshot — only it is delivered). Final reporters (`report@v1`): `[{ use, with }]`. Built-ins: `std/report/json@v1` (canonical JSON), `std/report/junit@v1` (JUnit XML — testsuite = run, testcase per step, failures from threshold verdicts) and `std/report/html@v1` (a single self-contained HTML page — dark theme, run identity, verdicts, per-step table with samples sparklines, metric families; all CSS/JS inlined, opens offline). Destination: exactly one of `with.path` (file) or `with.url` (HTTP push; `with.headers` values may embed `${VAR}` env references, resolved host-side and never logged). `with.max_samples` caps raw per-step samples (default 100000, `0` omits them; a step that recorded more is flagged `truncated: true`). `use: wasm:./path.wasm` loads a WASM reporter component (`perfscale:reporter@0.1.0`, see `wit/reporter/reporter.wit`; relative paths anchor to the declaring file): the guest gets the `report@v1` document plus its `with.config` and writes output only through the host's `emit-file` into `with.output` (path traversal is refused; no WASI fs/net is granted). Config errors (unknown reporter, missing destination, unset `${VAR}`, an unloadable WASM module) fail at lint/validate before the run; delivery errors are best-effort — logged and counted (`engine_report_errors`), the run completes |
| `gpu` | — | GPU metrics collection — see [GPU metrics](#gpu-metrics-gpu). Native engine only |
| `engine_metrics` | — | Engine self-observability — see [Engine self-metrics](#engine-self-metrics-engine_metrics). Native engine only |
| `before` | `[]` | One-time setup steps — see [Setup and variables](#setup-and-variables) |
| `after` | `[]` | One-time teardown steps — see [Teardown](#teardown-after) |
| `variables` | `{}` | Static values exposed to steps as `${{ vars.* }}`. Keep secrets out of this block — it is plain YAML, checked into repos and shown in diffs; use `${{ env.NAME }}` (process environment, masked in run logs) for those |
| `shared_variables` | `{}` | Mutable cross-VU shared state for `std/set_shared_variable@v1` / `std/get_shared_variable@v1`: a map of name → initial JSON value (the type is inferred from it). Declaring is mandatory — a step referencing an undeclared name, or an `op` incompatible with the declared type, fails validation before the run starts. See [Shared variables guide](core/shared-variables.md). Native engine only |
| `allow_process_actions` | `false` | Let steps spawn/signal OS processes (`std/child_process@v1`, `std/kill_process@v1`). Fail-closed: a step list from an untrusted source cannot touch processes until you opt in |
| `allow_library_capabilities` | `false` | Let `libraries:` entries carry non-empty `capabilities:` grants. Fail-closed, same pattern as `allow_file_actions`. The `process` grant (RFC 009 host-mediated exec from a WASM step) additionally requires `allow_process_actions: true` |
| `seed` | — | Run-level determinism seed: every `${…}` generator and library instance derives its seed as `hash(seed, vu_id, conn_seq)`, so a seeded run reproduces the same generated values. Wall-clock time stays non-deterministic |
| `max_response_body_bytes` | `16777216` (16 MiB) | Response body cap for `std/http@v1` / `std/graphql@v1`. A larger response fails the step with a clear error (never silently truncated — a truncated body could pass a `check:`). Native engine only |
| `keep_response_body` | `false` | Keep every response body and header set even when no step reads them. By default an unread body (no `outputs:`, a `check:` on `status` / `duration_ms_lt` only, no `__last__` reader) is read off the socket and discarded, like k6's `discardResponseBodies`. Turn it on to inspect full responses while debugging; `perfscale run --keep-response-body` does the same for one run. Costs throughput under load |
| `libraries` | — | Value-generator libraries for `${alias.fn(...)}` tokens — see [Libraries](#libraries-libraries) |
| `import` | — | Base document to inherit from — see [Composing documents](#composing-documents-import) |

### Typed inputs (`inputs:`)

A config can declare typed run inputs (issue #11); steps reference them via
`${{ inputs.<name> }}` everywhere `${{ ... }}` interpolation works, and the
CLI overrides them at launch time:

```yaml
inputs:
  users: number                                    # short form — required, no default
  host: { type: string, default: localhost }
  verbose: { type: bool, default: false }          # coercion: 0/1/false/true
  env: { type: choice, options: [staging, prod], default: staging }
  pacing_ms: { type: number, min: 1, max: 10000 }  # min/max bounds (number only)
```

```sh
perfscale run -f test.yaml -c config.yaml -i users=10 -i env=prod
perfscale run -f test.yaml -c config.yaml -i users=10,env=prod   # comma-separated form
perfscale run -f test.yaml -c config.yaml -e staging.env          # KEY=VALUE env file
perfscale lint config.yaml -i users=10   # prints the effective resolved inputs
```

Rules:

- **Precedence** (highest wins): `-i key=value` CLI override > `-e file.env`
  env file > the declaration's `default:`. An env file may carry unrelated
  variables — only keys naming a declared input are consumed.
- **Required**: a declared input with no `default:` and no override is a
  hard error before the run starts. Unknown `-i` keys, type mismatches,
  out-of-range numbers, and invalid `choice` values are hard errors too —
  at lint and at run start.
- **Comma in a value**: escape it as `\,` (a literal backslash is `\\`).
- Inputs are fixed for the whole run. Typed config scalars (`vus:`,
  `duration:`) stay statically typed — input-driven load shapes are a
  follow-up; today inputs interpolate in step `with:`/`check:` payloads.

### GPU metrics (`gpu:`)

Sample the host's GPUs (utilization, VRAM, temperature, power) for the whole
run and land a `gpu` section in the run summary — primarily to correlate
[`std/llm@v1`](core/llm.md) load with GPU state. Off by default; collection
failures (no GPU, missing tooling) log one warning and never fail the run.

```yaml
gpu:
  enabled: true
  interval_ms: 1000                          # default 1000 (min 10)
  source: nvidia-smi                         # nvidia-smi (default) | dcgm
  dcgm_url: http://127.0.0.1:9400/metrics    # for source: dcgm
  devices: [0, 1]                            # optional; default — all GPUs
```

Full guide: [core/gpu.md](core/gpu.md).

### Engine self-metrics (`engine_metrics:`)

The engine measures the system under test but, by default, not itself. With
`engine_metrics.enabled: true` a probe task wakes every `interval_ms` during
the VU phase and records the engine's own overhead into the run summary:

- `engine_scheduler_lag_ms` (histogram) — tokio scheduler lag: how late the
  probe woke relative to its schedule. A starved runtime shows up here
  before it shows up in the workload's percentiles.
- `engine_log_channel_depth_max` (gauge) — peak pending lines in the bounded
  run-log channel (capacity 512). Approaching the capacity means step
  logging is back-pressuring the VUs.

```yaml
engine_metrics:
  enabled: true
  interval_ms: 100        # default 100 (min 10) — also the lag resolution
```

Off by default: nothing is spawned unless `enabled: true`, so a regular run
pays nothing. Native engine only.

### Load profiles

The native engine supports three load profiles. `stages`/`arrival` override
`vus`/`duration` (lint warns if both are set) and are mutually exclusive;
the run length is the sum of the stage durations.

**Fixed** (the default): `vus` workers loop the steps for `duration`.

```yaml
vus: 10
duration: 5m
```

**Ramping VUs** (`stages:`, k6-style): the target VU count interpolates
linearly between stage targets — the first stage ramps from 0, each next one
from the previous stage's `target`. Scale-down is graceful: a VU being
ramped away finishes its in-flight step and exits at the next step boundary.

```yaml
stages:
  - { duration: 30s, target: 10 }  # ramp 0→10 VUs
  - { duration: 1m,  target: 50 }  # ramp 10→50 VUs
  - { duration: 30s, target: 0 }   # ramp down, drain to zero
```

**Arrival-rate** (`arrival:`, open model): the engine holds an
iterations-per-second rate profile and scales a worker pool to keep up —
new iterations start on schedule even when the system under test slows down
(where a fixed-VU loop would stretch). `rate` ramps linearly between stages
(fractions allowed: `0.5` = one iteration every 2s).

```yaml
arrival:
  max_vus: 100              # worker pool cap — required, ≥ 1
  pre_allocated_vus: 10     # workers spawned up front (default 1); the pool grows lazily to max_vus
  stages:
    - { duration: 30s, rate: 5 }    # ramp 0→5 iterations/sec
    - { duration: 1m,  rate: 20 }   # ramp 5→20 iterations/sec
```

A permit that arrives while all `max_vus` workers are busy is dropped and
counted in the `dropped_iterations` summary metric (plus a warning logged at
most once per 5s) — raise `max_vus` or lower the rate when it grows.

`co_correct` defaults to `false`. Set `co_correct: true` for zrk/wrk2-style
coordinated-omission correction:
saturated permits are queued instead of dropped, so a stall shows up as
latency in `engine_arrival_iteration_ms` / `engine_arrival_queue_wait_ms`
(both measured from the *scheduled* start) instead of disappearing into
`dropped_iterations`, and the dispatcher paces with sub-millisecond precision
(a dedicated pacer thread sleeps until just before each start and
busy-waits only the last ~20µs). Only the
backlog still queued at the deadline counts as dropped. Use it when the
question is "what latency would a user arriving at this rate see"; leave it
off for k6-compatible drop semantics.

```yaml
arrival:
  max_vus: 1024
  co_correct: true          # default false (k6-style drop on saturation)
  stages:
    - { duration: 1s,  rate: 10000 }
    - { duration: 20s, rate: 10000 }
```

For `stages`/`arrival` runs the summary's `vus` line reports the observed
concurrency (`vus....................: <last> min=<min> max=<max>`), the
periodic `[stats]` line gains a trailing `vus=N` field, and summary exports
(`--summary-export`) report `vus: null` with `duration` set to the summed
stage length.

Stage durations use the same `"500ms"`/`"30s"`/`"1m30s"`/`"1h"` grammar as `duration`
but are validated strictly: an unparseable or zero stage duration fails the
run (and `perfscale lint`) with a clear error. `stages` and `arrival` are
native-engine only — with `--locust` they're rejected (use `vus`/`duration`),
with `--k6` the config file is ignored anyway. See
[examples/ramping.config.yaml](../examples/ramping.config.yaml),
[examples/spike.config.yaml](../examples/spike.config.yaml), and
[examples/arrival-rate.config.yaml](../examples/arrival-rate.config.yaml).

### Libraries (`libraries:`)

Libraries provide value-generating functions for `${...}` generator tokens
(RFC 005) — real UUIDs, ULIDs, faker-style data, dates — beyond the
hardcoded `${seq}`/`${rand(a,b)}`/`${uuid}`/`${now}` built-ins. Declared in
the config file, the test file, or both (declarations concatenate; a
duplicate alias is a validation error):

```yaml
libraries:
  - use: '@std/random@v1'          # built-in; default alias: random
    capabilities: []               # required key — [] means "no grants"
  - use: '@std/random@v1'
    as: ids                        # alias → token prefix ${ids.fn(...)}
    capabilities: []
  - use: ./libs/fixer-ids.wasm     # local WASM component (path relative to this file)
    capabilities: []
  - use: 'https://vendor.example.com/fixer-ids.wasm'   # remote: perfscale install
    sha256: '9f2c…64 hex…'
    capabilities: []
  - use: 'git+https://github.com/org/repo.git@v1.2.3#libs/fixer-ids.wasm'  # git: perfscale install
    capabilities: []
```

Payloads in actions that expand `${...}` (http, ws, gRPC, GraphQL, tcp, udp,
llm, db parameters, pubsub, file-write — everything except std/log) can then
call the library's functions:

```yaml
with:
  send: '{ "id": "${random.ulid()}", "who": "${random.email()}", "n": "${ids.int(1000,9999)}" }'
```

Rules:

- Built-in tokens (`${seq}`, `${rand}`, …) match first and are unchanged.
  An alias may not shadow their names.
- Unknown alias → token left verbatim. Known alias + unknown function (or
  bad arguments) → the step **fails** — a typo must not ship silently into
  a payload.
- Arguments map text → JSON by a fixed contract: split on commas not inside
  double quotes, trim, strip one pair of surrounding quotes, parse as JSON
  if possible, else treat as a string. So `pick(a|b|c)` passes one string
  `"a|b|c"` and `int(1,100)` passes two numbers.
- Any function's optional trailing `key` argument memoizes the result
  **within one message**: `${random.uuid4(order)}` appearing twice in one
  message yields one id; the next message generates a fresh one.
- `seed: 42` in the config makes a run reproducible: per-instance seeds
  derive as `hash(seed, vu_id, conn_seq)`.
- `capabilities:` is **required on every entry** — an explicit empty list
  (`capabilities: []`) means "no grants"; omitting the key is a validation
  error at load, `lint`, and run. Non-empty grants (`fs`, `clock`,
  `process`, or `{ net: [hosts] }`) require
  `allow_library_capabilities: true` (fail-closed, same pattern as
  `allow_file_actions`). The `process` grant (RFC 009: a WASM step's
  host-mediated one-shot `exec`) additionally requires
  `allow_process_actions: true`. `@std/random@v1` declares no capabilities —
  granting it any is a validation error. A library whose `info()` reports
  `"pure": true` needs no grant for its `wasi:filesystem` /
  `wasi:clocks/wall-clock` imports (jco toolchain noise) — and gets no
  preopens, so real file access fails at runtime.

A WASM library may also export **custom steps** (RFC 009): when its
`info()` manifest lists `steps: [{name, description}]`, each becomes
dispatchable in `use:` as `lib/<alias>/<step>` — see
[Libraries](core/libraries.md#custom-steps-libaliasstep). The step's
`with:` block is interpolated first, the component's result is the standard
action shape (success / output / logs / metrics / http_sample), and the run
summary's `libraries:` line reports `step_calls` / `step_errors` /
`step_p95_ms` next to the token-call counters.

#### Run settings (`CallCtx.settings_json`)

Every library call receives the run's settings as a JSON object, frozen
once at run start — the string is identical for every VU, iteration, and
call of the run:

```json
{
  "vus": 10,
  "duration_ms": 300000,
  "seed": 42,
  "stages": null,
  "arrival": null,
  "variables": {},
  "extensions": {
    "configlib": {
      "endpoint": "https://api.test",
      "pool_size": 16
    }
  }
}
```

`vus`/`duration_ms` are only set for the fixed load profile; staged and
arrival-rate runs leave them null and carry the profile in
`stages`/`arrival` (durations normalized to milliseconds). `seed` is the
configured run seed or `null`. Staged entries carry `duration_ms` and
`target`; `arrival` carries `max_vus`, `pre_allocated_vus`, and its own
entries with `duration_ms` and `rate`. `variables` are the config `variables:`
block, resolved through the same interpolation steps use — so an env-sourced
value a library now receives is also recorded in the run's secret registry
and stays masked in the run log. `extensions` carries library-owned config
blocks after validation against their JSON Schemas; the example matches the
`configlib` extension declared below. Components built against the WIT 0.1 ABI
receive `"{}"` (the 0.1 context has no settings field).

#### Policy rules: `secret` / `allow` / `deny` / `log`

A library entry can restrict which functions are callable and force result
masking (all optional):

```yaml
libraries:
  - use: '@std/random@v1'
    capabilities: []      # required on every entry; [] = no grants
    secret: true          # mask every result of this library in the run log
    allow: [uuid4, ulid]  # whitelist: other calls fail the step
    deny: [email]         # blacklist: wins over allow
    log: [uuid4]          # always mask these functions' results
```

- `deny:` wins over `allow:` when a name appears in both; a blocked call
  fails the step with a message naming the rule, and `perfscale lint`
  flags it in `${alias.fn(...)}` tokens.
- Masking is **additive**: a result is masked when the function declares
  `secret: true` in its metadata, the entry sets `secret: true`, or the
  function is in the entry's `log:` list. There is deliberately no way to
  *un*mask. Masked values are recorded in the run's secret registry and
  shown as `***` in the run log; the wire payload keeps the real value.
- Every name in `allow:`/`deny:`/`log:` must be a function the library
  actually exports — a typo is a hard validation error (it would silently
  never fire).

- Local paths (`use: ./libs/fixer-ids.wasm`) load WASM component libraries
  (WASI Preview 2; current WIT is `perfscale:library@0.3.0` — older
  `@0.1.x`/`@0.2.x` components keep loading, but 0.1 components never see run
  settings and config extensions require 0.3; see
  [RFC 005](../rfcs/005-libraries.md)). Paths resolve **relative to the
  declaring file's directory**, like `import:` paths. The perfscale CLI
  binary ships WASM support; embedders of `perfscale-core` need the
  `wasm-libs` cargo feature.

Remote sources (`https://…` and `git+…`) are **distribution refs** — they
are never fetched at run time. `perfscale install <files>` fetches each
remote library once, verifies its digest, stores it in the
content-addressed cache (`<cache>/libraries/<sha256>.wasm`), and writes
`perfscale.lock` next to the declaring file. `perfscale run` and
`perfscale lint` then resolve every remote ref through lock + cache,
**fully offline**: a missing lock, a missing entry, or a missing cache
artifact is a hard error that says to run `perfscale install`.

```yaml
# HTTPS: sha256 pins the artifact — a re-published artifact with a
# different digest is a hard error, never a silent swap. The pin is
# optional: without it, `perfscale install` pins the computed digest in
# the lockfile and prints a warning advising to add it here.
- use: 'https://vendor.example.com/fixer-ids.wasm'
  sha256: '9f2c…(64 hex)…'

# git: repo URL + ref (tag/branch/commit) + artifact path inside the repo.
# The ref is resolved to a commit at install time and pinned with the
# artifact digest; `perfscale install --refresh` re-resolves it.
- use: 'git+https://github.com/org/repo.git@v1.2.3#libs/fixer-ids.wasm'
```

`perfscale.lock` is TOML, keyed by the exact `use:` string, and meant to be
committed:

```toml
version = 1

[[libraries]]
use = "https://vendor.example.com/fixer-ids.wasm"
sha256 = "…"

[[libraries]]
use = "git+https://github.com/org/repo.git@v1.2.3#libs/fixer-ids.wasm"
commit = "…resolved sha…"
sha256 = "…artifact digest…"
```

Notes:

- The cache honors `PERFSCALE_CACHE_DIR` (then `XDG_CACHE_HOME/perfscale`,
  default `~/.cache/perfscale`) — the same root as the `import:` git clone
  cache.
- Libraries declared in a git-imported document (`import: { git: … }`) are
  pinned by the `perfscale.lock` **inside that repository** (at its root);
  run `perfscale install` on the importing file and it is written there.
  Install follows `import:` chains (including remote ones) for exactly
  this reason.
- For `git+` refs a YAML `sha256:` is optional: the commit pin is the
  integrity anchor. When present, install verifies it and a mismatch is a
  hard error.

#### AOT compilation (burn cache) and `perfscale burn`

Compiling a WASM component (Cranelift) costs real time on every `run`/
`lint` — seconds for large components. Two mechanisms remove it:

- **Burn cache.** `perfscale install` precompiles every declared WASM
  library — remote *and* local `./path.wasm` (local libraries get no
  `perfscale.lock` entry; the file itself is already local) — into
  `<cache>/libraries/<sha256>.cwasm`. The loader probes this cache first and
  deserializes the artifact (native code, mmap-fast); on any miss or
  mismatch it silently falls back to a full compile, so the cache is purely
  advisory. Artifacts carry a header pinning the wasmtime version, target
  triple, engine configuration, and the source digest: **upgrading
  perfscale invalidates them — re-run `perfscale install` to re-burn**.
  WASM **reporters** (`use: wasm:./reporter.wasm`) use the same artifact
  format under `<cache>/reporters/<sha256>.cwasm`, but write-through: the
  first compile of a reporter caches the artifact automatically, and within
  one run the validate and delivery paths share a single compile. The
  validate path (lint / pre-run) writes the artifact in the background, so
  for a guaranteed warm cache use `perfscale install`, which precompiles
  reporters too.
- **Binary embedding.** `perfscale burn -f test.yaml [-c config.yaml] -o
  ./perfscale+libs` writes a copy of the running binary with the `.cwasm`
  artifacts of the documents' libraries appended (a `PFSEMBED` trailer — no
  executable-section patching, works for ELF/Mach-O/PE). The derived binary
  resolves those libraries from itself by exact `use:` string, so it runs
  with **no `.wasm` files, cache, or `perfscale.lock` on disk** — a single
  file to ship to load generators. Remote refs must be installed first.
  Because embedding bakes in the artifacts, a burned binary that detects a
  header mismatch fails with a "re-burn" error rather than falling back;
  re-run `perfscale burn` with the current perfscale.

What burn does **not** change: per-call overhead (JSON marshaling of
arguments, per-instance store/memory per VU) is unchanged — burn removes
per-run compilation, not call cost.

WASM library rules:

- The sandbox is fail-closed: the component's WIT imports are inspected at
  load, and anything beyond the YAML `capabilities:` grant is a hard load
  error naming the needed vs granted capabilities — unless the component's
  `info()` declares `"pure": true`, in which case `wasi:filesystem` /
  `wasi:clocks/wall-clock` imports are waived as toolchain noise (the guest
  still gets no preopens, so actual file access fails at runtime). `fs` is
  a read-only preopen confined to `fs_root` (default: the directory
  containing the `.wasm`); `clock` is `wasi:clocks`; `net: [hosts]` grants
  outbound HTTP via `wasi:http` with a destination allowlist checked on
  every request (`host` allows any port, `host:port` pins one, `*.suffix`
  matches any host under the suffix); requests outside the allowlist fail
  with an error naming the destination, and the host bounds each call at
  30 s per request with a 16 MiB cap on request and response bodies;
  `wasi:random` and raw sockets are never provided — libraries draw
  randomness from the seeded PRNG (`ctx.seed`) in their SDK.
- `with:` is passed to the component's `init()` as JSON; an init failure is
  fatal to the run.
- A trapping or runaway call fails the step: every call runs under a
  per-call fuel budget (~50M) and each instance is capped at 64 MiB of
  memory.
- A component file may be at most 64 MiB at load (the same cap
  `perfscale install` enforces on remote fetches) — compilation memory
  scales with module size, and the cap applies before fuel/memory limits
  can.
- The artifact cache is verified at run time, not just at install: a cached
  `.wasm` whose bytes no longer hash to the pinned digest (corruption or
  tampering) is a hard error saying to re-run `perfscale install`. Burn
  artifacts (`.cwasm`, embedded payloads) carry a header pinning the source
  digest, wasmtime version, target triple, and engine configuration, and
  are only ever deserialized after a full header match.
- Author libraries in Rust with
  [`perfscale-library-sdk`](../crates/perfscale-library-sdk/README.md).

`@std/random@v1` functions:

| Function | Returns |
|---|---|
| `uuid4([key])` | Random RFC 4122 v4 UUID |
| `uuid7([key])` | Time-ordered RFC 9562 v7 UUID (48-bit unix-ms prefix) |
| `ulid([key])` | 26-char Crockford-base32 ULID (unix-ms prefix) |
| `nanoid([len], [key])` | URL-safe id from `A-Za-z0-9_-` (default len 21) |
| `int(a, b, [key])` | Random integer in `[a, b]` inclusive |
| `float(a, b, [dp], [key])` | Random float in `[a, b]`, `dp` decimals (default 2) |
| `pick(a\|b\|c, [key])` | Random pick among `\|`-separated options |
| `weighted(a:10\|b:90, [key])` | Weighted random pick among `value:weight` pairs |
| `seq(name)` | Named monotonic counter per generator instance, starting at 1 |
| `pattern("ORD-####-????")` | Template fill: `#`→digit, `?`→a-z, `^`→A-Z, `*`→alphanumeric |
| `first_name()` / `last_name()` / `name()` | Random names (small embedded corpora) |
| `username()` / `email()` / `company()` | Random username / email / company |
| `lorem([words])` | Lorem-ipsum words (default 5) |
| `phone()` | Random phone number (`+1-NNN-NNN-NNNN`) |
| `date(a, b)` | Random date between `YYYY-MM-DD` a and b inclusive, `YYYY-MM-DD` out |
| `timestamp(a, b)` | Random unix-ms timestamp in `[a, b]` |
| `datetime(a, b)` | Random RFC 3339 datetime between dates a and b (whole end day included) |

`@std/json@v1` functions (fail-closed like the file steps: the run must set
`allow_file_actions: true`; paths honour `fs_root`):

| Function | Returns |
|---|---|
| `read(file)` | The whole parsed JSON file as a compact JSON string (process-wide cache shared with `std/read-json@v1`, revalidated by `(mtime, size)`) |
| `read(file, query)` | The subvalue at a jq-style path (`.posts[0].id` ≡ `posts.0.id`); a string leaf verbatim, other values compact JSON. Mandatory miss → expansion error naming the segment; a `?` suffix resolves a miss to an empty string |
| `pick(file)` / `pick(file, index)` | Element of the JSON array in `file` — random per message (deterministic under a run `seed:`), or `index` modulo the array length. Non-array document, empty array, or non-integer index → expansion error |

#### Config extensions (library-owned top-level keys, issue #10)

A WASM library built against `perfscale:library@0.3.0` may export
`config-schema`, declaring one top-level config key it owns plus a JSON
Schema for its value. The export returns a JSON string such as:

```json
{
  "key": "configlib",
  "schema": {
    "type": "object",
    "properties": {
      "endpoint": { "type": "string" },
      "pool_size": { "type": "integer", "minimum": 1 }
    },
    "required": ["endpoint"],
    "additionalProperties": false
  }
}
```

This declaration claims `configlib`. When the optional block is present, it
requires `endpoint`, accepts an optional `pool_size` of at least 1, and
rejects other fields. When the block is omitted, `extensions` has no
`configlib` entry. A matching config is:

```yaml
libraries:
  - use: ./configlib.wasm
    capabilities: []
configlib:                    # claimed by the library's config-schema
  endpoint: https://api.test  # required string
  pool_size: 16               # optional integer, minimum 1
```

At lint and run start the engine loads the declared libraries, registers
their claimed keys, and validates each block against the library's schema —
fail-fast. The validated block reaches the guest in the run settings'
`extensions` object (`ctx.settings.extensions["configlib"]` in the TS SDK).
The key must match `[a-z][a-z0-9_]*` and must not collide with a built-in
config key or another loaded library's claim. Every top-level key no loaded
library claims is still a hard error (the unknown-key typo guard lives here).
The TS SDK declares the block via
`defineLibrary({ configSchema: { key, schema }, ... })`;
`perfscale-library-build` picks the `perfscale-library-config` world
automatically when `configSchema` is present. See the
[Library SDK guide](library-sdk.md) for a complete authoring example.

Follow-ups (not in v1): interpolation inside extension blocks, schema
evolution across `perfscale.lock` pins.

### Composing documents: `import`

Both test definitions and configs accept a top-level `import:` naming a base
document. The base loads first (it may import its own base, recursively),
then the current document deep-merges on top: **objects merge key-by-key,
scalars and arrays (including `steps:`) are replaced** by the importing
side. The one exception is `libraries:`, which concatenates across the
chain — a duplicate alias is a validation error.

```yaml
# team config — inherits the org-wide base, overrides one variable
import: ../shared/_base.yaml
variables:
  region: us
```

Three source forms:

```yaml
# relative filesystem path (resolved against the importing file's directory)
import: ../shared/_base.yaml

# raw HTTP(S) URL — pin the ref in the path
import: "https://raw.githubusercontent.com/org/repo/v1.2.0/perf/config/_base.yaml"

# any git host (SSH or HTTPS remotes, self-hosted included)
import:
  git: git@gitlab.example.com:group/repo.git
  ref: v1.2.0          # tag, branch, or commit SHA
  file: perf/config/_base.yaml
```

Remote imports (URL and git) are **fail-closed**: they run only when the
caller passes `--allow-remote-import`. The permission belongs to the caller
because import resolution happens before the `allow_file_actions` /
`allow_process_actions` gates — a remote base could otherwise grant itself
those rights and pull in a `std/child_process@v1` step. A document can never
opt itself into the network.

Origins stay confined: a document fetched from a URL resolves relative
imports against its own URL; a document from a git repo may only import
files inside that same clone (`../` escapes are rejected). A remote document
can never read your local filesystem. Import cycles fail with the chain
printed.

Git imports clone with `--depth 1` through your system `git` (SSH keys and
credential helpers apply) and cache under `~/.cache/perfscale/imports/`.
Tags and commit SHAs are immutable — cached forever. Branches revalidate
against the remote after a short TTL, so `ref: main` follows the branch;
`--refresh-imports` forces a refetch. The full guide lives in
[docs/core/imports.md](core/imports.md).

### Setup and variables

`before:` steps run **once**, in order, before any VU starts — for one-time
setup like fetching a token or building a connection profile. Each `before`
step is a normal step (`use`/`with`/`outputs`); its `outputs` name is exposed
to **every** test step under the `config` namespace. `variables:` holds static
values, exposed under `vars`.

```yaml
vus: 50
variables:
  region: eu-west
before:
  - uses: std/http@v1
    with:
      method: POST
      url: "https://api.example.com/token"
      body: { user: demo, region: "${{ vars.region }}" }
    outputs: auth            # ← exposed to test steps as config.auth
```

```yaml
# test.yaml
steps:
  - uses: std/http@v1
    with:
      url: "https://api.example.com/me"
      headers:
        authorization: "Bearer ${{ config.auth.body }}"   # from before step
        x-region: "${{ vars.region }}"                      # from variables
```

- `before` runs regardless of `--verbose`/`--quiet` (its failures always print). If any
  setup step fails, the run **aborts before spawning VUs** — a broken setup
  would make every iteration fail identically.
- `before` steps see `${{ vars.* }}` and earlier setup outputs (under their own
  `outputs` name). Test steps see `config.*` and `vars.*` but not each other's.
- Interpolation always yields a **string**, so a numeric config value like
  `${{ config.fix_config.port }}` reaches the action as `"1111"`. Actions that
  take numbers accept the string form.

For the full lifecycle (including background processes started in `before:`),
see [Setup and teardown](core/setup-teardown.md).

### Teardown (`after:`)

`after:` steps run **once** after the load stops — on a normal finish, on a
failed run, on a failed `before:`, and on Ctrl-C/SIGTERM alike. They see the
same `${{ config.* }}` and `${{ vars.* }}` as test steps. Unlike `before:`, a
failing teardown step is logged but does not abort the remaining ones
(best-effort cleanup). The typical `after:` step is a `std/kill_process@v1`
for a server `before:` started:

```yaml
allow_process_actions: true

before:
  - name: web
    uses: std/child_process@v1
    with:
      command: python3
      args: ["-m", "http.server", "8080"]
      port: 8080
      waitUntil: { port_open: 8080, timeout: 10s }
    outputs: web

after:
  - name: stop web
    uses: std/kill_process@v1
    with: { name: web, signal: TERM }
```

Processes still alive after the `after:` steps are stopped automatically, so
the explicit kill is about a clean, timely stop rather than leak prevention.
See [`std/child_process@v1`](core/actions.md#stdchild_processv1) for the full
parameter list (restart policy, output capture, `waitUntil`),
[examples/with-processes.config.yaml](../examples/with-processes.config.yaml)
for a runnable setup, and [Setup and teardown](core/setup-teardown.md) for the
whole lifecycle (interrupts, auto-kill, data flow).

`after:` is also the home of run-level SLO gates: `std/thresholds@v1`
evaluates k6-style expressions (`p95<500`, `rate<0.05`, `count==0`) against
the metrics the whole run collected, once, and fails the run (non-zero exit)
when a `severity: fail` gate is violated:

```yaml
after:
  - name: slo gate
    use: std/thresholds@v1
    with:
      db_query_duration: ["p95<500", "max<2000"]
      db_query_failed: ["rate<0.05"]
      db_errors: ["count==0"]
    severity: fail            # fail (default) | warn | info
    message: "checkout SLO"   # optional, interpolated
```

See [`std/thresholds@v1`](core/actions.md#stdthresholdsv1) for the expression
grammar, metric kinds, and the `thresholds` field in the run summary JSON.

### Threshold abort and failure diagnostics

With `abort_on_fail: true` on a `severity: fail` gate, the gate also becomes a
k6-style `abortOnFail` monitor: while the VUs run, the engine re-evaluates the
gate against the metrics collected so far every 250 ms, and the first
violation stops all load schedules (between steps, like Ctrl-C — the in-flight
step finishes), logs one line

```
abort_on_fail: threshold gate 'slo gate' violated — stopping load early (after: teardown and the summary still run): …
```

and proceeds through the usual `after:` teardown, reporters and summary — the
`after:` step's own evaluation remains the single recorded gate result, so a
`fail` gate still fails the run's exit code. A run that finishes on schedule
(or via Ctrl-C) without a violation prints no abort line. Gate metrics that
have no samples yet skip the tick instead of aborting; the monitor starts only
after a successful `before:` and stops before `after:` teardown. The monitor's
evaluations are pure — they never record intermediate gate results.

Add `http_debug: error` (the only mode; valid only together with
`abort_on_fail: true`, and only on `after:` `std/thresholds@v1` steps —
anything else is a lint/run configuration error) to get k6
[#6618](https://github.com/grafana/k6/issues/6618)-style failure diagnostics
while the run is live: each failed step action and each failed `check:` emits
one secret-masked line `http_debug: {…}` carrying `vu`, `iteration`, `step`,
`action`, the interpolated `request` params (request payload included), the
`response` output (response body included), and — for checks — the failing
`failed_checks` details. Successful requests and checks emit nothing, and
nothing is buffered for later: only failures produce output.

```yaml
after:
  - name: slo gate
    use: std/thresholds@v1
    with:
      http_req_failed: ["rate<0.05"]
      http_req_duration: ["p95<500"]
    severity: fail
    abort_on_fail: true     # stop the load early when the gate trips
    http_debug: error       # log failed requests/checks (masked) while it runs
```

With `--locust`, the same config maps to locust's `--users`/`--spawn-rate`/`--run-time`.
With `--k6`, load config lives in the script's own `options` block and the
config file is ignored.

## Validating without running: `perfscale lint`

Check files ahead of time — in CI, pre-commit hooks, or while writing them:

```sh
perfscale lint test.yaml config.yaml
```

Beyond schema validation, `lint` flags unknown and typo'd field names with
did-you-mean suggestions (`chek` → `check`, `vsu` → `vus`, `std/htp@v1` →
`std/http@v1`), including per-action `with:` parameters. See
[CLI commands → lint](cli/commands.md#perfscale-lint).

## Validation errors

perfscale validates before running. Parsing is strict: unknown keys are
rejected, not ignored — a typo like `iterations: 1` (or `chek:` instead of
`check:`) fails validation and names the offending key, instead of silently
changing the load profile. This applies to the top level, every step's fixed
fields, and the `report:`, `gpu:`, `stages:`/`arrival:`, and `libraries:`
blocks. Examples of what you'll see:

```text
error: schema validation failed:
  /steps/0 — every step must name an action: `use: std/http@v1` (or the `uses:` alias)
```

```text
error: invalid YAML: found unexpected end of stream
```

Regenerate the schemas after changing the Rust types:

```sh
cargo run -p perfscale-core --example gen_schema
```

(CI's `shipped_schemas_match_generated_ones` test fails if `schema/` goes stale.)
