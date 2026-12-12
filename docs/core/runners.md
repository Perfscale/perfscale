# Runners

Four engines, one interface: every runner produces an
`mpsc::Receiver<LogLine>` that streams output live and closes when the run
ends. Pick one via `ExecutionPlan`.

## Native step engine (`step::runner`)

Pure Rust, no external binary. `run_steps(steps, config, tx)` runs the step
list under one of three load profiles, resolved from the config by
`step::schedule::Schedule`:

- **Fixed** — `vus` + `duration`: `config.vus` tokio tasks each loop over the
  step list until the duration expires.
- **Ramping VUs** — `stages:` (k6-style): a supervisor task recomputes the
  target VU count every ~100ms by linear interpolation between stage targets
  (the first stage ramps from 0, each next one from the previous target).
  Scaling up spawns fresh VU tasks; scaling down flags the newest VUs, which
  finish their in-flight step and exit at the next step boundary (graceful).
  The run length is the sum of the stage durations.
- **Arrival-rate** — `arrival:` (open model): a dispatcher computes iteration
  start instants by inverting the piecewise-linear rate integral and hands
  permits to a worker pool that starts at `pre_allocated_vus` (default 1) and
  grows lazily to `max_vus`. Unlike the closed VU-loop models, new iterations
  start on schedule even when the system under test slows down — a permit
  nobody can serve (pool saturated at `max_vus`) is dropped, counted in the
  `dropped_iterations` summary metric, and logged at most once per 5s. The
  counter is emitted even at 0, so `std/thresholds@v1` gates like
  `dropped_iterations: ["count==0"]` resolve on clean runs instead of
  erroring on an unknown metric. With `arrival.co_correct: true` the pool
  queues instead of dropping (zrk/wrk2 semantics): a stall becomes latency in
  `engine_arrival_iteration_ms`, measured from the scheduled start.

For staged/arrival runs the summary's `vus` line reports the *observed*
concurrency — `vus....................: <last> min=<min> max=<max>` — and the
periodic `[stats]` line gains a trailing `vus=N` with the live count. Fixed
runs keep the historical formats unchanged.

- Per-VU `Context` — step outputs and `${{ }}` interpolation are isolated
  between VUs, persistent across iterations of the same VU

### HTTP engine

`std/http@v1` has two clients behind one action:

- **Native HTTP/1.1 fast path** (default for `http://` and `https://` on the
  default `pool`). Each VU writes the request as one buffer and parses the
  response in its own task. Keep-alive connections live in a per-shard idle
  pool: up to 64 idle per host, closed after 60s idle. TLS is rustls on ring
  with the webpki roots, or accepts any certificate for `insecure: true`.
  The wire format and outputs match the reqwest path: `accept`,
  `accept-encoding: gzip` with transparent decoding, `host`,
  `content-length`, chunked and EOF bodies, the step `timeout` and
  `max_response_body_bytes`.
- **reqwest** handles everything else: `multipart`, `source_ips`,
  credentials in the URL, `pool: shared` / `pool: dedicated`, and the
  continuation of a redirect (from the first 3xx on).

Two further optimisations apply automatically:

- **Static steps.** A step whose raw `with:` has no `${…}` (no
  interpolation, no generator tokens) reuses its assembled request.
- **Lean outputs.** When no step reads `__last__` and there is no standalone
  `std/check` step, a step without `outputs:` — and whose inline `check:`, if
  any, looks only at `status` / `duration_ms_lt` — records only `status` and
  `duration_ms`. The body is still read in full (keep-alive, size cap), just
  not kept or decoded — k6's `discardResponseBodies`, applied automatically.
  `keep_response_body: true` in the config (or `perfscale run
  --keep-response-body`) turns it off to inspect full responses while
  debugging.

VUs run on one single-threaded event loop per HTTP client shard (the
gcannon/zrk model) instead of the work-stealing runtime.

| Environment variable | Effect |
|---|---|
| `PERFSCALE_HTTP_CLIENT=reqwest` | Disable the fast path; every request goes through reqwest |
| `PERFSCALE_VU_RUNTIME=shared` | Run VUs on the ambient multi-thread runtime (the pre-0.32 executor) |

### Exit marker on agent streams

When a run executes through the machine agent (`perfscaled`), every engine's
log stream ends with exactly one system line after all engine output:

```
[sys] __perfscale_exit__=<code|signal|unknown>
```

- `code` — the engine's exit code (`0` = success; the native engine reports
  `1` for a violated `severity: fail` thresholds gate or an invalid load
  profile)
- `signal` — the engine process was killed by a signal (e.g. OOM killer)
- `unknown` — the exit code could not be determined

Consumers should treat the marker as the authoritative run result: stderr
noise (for example k6 `console.log`) does **not** mean failure when the exit
code is `0`. Consumers older than agent `0.3.6` see no marker and fall back
to heuristics; older consumers reading a new agent's stream simply print the
line as a regular system message.
- HTTP timings from `std/http@v1` feed the shared metrics; other actions
  (WebSocket, gRPC, TCP/UDP) contribute counters and latency histograms
  (e.g. `ws_msg_rtt`, `grpc_req_duration`) through the same collector
