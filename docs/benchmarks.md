# Benchmarks

perfscale ships a suite-based benchmark script comparing engines under an
identical workload:

```sh
./scripts/bench.sh                       # all suites
SUITES="throughput startup" ./scripts/bench.sh
```

Every engine-comparison scenario hits the same `perfscale serve` instance on
loopback, so any gap between a `perfscale (*)` row and its native counterpart
is perfscale's wrapping overhead — not the underlying tool. The standalone
`specjbb` and `renaissance` suites run their own JVM benchmarks instead.

| Scenario | What it runs |
|---|---|
| `locust (native)` | `locust` invoked directly — baseline |
| `k6 (native)` | `k6` invoked directly — baseline |
| `jmeter (native)` | `jmeter -n -t` invoked directly — baseline (overhead/startup/throughput; scaling/saturation/tls natively) |
| `sytester (10000 TPS)` | [SyTester](https://gitverse.ru/sbertech/sytester) Community Edition driven over its REST API — baseline (throughput, saturation, grpc and db tables). It has no VU model, so it offers its maximum fixed rate (`SYT_RATE`) |
| `gcannon (native)` | [gcannon](https://github.com/MDA2AV/gcannon) — HttpArena's io_uring HTTP/1.1 load generator (Linux only), throughput and saturation tables; one keep-alive connection per VU, no pipelining, threads = cores |
| `zrk (native)` | [zrk](https://github.com/zoxy-io/zrk) — HttpArena's open-model, coordinated-omission-corrected generator: `--closed` in the throughput and saturation tables (same model as the other rows), `-R` fixed rate in the latency table |
| `perfscale (k6)` | the same k6 script, via `perfscale run --k6` |
| `perfscale (locust)` | the same locustfile, via `perfscale run --locust` |
| `perfscale (jmeter)` | the same `.jmx` plan, via `perfscale run --jmeter` (overhead/startup/throughput) |
| `perfscale (yaml)` | perfscale's own step engine (no external binary) |
| `perfscale (yaml quiet)` | the step engine with `--quiet` — per-request logging suppressed; the delta against `perfscale (yaml)` is the logging cost |
| `perfscale (wasm)` | the same YAML on the `perfscale-wasm` build of the native engine (`./scripts/build-wasm.sh nodejs`) under node — the WebContainers shape; HTTP via node's `fetch`, WebSockets via its `WebSocket` (also in the `ws` suite). Skipped without node or the built package (`WASM_CLI` to point elsewhere) |

## Suites

| Suite | Question it answers |
|---|---|
| `overhead` | Does wrapping add wall time at a fixed duration? (hyperfine, statistically averaged) |
| `throughput` | How many requests / what latency does each scenario actually deliver? Plus CPU, CPU-per-request, peak RSS, IO ops from the same instrumented run |
| `startup` | What does the wrapper cost at startup? (1s runs, where startup isn't drowned by the test duration) |
| `scaling` | How do RPS / p95 / RSS grow with VUs? (default sweep: 10, 50, 200) |
| `saturation` | Approximate max RPS per engine at high VUs (default 256) |
| `latency` | Fixed arrival rate (`LAT_RATE`, default 10000 req/s over `LAT_CONNS` = 256 connections/VUs for `LAT_DURATION` = 20s): CO-corrected latency measured from each request's scheduled start — zrk `-R` vs perfscale `arrival.co_correct: true` vs the default drop-on-saturation arrival (its `Dropped` column is the latency the other two report instead) |
| `yaml` | What does each native-engine feature cost? (GET baseline vs `--quiet` vs +check vs POST body vs multi-step interpolation) |
| `ws` | WebSocket message throughput and RTT on same-connection echo round-trips, plus a separate handshake+close connections/s row against `serve`'s `/ws` endpoint (`perfscale (yaml)`, `k6 (native)`, `perfscale (k6)` — locust has no built-in WebSocket support and is skipped) |
| `boundary` | Where does the engine break? Climbs a ladder of VU ceilings (`BOUNDARY_LADDER`, default `5000 15000 30000`): each rung ramps 0→ceiling over `BOUNDARY_DURATION`; the boundary is the VU level / time / RPS where the cumulative error rate first reaches `BOUNDARY_ERR_PCT` percent (default 1%) — or the rung where the process dies (OOM/crash counts as the boundary). An engine that crossed stops climbing. The table also reports the **achieved load** on the last rung the engine ran: actually spawned VUs, RPS, p95, peak RSS and CPU — so `never crossed` is priced, not just asserted |
| `tls` | The TLS tax: same workload against `perfscale serve --tls` (self-signed HTTPS, verification skipped) |
| `library` | WASM value-generator cost: per-run compile (cold) vs burn-cache deserialize vs the `@std/random` builtin |
| `grpc` | Cold one-shot unary, repeated unary calls on a reused channel (`GRPC_WARM_CALLS`), and bidirectional streaming (`GRPC_STREAM_MESSAGES`) against the repo's `grpc_echo_server` example |
| `http2` | HTTP/1.1 vs HTTP/2 prior knowledge against the same `h2_server` endpoint, plus HTTP/2 over TLS (ALPN) against `serve --tls`; independent oha and h2load rows for each transport and k6 for HTTP/2 TLS: request throughput, latency, errors, CPU and RSS |
| `http3` | Perfscale and independent quic-go and oha (`http3` feature) HTTP/3 clients, sequential and 100-way multiplexed streams, plus HTTP/2 vs HTTP/3 under 20ms delay and 1% packet loss via Linux netem |
| `raw` | TCP connect+echo exchanges and UDP datagram echoes with configurable `RAW_PAYLOAD_BYTES` against the repo's `raw_echo_server` example; requests/s, latency, errors, CPU and RSS |
| `tpc` | TPC-A/B bank-debit transactions on a shared SQLite database: committed TPS, whole-transaction latency, errors, CPU and RSS |
| `graphql` | The same GraphQL POST from `std/graphql@v1`, transport-only `std/http@v1`, stock k6, and k6 wrapped by perfscale against the repo's `graphql_server` example — no xk6 required |
| `db` | SQL: cold connect+query vs warm VU-scoped connections, prepared statements and transactions (`std/db-*@v1`). PostgreSQL at `BENCH_PG_DSN` is shared with locust (psycopg2), JMeter (JDBC) and custom k6/xk6-sql rows; MySQL at `BENCH_MYSQL_DSN` adds cold/warm prepared rows; SQLite adds self-contained cold/warm/prepared baselines |
| `sharedvars` | Cross-VU shared state — the create → update → delete hand-off. Every engine runs the same loop through its own mechanism, no network I/O: **churn** (append → pop → increment) and **drain** (queue prefilled with `SV_PREFILL` items, pop → increment). Besides iterations/s it checks correctness: **Lost** = iterations − final counter, **Queue Δ** = items left − expected (up to VUS of either is a deadline-cut iteration, more is a race). perfscale `shared_variables` (memory driver, atomic ops); **k6 via a custom xk6-kv binary** (`K6_KV_BIN`; xk6-kv has no atomic pop/increment, so the claim is `list`+`delete` and the counter `get`+`set`); locust (module-level deque — one process, cooperative greenlets); JMeter (`props` with a `ConcurrentLinkedQueue` + `AtomicLong` from JSR223 Groovy) |
| `sourceips` | Does `source_ips` lift the per-endpoint connection wall? `SRC_VUS` (default 6000) VUs each hold one keep-alive connection (`pool: dedicated` + 1s think time) against an ephemeral port range narrowed to `SRC_PORT_RANGE` (default `50000 53999` — 4000 ports; machine-wide sysctl, restored after), once from one source IP and once over `SRC_IPS_COUNT` (default 4) loopback addresses. Reports peak established connections (`ss`), connect errors, RPS. Linux + passwordless sudo (the CI runner); skipped elsewhere |
| `pubsub` | Pub/sub: publish throughput and pub/sub roundtrip e2e latency (`std/pubsub@v1`) against a NATS broker (`BENCH_NATS_URL` — every row drives the same real broker) in `scope: exchange` (connect per iteration) and `scope: vu` (one connection per VU, with a fire-and-forget `flush: none` twin) postures, plus k6 rows via a **custom binary** built with the xk6-nats extension (stock k6 has no NATS module), in warm (connection per VU) and cold (connect per iteration — the fair twin of `scope: exchange`) postures |
| `llm` | OpenAI streaming/non-streaming and Anthropic streaming completions against the self-contained `examples/llm-mock.py`: request throughput, TTFT, per-request token rate, output token counts, CPU and RSS. Real JSON/SSE and usage decoding without a GPU, API key or external network |
| `specjbb` | **Opt-in** (never in the default suite list): [SPECjbb2015](https://www.spec.org/jbb2015/), a separate commercial Java benchmark — not an HTTP target and not a load-generator competitor. Reports the native max-jOPS / critical-jOPS (Java operations/s — **not** HTTP RPS) plus mode, duration, CPU and peak RSS |
| `renaissance` | [Renaissance](https://renaissance.dev/) MIT suite (JVM workloads; default `finagle-http`): benchmark operation throughput (ops/s — **not** HTTP RPS) and per-operation time, plus duration, CPU and peak RSS. Runs in the daily CI default from the pinned, checksum-verified release jar |

JMeter rows read the plan's CSV `.jtl` (a plan-level `ResultCollector`
saving timestamp/elapsed/success only), not the console summary — the summary
has no percentiles, the `.jtl` has every sample. RPS is the sample count over
first-start → last-end. The collector is disabled in the hyperfine suites
(`overhead`/`startup`), so they pay no per-sample write. JMeter has no
built-in WebSocket/gRPC/GraphQL/pub-sub sampler without plugins, so those
suites stay without a JMeter row.

The `graphql` suite runs the same POST four ways so the comparison is fair:
`perfscale (graphql)` (`std/graphql@v1` — document parse + schema validation,
introspection fetched once per run), `perfscale (http)` (transport-only
`std/http@v1`), `k6 (native)`, and `perfscale (k6)`. Stock k6 and the
`std/http` row do no client-side schema validation; native Perfscale rows run
with `--quiet` to match the k6 rows. Plain `http.post` needs no xk6 extension,
so the rows use stock k6.

Select suites with `SUITES="..."`. Scenarios whose engine (`k6`/`locust`/
`jmeter`) isn't on `PATH` are skipped, not failed; `overhead`/`startup` need
[hyperfine](https://github.com/sharkdp/hyperfine), the rest don't.

The `boundary` suite detects the crossing differently per engine: k6 aborts
itself via an `abortOnFail` threshold (the peak-VU progress line is the
boundary), locust is read from its `--csv-full-history` Aggregated rows,
jmeter from accumulated `summary +` deltas (run with
`-Jsummariser.interval=2`, heap raised via `BOUNDARY_JMETER_HEAP`), and the
native engine from its periodic `[stats]` lines — which is why the native
boundary row runs without `--quiet` and includes the per-request logging
cost. A non-zero engine exit without a detected crossing (OOM, crash) is
recorded as the boundary at that rung with a "process died" note. Wrapped
locust/jmeter rows are omitted: the wrapper is a pass-through, the boundary
is an engine property. `BOUNDARY_MAX_VUS`, when set, replaces the ladder with
a single rung (backwards-compatible override). Between runs the suite probes
the target with 50 fresh connections and waits out any loopback TIME_WAIT
drain left by the previous engine (the CI runner also gets a widened
`ip_local_port_range` + `tcp_tw_reuse`) — a boundary must be the engine's,
not the machine's exhausted ephemeral ports. On the last rung an engine ran
(top of the ladder, or the rung it crossed/died on) the report adds achieved
columns: actually spawned VUs (k6 progress lines, locust User Count, the
native summary's `vus` peak — JMeter's console reports no thread count),
RPS (whole-run average for k6/JMeter/native, end-of-ramp rate for locust),
p95 (JMeter has none in the console summary), plus peak RSS and CPU from
`/usr/bin/time` — "never crossed" does not mean free, and these columns say
what the top rung actually cost.

The `db` suite separates the cold path (`perfscale (cold)`,
`perfscale (cold, params)`: connect + one
query per iteration, connection dropped at iteration end) from the warm path
(`perfscale (warm vu, …)`: one `scope: vu` connection per VU — the
per-iteration `db-connect` reuses the parked connection at ~0ms — with
`DB_WARM_QUERIES` queries per iteration and no `db-close`, the same
connect-once shape as the competitor rows; `perfscale (warm vu+prepared, …)`
adds `prepared: true` + `store_rows: false` for the engine's ceiling;
`perfscale (warm vu+prepared+rows, …)` is the same with `store_rows: true`,
so the delta between the two tuned rows isolates the per-row JSON
materialization cost;
`perfscale (warm tx, …)`: `DB_TX_CYCLES` × begin+query+commit).
MySQL rows use `BENCH_MYSQL_DSN` and cover cold plus warm prepared queries.
SQLite rows are separate in-process cold/warm/prepared baselines for driver
and row-conversion costs, not substitutes for the server-backed comparisons.
The locust row (`pipx inject locust psycopg2-binary`), the JMeter row
(PostgreSQL JDBC jar in JMeter's `lib/`, `BENCH_PG_JDBC_JAR` to point
elsewhere), and the k6 row repeat the warm shape. The `k6 (xk6-sql, warm)` row is
**not stock k6**: stock k6 has no SQL module, so the bench workflow builds a
separate binary with `xk6 build` (xk6-sql extension + postgres driver, all
versions pinned, binary cached; `K6_SQL_BIN`, default
`target/xk6-sql/k6`). Its k6 core version may differ from the stock one — the
CI environment summary prints both. The custom binary serves only this row;
every other k6 scenario keeps using the stock binary.

The `pubsub` suite publishes one fixed ~`PUBSUB_PAYLOAD_BYTES` (default 256)
byte message per iteration. Every row drives the same real broker — there
are no in-process `memory`-driver rows, so the comparison shares the
dependency with the k6 rows. The `nats` rows publish to the broker at
`BENCH_NATS_URL` (default `nats://127.0.0.1:4222`; locally
`docker run -d -p 4222:4222 nats:2.15-alpine`, in CI a service container) and
pay connect + publish + flush per iteration under the default
`scope: exchange` — the **cold** rows (the connect cost is part of the
measurement, visible separately in `pubsub_connect_ms`); the **warm** rows
(`scope: vu`) reuse one connection per VU — the k6 warm posture. Warm rows
keep the default `flush: message` (flush + broker ack per iteration, so
`pubsub_publish_ms` is the full round trip); the
`perfscale (nats, publish, warm, flush=none)` row publishes fire-and-forget
(enqueue measured, no ack wait) — the exact posture of the k6 xk6-nats
client, which never awaits an ack. The
`pub/sub e2e` rows subscribe first, publish one marker-tagged message to a
per-VU subject (`bench.pubsub.vu${vu}`), and wait for exactly that message;
`e2e p95` is the broker round trip. The `k6 (xk6-nats)` rows are **not stock
k6**: a custom binary built with the xk6-nats extension (the rongfengliang
fork of ydarias/xk6-nats — Pondigo/xk6-nats never registers its module and
cannot be imported at all; the fork pins k6 v1.3.0 on the v1 module path,
which cannot share a binary with xk6-sql's go.k6.io/k6/v2 core, hence a
second binary: `K6_NATS_BIN`, default `target/xk6-nats/k6`, built by the
bench workflow). The **warm** row keeps one connection per VU (init scope,
the db suite's xk6-sql posture); **cold** connects per iteration — the fair
twin of the perfscale cold nats row. There is no k6 roundtrip row: the extension
invokes its subscribe handler from the nats.go delivery goroutine, racing
the VU's JS runtime and intermittently panicking the k6 process under load —
k6 e2e is not measurable with this extension, so e2e latency is native-only.
k6 latencies are `Date.now()`-grained (1ms), so sub-millisecond publish
samples read as 0 — compare Msg/s there, and the native rows for latency.

The `llm` suite starts `examples/llm-mock.py` on `LLM_PORT` (default 18088)
with 2ms TTFT and 2000 token/s pacing. OpenAI streaming, OpenAI non-streaming
and Anthropic streaming rows exercise the real request bodies, SSE decoding
and usage accounting. This is a client/scheduler regression benchmark, not a
model or GPU benchmark: no API key, GPU or external network is needed. The
mock target's own CPU/RSS is deliberately excluded from the load-generator
resource columns. `LLM_DURATION` and `LLM_MAX_TOKENS` shape the runs.

SyTester rows drive SyTester over its REST API: each row boots the JVM
(`SYTESTER_JAVA`, Java 21+) from the release jar (`SYTESTER_JAR`, default
`target/sytester/SyTester.jar` — the bench workflow downloads the pinned
v6.10.0 jar and checks its sha256), runs an unrecorded `SYT_WARMUP` (default
5s) plan at the same rate so the measured run is JIT-warm, then the plan
for the table's duration, reads `/action/lastReport` and stops the JVM.
Plans follow SyTester's example plans: a `GENERATOR` GET for
throughput/saturation, a `GENERATOR` gRPC unary call for grpc (`echo.proto`
uploaded as a proto set; sender pool `grpc.maxConnections` =
`SYT_MAX_VUS`), and a `STEPS` `TPS_LOADER` with a PgJDBC `SELECT 1` for db.
Every plan sets a huge `errorsToStop` — the default (100) aborts a plan
within a second of trouble, and the bench wants the error rate. CPU per
request and peak RSS cover the whole JVM lifetime. `failedPercentage` stays
0 on transport failures (status `-1`), so `Err` is derived from failed
requests; latencies are whole milliseconds. Locally: download the jar from
the [releases page](https://gitverse.ru/sbertech/sytester/releases) and run
`SUITES=throughput SYTESTER_JAR=… SYTESTER_JAVA=… ./scripts/bench.sh`.

Micro-benchmarks for the native engine's hot paths (YAML parse, `${{ ... }}`
interpolation, metrics recording / percentile summary, `RingBuf` process-output
capture, `waitUntil` readiness matchers) live in
`crates/perfscale-core/benches/` and run with `cargo bench -p perfscale-core`.

## SPECjbb2015 (opt-in)

The `specjbb` suite runs [SPECjbb2015](https://www.spec.org/jbb2015/) — a
separate commercial Java server benchmark, **not** an HTTP target and not a
load-generator competitor — so it never joins the engine comparison tables
and is never part of the default suite list (or the CI default). Select it
explicitly:

```sh
SPECJBB_HOME=/opt/SPECjbb2015 SUITES=specjbb ./scripts/bench.sh
```

The kit is not bundled or downloaded. Supply it via `SPECJBB_HOME` (kit root
containing `specjbb2015.jar`) or `SPECJBB_JAR` (direct jar path); optional
knobs: `SPECJBB_JAVA` (java launcher), `SPECJBB_MODE` (default `COMPOSITE`;
`MULTI`/`DIST` exist), `SPECJBB_JAVA_ARGS` and `SPECJBB_ARGS`. When `specjbb`
is not selected the suite skips silently, kit or no kit; when it IS selected
and the supplied path is invalid, the bench fails with a clear error — never
a fake success.

The runner (`scripts/bench_specjbb2015.sh`) executes the official jar from
the kit root — `java -jar specjbb2015.jar -m <MODE>` — under the same
`/usr/bin/time` resource measurement as every other row, and never shortens
the official run. The report gets a dedicated section with the native
**max-jOPS** and **critical-jOPS** (Java operations/s — these are NOT HTTP
RPS and must not be compared against the engine tables) plus mode, duration,
CPU and peak RSS; the same fields land in `bench-results.json`
(`specjbb` suite). `bench_compare.py` compares jOPS only between runs of the
same mode. The console log and the SPEC report tree are preserved as
artifacts under `specjbb-artifacts/` (override with `SPECJBB_RESULTS_DIR`;
uploaded with the bench CI artifact), and cleanup kills the JVM — no java
process is left behind.

## Renaissance (MIT distribution)

The `renaissance` suite runs the [Renaissance](https://renaissance.dev/)
benchmark suite's MIT distribution — JVM workloads (Big Data, concurrency,
functional), **not** an HTTP target — so its rows never join the engine
comparison tables. It IS part of the default suite list and the daily CI
run: the pinned release jar
(`renaissance-mit-0.16.2.jar`, sha256-verified) is cached by CI under
`target/renaissance/`, so no caller setup is needed there. Locally, download
the pinned jar yourself or point `RENAISSANCE_JAR` at it:

```sh
RENAISSANCE_JAR=target/renaissance/renaissance-mit-0.16.2.jar SUITES=renaissance ./scripts/bench.sh
```

The runner (`scripts/bench_renaissance.sh`) needs Java 11+ (CI uses 21 —
`RENAISSANCE_JAVA` selects the launcher). Knobs: `RENAISSANCE_BENCHMARKS`
(space-separated; default `finagle-http` — one harness invocation per
benchmark, one report row each) and `RENAISSANCE_RUN_SECONDS` (default 60 —
the harness's own `--run-seconds` bound on the measured phase, plus
benchmark warmup). A missing/invalid jar, a Java failure, or an empty
results file fails the bench — never a fake success.

The report gets a dedicated section per benchmark with the measured
operation throughput (**ops/s** — NOT HTTP RPS) and per-operation time
(mean/min/max, ms), plus repetitions, duration, CPU and peak RSS; the same
fields land in `bench-results.json` (`renaissance` suite).
`bench_compare.py` compares only rows of the same benchmark. The console
log and the harness's native JSON (`format_version` 6,
`data.<benchmark>.results[]` with `duration_ns`/`uptime_ns` per operation)
are preserved as artifacts under `renaissance-artifacts/` (override with
`RENAISSANCE_RESULTS_DIR`; uploaded with the bench CI artifact), the
harness's scratch dirs are confined and removed, and cleanup kills the JVM.

## GPU inference (local only)

A separate suite for benchmarking **GPU-backed LLM inference** (Ollama /
vLLM via `std/llm@v1`, with `gpu:` run metrics — TTFT, tokens/sec, GPU
utilization/VRAM) lives in [`bench/gpu/`](../bench/gpu/README.md). It is
deliberately not part of the CI workflow above: hosted runners have no GPU,
so the suite runs on a local machine with an NVIDIA card.

## Methodology

- **Target**: a `perfscale serve` instance on loopback (`GET /health`; the
  `ws` suite uses its `GET /ws` WebSocket echo endpoint) — no network noise,
  the same target for every scenario within a run. The `tls`
  suite adds a second `serve --tls` instance.
- **Wall-time comparison** (`overhead`, `startup`): hyperfine repeats each
  scenario (`--runs`, with a `--warmup`) and reports mean, min/max, and
  standard deviation.
- **Throughput/latency/resources**: one instrumented run per scenario under
  `/usr/bin/time` (`-v` on Linux, `-l` on macOS), with requests, RPS, and
  latency percentiles parsed from the engine's own summary (k6 text summary,
  locust `--csv` stats, perfscale's uniform summary lines). Single-run:
  directional, not statistically tight.
- **Beware fixed-duration wall time**: every scenario runs the same
  duration, so overhead-suite wall times are all ≈ the duration itself.
  Relative numbers near 1.00 prove the wrapper adds nothing; *throughput*
  numbers are where engines actually differ.
- **Shared CPU**: the load generator and `perfscale serve` share one
  machine. Saturation ceilings include the target's cost; if two engines
  plateau at similar RPS, suspect the target/CPU, not the engine.

## Running locally

```sh
cargo build --release
./scripts/bench.sh                                   # all suites, 10 VUs, 15s, 5 runs
VUS=50 DURATION=30s ./scripts/bench.sh
SUITES="yaml" YAML_DURATION=5s ./scripts/bench.sh     # just the native-engine suite
OUTPUT=report.md RESULTS=results.json ./scripts/bench.sh
```

| Variable | Default | Description |
|---|---|---|
| `SUITES` | all but `specjbb` | Space-separated suite list; an unknown name fails the run (see table above) |
| `APPS` | `k6 jmeter locust sytester gcannon zrk oha h2load` | Competitor engines whose rows join the tables (space-separated; perfscale's own rows always run; `k6` also gates the xk6-sql / xk6-nats builds). An unknown name fails the run |
| `VUS` | `10` | Virtual users per scenario |
| `DURATION` | `15s` | Run length for `overhead`/`throughput` |
| `WARMUP` | `1` | hyperfine warmup runs (discarded, not shown) |
| `RUNS` | `5` | hyperfine measured runs per scenario |
| `STARTUP_DURATION` / `STARTUP_RUNS` | `1s` / `5` | Startup-suite run length / samples |
| `SCALING_VUS` / `SCALING_DURATION` | `10 50 200` / `10s` | VU sweep points / per-point length |
| `SAT_VUS` / `SAT_DURATION` | `256` / `15s` | Saturation VUs / run length |
| `LAT_RATE` / `LAT_CONNS` / `LAT_DURATION` | `10000` / `256` / `20s` | Latency suite: fixed rate (req/s), connections = perfscale VUs, hold length (perfscale adds a 1s ramp). In CI: the `latency_rate` / `latency_duration` workflow inputs |
| `YAML_DURATION` / `TLS_DURATION` | `10s` / `10s` | Per-scenario length in those suites |
| `LIB_DURATION` / `GRPC_DURATION` / `GQL_DURATION` | `10s` each | Per-scenario length in the library / grpc / graphql suites |
| `WS_DURATION` / `WS_ROUNDS` | `10s` / `10` | ws-suite run length / echo round-trips per connection |
| `BOUNDARY_DURATION` / `BOUNDARY_LADDER` / `BOUNDARY_ERR_PCT` | `30s` / `5000 15000 30000` / `1` | boundary-suite per-rung ramp length / VU ceilings / error-rate threshold in percent |
| `BOUNDARY_MAX_VUS` | unset | Single-rung override for `BOUNDARY_LADDER` (legacy spelling) |
| `BOUNDARY_JMETER_HEAP` | `-Xms512m -Xmx4g` | JMeter heap on the high-VU boundary rungs |
| `DB_DURATION` / `DB_WARM_QUERIES` / `DB_TX_CYCLES` | `10s` / `10` / `5` | db-suite per-scenario length / queries per warm iteration / tx cycles per iteration |
| `BENCH_PG_DSN` | `postgres://postgres:perfscale@127.0.0.1:5432/postgres` | PostgreSQL DSN for the db suite |
| `BENCH_PG_JDBC_JAR` | autodetected from JMeter's `lib/` | PostgreSQL JDBC driver jar for the JMeter db row |
| `K6_SQL_BIN` | `target/xk6-sql/k6` | Custom k6 with the xk6-sql extension for the db-suite k6 row (built by the bench workflow) |
| `PUBSUB_DURATION` / `PUBSUB_PAYLOAD_BYTES` | `10s` / `256` | pubsub-suite per-scenario length / message payload size in bytes |
| `BENCH_NATS_URL` | `nats://127.0.0.1:4222` | NATS broker URL for the pubsub suite's nats rows |
| `K6_NATS_BIN` | `target/xk6-nats/k6` | Custom k6 with the xk6-nats extension for the pubsub-suite k6 rows (built by the bench workflow) |
| `LLM_DURATION` / `LLM_MAX_TOKENS` / `LLM_PORT` | `10s` / `16` / `18088` | llm-suite run length / completion tokens per request / local mock port |
| `SYT_RATE` / `SYT_WARMUP` / `SYT_MAX_VUS` | `10000` / `5s` / `256` | TPS the SyTester rows offer / its warm-up length / its gRPC sender pool |
| `SYTESTER_JAR` / `SYTESTER_JAVA` / `SYT_PORT` | `target/sytester/SyTester.jar` / `java` / `18997` | SyTester release jar / Java 21+ binary / its REST port |
| `SPECJBB_HOME` / `SPECJBB_JAR` | unset | SPECjbb2015 kit root / direct jar path — required for the opt-in `specjbb` suite (not bundled or downloaded) |
| `SPECJBB_JAVA` / `SPECJBB_MODE` | `java` / `COMPOSITE` | java launcher / run mode for the specjbb suite |
| `SPECJBB_JAVA_ARGS` / `SPECJBB_ARGS` / `SPECJBB_RESULTS_DIR` | unset / unset / `./specjbb-artifacts*` | extra JVM flags / extra benchmark args / where the console log and SPEC report tree are preserved |
| `RENAISSANCE_JAR` | `target/renaissance/renaissance-mit-0.16.2.jar` | pinned Renaissance MIT jar path (CI caches + checksum-verifies it; locally download it yourself) |
| `RENAISSANCE_BENCHMARKS` / `RENAISSANCE_RUN_SECONDS` | `finagle-http` / `60` | space-separated benchmark list / measured seconds per benchmark (harness `--run-seconds`) |
| `RENAISSANCE_JAVA` / `RENAISSANCE_JAVA_ARGS` / `RENAISSANCE_ARGS` / `RENAISSANCE_RESULTS_DIR` | `java` (needs 11+) / unset / unset / `./renaissance-artifacts*` | java launcher / extra JVM flags / extra harness args / where the console log and native JSON are preserved |
| `SRC_VUS` / `SRC_DURATION` / `SRC_PORT_RANGE` / `SRC_IPS_COUNT` | `6000` / `20s` / `50000 53999` / `4` | sourceips-suite VUs (one standing connection each) / run length / narrowed ephemeral range / loopback source addresses of the multi-IP row |
| `SV_DURATION` / `SV_PREFILL` | `10s` / `100000` | sharedvars-suite per-row length / drain-scenario queue prefill |
| `K6_KV_BIN` | `target/xk6-kv/k6` | Custom k6 with the xk6-kv extension for the sharedvars-suite k6 rows (built by the bench workflow) |
| `BENCH_STRICT` | `0` (`1` in CI) | Fail the run (exit 1, after the report is written) when a row's metrics don't parse or a perfscale shared-variables correctness check fails |
| `PORT` / `TLS_PORT` | `18999` / `18998` | Ports for the throwaway serve targets |
| `OUTPUT` | `bench-report.md` | Markdown report path |
| `RESULTS` | `bench-results.json` | Machine-readable results (regression tracking input) |
| `PERFSCALE_BIN` | `target/release/perfscale` | Binary under test; builds it if missing |

## Running on CI (canonical)

The [`bench` workflow](../.github/workflows/bench.yml) runs on
`ubuntu-latest` — a fixed runner class, which removes local-machine variance:

- **manually**: GitHub → Actions → `bench` → *Run workflow* (inputs: `vus`,
  `duration`, `runs`, `suites`, `graphql_duration`)
- **weekly**: scheduled Monday 04:00 UTC as a perf-regression drift check

The job summary carries an Environment table (OS/CPU/threads/RAM/swap) and a
Software table (perfscale/k6/locust/jmeter/java/hyperfine versions) ahead of
the results.
The `bench-report` artifact (kept 90 days) holds the markdown report plus
`bench-results.json`.

### Regression tracking

Each CI run downloads the previous successful run's `bench-results.json` and
appends a delta table (`scripts/bench_compare.py`) to the summary: RPS,
latency, RSS, startup overhead, and criterion means, with changes beyond
±15% flagged. Runners are shared hardware, so regressions **warn** rather
than fail the job — treat a flag as "look here", confirmed by re-running.

## Reading the numbers

- `overhead`: near-1.00 relative wall time = the wrapper is free at that
  duration. Real engine differences are in `throughput`.
- `throughput`: compare RPS and percentiles; `CPU per req` normalizes CPU
  cost by work actually done (an engine using 2× CPU while serving 10× RPS
  is *more* efficient, not less).
- `startup`: `vs native` is the wrapper's own cost; `vs ideal` includes the
  engine's startup too.
- Never compare across machines or CI runs — only within one report (the
  delta table compares across runs *on the same runner class*, which is as
  close as it gets).

### Reading `IO ops` (`in` / `out`)

`N in / M out` is the filesystem operation count from the `/usr/bin/time`
pass:

- **`in`** — read operations: blocks fetched *from* the filesystem (loading
  scripts/configs, paging in binaries). `0 in` is normal on a warm run —
  everything is already in the page cache. A cold first run shows non-zero
  `in` (k6 paging its binary in, for example).
- **`out`** — write operations: blocks written *to* the filesystem (temp
  scripts, locust's `--csv` stats, logs).

IO ops units differ by OS (GNU time counts fs blocks on Linux; BSD time
counts block operations on macOS), so the same number does **not** mean the
same bytes across systems — only compare within one report.