- Ends with the k6-compatible summary block + `Done — Xs wall clock`
- `vus: 0` is clamped to 1; duration strings parse via `parse_duration_ms`
  (`"90"`, `"500ms"`, `"1.5s"`, `"1m30s"`, `"1h"` — millisecond resolution,
  minimum 1ms). Stage durations are validated
  strictly: unparseable or zero lengths fail the run (and `perfscale lint`)
  with a clear error, as do `stages` combined with `arrival`, and `arrival`
  without `max_vus >= 1`

## k6 (`runner::k6`)

Wraps an existing `k6` install:

1. the script is written to `$TMPDIR/perfscale-<uuid>.js`
2. `k6 run --no-color <script>` is spawned with piped stdio
3. stdout/stderr stream as `LogLine`s; the temp file is removed on exit

Two modes:

| Function | Returns | Use |
|---|---|---|
| `run_streaming(script)` | `Receiver<LogLine>` | live output |
| `run_oneshot(script)` | `RunResult { exit_code, success, stdout, stderr, script }` | collect-then-inspect |

Load configuration (VUs, stages, thresholds) belongs in the script's own
`options` block — perfscale does not inject k6 flags.

Missing binary → `k6 not found in PATH — install from https://k6.io/...`.

## locust (`runner::locust`)

Wraps an existing `locust` install in headless mode:

```text
locust -f <script> --headless -u <users> -r <spawn_rate> -t <duration> --csv <tmp-prefix> [--host <host>]
```

`LocustOpts { users, spawn_rate, duration, host }` maps from a generic
`RunConfig` via `LocustOpts::from_run_config` (vus → users and spawn_rate).

While running, locust's own stdout/stderr stream through. After exit, the
runner parses the `Aggregated` row of `<prefix>_stats.csv` and emits the same
summary block the other engines produce:

```text
http_req_duration......: avg=42.50ms p(50)=40ms p(90)=60ms p(95)=68ms p(99)=85ms min=10ms max=120ms
http_req_failed........: 2.00%
http_reqs..............: 100 10.50/s
```

Temp CSV files (`_stats`, `_stats_history`, `_failures`, `_exceptions`) are
cleaned up afterwards. A missing/short CSV yields a `system` line
(`failed to read locust stats: ...`) rather than an error — the process
output has already been streamed.

Missing binary → `locust not found in PATH — install with pip install locust`.

## JMeter (`runner::jmeter`)

Wraps an existing `jmeter` install in non-GUI mode:

```text
jmeter -n -t <plan.jmx> -j <temp>/jmeter.log -l <temp>/results.jtl -J…
```

The plan owns the whole load shape (thread groups, timers, throughput);
`-J key=value` properties parameterize it from the CLI. The run's samples
land in a private CSV `.jtl` with a forced field set (the runner's
saveservice properties come last, so user properties can't break it); both
temp files are cleaned up afterwards. While running, jmeter's own
stdout/stderr stream through and — with `report.during_run: true` —
cumulative metric snapshots stream off the `.jtl`. After exit, the `.jtl`
folds into the shared metrics store for the full k6-compatible summary:

```text
http_req_duration......: avg=4.00ms p(50)=3.00ms p(90)=6.00ms p(95)=8.00ms p(99)=21.00ms min=1.00ms max=42.00ms
http_req_failed........: 0.25%
http_reqs..............: 1200 80.0/s
```

Per-JMeter-`label` series (bounded cardinality, overflow bucket
`__jmeter_other__`), `http_req_latency`/`http_req_connect` and
`data_received`/`data_sent` ride the same store, so `after:`
`std/thresholds@v1` gates, `--report json/junit/html` and streaming
reporters all work for JMeter runs. A zero-sample plan falls back to the
console `summary =` translation (avg/min/max only); malformed `.jtl` rows are
skipped with a warning, a `.jtl` with no trustworthy rows (or an invalid
header) or a violated `fail` gate exits 1. `abort_on_fail` is not supported (rejected
with a clear error) — jmeter owns the run, gates evaluate afterwards.

Missing binary → `jmeter not found in PATH — install from
https://jmeter.apache.org/download_jmeter.cgi (requires a JRE)`.

## Choosing an engine

| | native | k6 | locust | JMeter |
|---|---|---|---|---|
| Install needed | none | k6 binary | python + locust | JRE + jmeter |
| Scenario language | YAML steps | JavaScript | Python | `.jmx` test plan (XML) |
| Scripting power | low (4 actions) | high | high | high |
| Load model | fixed VUs, ramping `stages:`, or arrival-rate | stages/thresholds/scenarios | users/spawn-rate | thread groups/timers (in the plan) |
| Best for | smoke tests, CI gates, simple API flows | complex k6 suites you already have | python-centric teams | existing JMeter suites |
