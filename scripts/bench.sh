#!/usr/bin/env bash
set -euo pipefail

# Engine comparison scenarios hit the same `perfscale serve` endpoints, so
# gaps between a `perfscale (*)` row and its native counterpart are perfscale's
# wrapping overhead, not the underlying tool. The standalone specjbb and
# renaissance suites run their own JVM benchmarks instead.
#
# Suites (select with SUITES="..."; default runs all but the opt-in specjbb):
#   overhead    – wall-clock at the configured duration (hyperfine). With a
#                 fixed test duration this mostly proves the wrapper adds no
#                 wall time; throughput differences live in `throughput`.
#   throughput  – one instrumented run per scenario: requests, RPS, latency
#                 percentiles, CPU, CPU-per-request, peak RSS, IO ops.
#   startup     – hyperfine at a 1s duration, where wrapper startup cost is
#                 visible instead of drowned by the test duration.
#   scaling     – VU sweep per engine: RPS / p95 / RSS / CPU as VUs grow.
#   saturation  – high-VU short run per engine: approximate max RPS.
#   latency     – fixed arrival rate (LAT_RATE req/s over LAT_CONNS
#                 connections/VUs for LAT_DURATION): coordinated-omission-
#                 corrected latency, i.e. measured from each request's
#                 *scheduled* start. zrk (-R, open model) vs perfscale
#                 `arrival.co_correct: true` vs perfscale's default
#                 drop-on-saturation arrival (whose dropped column is the
#                 latency the other two report instead).
#   yaml        – native engine step scenarios: GET, GET+check, POST JSON,
#                 multi-step with interpolation.
#   ws          – WebSocket echo: same-connection round-trips against the
#                 serve target's /ws endpoint — messages/sec and RTT (k6 +
#                 native engine; locust has no built-in WS support).
#   boundary    – ladder of VU ceilings (BOUNDARY_LADDER, default
#                 "5000 15000 30000"): every engine ramps 0→ceiling over
#                 BOUNDARY_DURATION at each rung until its cumulative error
#                 rate crosses BOUNDARY_ERR_PCT percent (default 1%) or the
#                 process dies (OOM counts — recorded as the boundary). An
#                 engine that crossed stops climbing; the rest continue.
#                 BOUNDARY_MAX_VUS, when set, replaces the ladder with a
#                 single rung (backwards-compatible override).
#   tls         – engines against `perfscale serve --tls` (self-signed HTTPS).
#   library     – native engine with a WASM value-generator library
#                 (`${hello.greet(...)}` from the SDK hello component):
#                 hyperfine at 1s shows per-run compile (cold cache) vs the
#                 burn cache (perfscale install), plus instrumented runs for
#                 per-call cost against a no-library and a `@std/random`
#                 builtin baseline.
#   reporter    – YAML std/log with no reporter, summary-only 0.1/0.2 WASM
#                 reporters, and an opt-in tracing reporter. The tracing row
#                 queues onIteration + onStep + onStdout per iteration.
#   grpc        – native unary calls against the repo's grpc_echo_server:
#                 cold one-shot calls, a reused channel, and bidi streaming.
#   raw         – raw TCP connection+echo exchanges and UDP datagram echoes
#                 against the repo's raw_echo_server example.
#   tpc         – TPC-A/B bank-debit transactions on a shared SQLite file.
#   graphql     – the same GraphQL POST four ways against the repo's
#                 graphql_server example: `std/graphql@v1` (document parse +
#                 schema validation; introspection on, fetched once per run),
#                 `std/http@v1` (transport only), and the stock k6 script
#                 natively and wrapped.
#   db          – SQL suite: native `std/db-*@v1` scenarios against PostgreSQL
#                 at BENCH_PG_DSN (cold connect+query per iteration, warm
#                 VU-scoped connections — one per VU, reused across iterations
#                 — plus transactions and a prepared+store_rows:false tuned
#                 row, with a store_rows:true twin isolating the per-row JSON
#                 materialization cost), and the same warm SELECT 1 shape from
#                 locust
#                 (psycopg2), JMeter (JDBC) and k6 — the k6 row needs a
#                 custom binary with the xk6-sql extension (K6_SQL_BIN;
#                 built by the bench workflow), stock k6 has no SQL module.
#                 PostgreSQL competitor rows share one real server. Separate
#                 MySQL cold/warm rows and SQLite cold/warm/prepared baselines
#                 cover the other native SQL drivers.
#   sourceips   – std/http@v1 `source_ips`: standing keep-alive connections
#                 (SRC_VUS, `pool: dedicated`) against a narrowed ephemeral
#                 port range (SRC_PORT_RANGE, machine-wide sysctl, restored
#                 after) from 1 source IP vs SRC_IPS_COUNT loopback
#                 addresses — peak established connections and connect
#                 errors. Linux + passwordless sudo (CI); skipped otherwise.
#   pubsub      – pub/sub: native `std/pubsub@v1` publish and pub/sub
#                 roundtrip (e2e latency) against a NATS broker at
#                 BENCH_NATS_URL, plus k6 rows via a custom binary with
#                 the xk6-nats extension (ydarias API, rongfengliang fork;
#                 K6_NATS_BIN, built by the bench workflow) — stock k6 has no
#                 NATS module. Every row drives the same broker (no
#                 in-process driver rows): the comparison must share the
#                 external dependency. perfscale's
#                 nats driver connects per exchange (a documented posture:
#                 connect cost is part of the measurement), so the k6 side
#                 gets both a warm row (connection per VU) and a cold row
#                 (connect per iteration, the fair twin).
#   renaissance – Renaissance MIT suite (JVM workloads; default finagle-http,
#                 RENAISSANCE_BENCHMARKS selects others), bounded by
#                 RENAISSANCE_RUN_SECONDS (default 60) measured seconds per
#                 benchmark via scripts/bench_renaissance.sh; the pinned MIT
#                 jar is checksum-verified by CI (target/renaissance/).
#   specjbb     – OPT-IN (never in the default suite list): SPECjbb2015, a
#                 separate commercial Java benchmark — not an HTTP target or
#                 load-generator competitor. The kit is not bundled or
#                 downloaded; supply it via SPECJBB_HOME or SPECJBB_JAR (plus
#                 SPECJBB_JAVA / SPECJBB_MODE, default COMPOSITE / optional
#                 SPECJBB_JAVA_ARGS / SPECJBB_ARGS). Runs the official jar to
#                 completion via scripts/bench_specjbb2015.sh and reports
#                 max-jOPS / critical-jOPS (Java operations/s — NOT HTTP RPS)
#                 plus mode, duration, CPU and peak RSS. When explicitly
#                 selected with an invalid kit path the bench FAILS — no fake
#                 success.
#
#   llm         – OpenAI and Anthropic streaming plus OpenAI non-streaming
#                 completions against examples/llm-mock.py. Reports request
#                 throughput, TTFT, token rate and token counts without a GPU
#                 or an external API key.
#
# JMeter joins only the hyperfine suites (overhead/startup): its non-GUI
# console summary has no percentiles, so it is not part of the throughput
# table.
#
# SyTester (gitverse.ru/sbertech/sytester) rows join the throughput,
# saturation, grpc and db tables like any other competitor engine, whenever
# Java 21+ (SYTESTER_JAVA) and the release jar (SYTESTER_JAR, downloaded by
# the bench workflow) are available. SyTester has no VU model, so its rows
# offer its maximum fixed rate (SYT_RATE, default 10000 TPS — the plan
# schema's ceiling). One JVM per row, driven over its REST API (boot →
# warm-up → measured plan → report → kill); CPU/RSS cover the JVM lifetime.
#
# APPS selects the competitor engines (default: all of "k6 jmeter locust
# sytester gcannon zrk oha h2load"; perfscale's own rows always run). An unknown suite or app name
# is an error (exit 2).
# Scenarios whose engine isn't selected or isn't on PATH are skipped, not
# failed. hyperfine is
# required only for the overhead/startup suites.
#
# Outputs: $OUTPUT (markdown report) and $RESULTS (machine-readable JSON,
# consumed by scripts/bench_compare.py for regression tracking).

VUS="${VUS:-10}"
DURATION="${DURATION:-15s}"
WARMUP="${WARMUP:-1}"
RUNS="${RUNS:-5}"
PORT="${PORT:-18999}"
TLS_PORT="${TLS_PORT:-18998}"
OUTPUT="${OUTPUT:-bench-report.md}"
RESULTS="${RESULTS:-bench-results.json}"
KNOWN_SUITES="overhead throughput startup scaling saturation latency yaml ws boundary tls library reporter grpc raw http2 http3 tpc graphql db pubsub sharedvars sourceips renaissance llm specjbb"
# specjbb is deliberately excluded from the default: it is opt-in only (a
# separate commercial benchmark whose kit the caller must supply).
DEFAULT_SUITES="overhead throughput startup scaling saturation latency yaml ws boundary tls library reporter grpc raw http2 http3 tpc graphql db pubsub sharedvars sourceips renaissance llm"
SUITES="${SUITES:-$DEFAULT_SUITES}"
# Competitor engines whose rows join the tables, space-separated (perfscale's
# own rows always run). k6 also gates its custom xk6-sql / xk6-nats builds.
KNOWN_APPS="k6 jmeter locust sytester gcannon zrk oha h2load"
APPS="${APPS:-$KNOWN_APPS}"

STARTUP_DURATION="${STARTUP_DURATION:-1s}"
STARTUP_RUNS="${STARTUP_RUNS:-5}"
SCALING_VUS="${SCALING_VUS:-10 50 200}"
SCALING_DURATION="${SCALING_DURATION:-10s}"
SAT_VUS="${SAT_VUS:-256}"
SAT_DURATION="${SAT_DURATION:-15s}"
LAT_RATE="${LAT_RATE:-10000}"
LAT_CONNS="${LAT_CONNS:-256}"
LAT_DURATION="${LAT_DURATION:-20s}"
YAML_DURATION="${YAML_DURATION:-10s}"
TLS_DURATION="${TLS_DURATION:-10s}"
WS_DURATION="${WS_DURATION:-10s}"
WS_ROUNDS="${WS_ROUNDS:-10}"
BOUNDARY_DURATION="${BOUNDARY_DURATION:-30s}"
# Ladder of ramp ceilings for the boundary suite; an explicit
# BOUNDARY_MAX_VUS replaces the ladder with a single rung (legacy override).
BOUNDARY_LADDER="${BOUNDARY_MAX_VUS:-${BOUNDARY_LADDER:-5000 15000 30000}}"
BOUNDARY_ERR_PCT="${BOUNDARY_ERR_PCT:-1}"
# JMeter heap for the high-VU boundary rungs (the default 1g OOMs well below
# 30k threads; ubuntu-latest runners have 16 GB).
BOUNDARY_JMETER_HEAP="${BOUNDARY_JMETER_HEAP:--Xms512m -Xmx4g}"
LIB_DURATION="${LIB_DURATION:-10s}"
LIB_STARTUP_DURATION="${LIB_STARTUP_DURATION:-1s}"
LIB_RUNS="${LIB_RUNS:-5}"
REPORTER_DURATION="${REPORTER_DURATION:-10s}"
GRPC_DURATION="${GRPC_DURATION:-10s}"
GRPC_WARM_CALLS="${GRPC_WARM_CALLS:-10}"
GRPC_STREAM_MESSAGES="${GRPC_STREAM_MESSAGES:-10}"
RAW_DURATION="${RAW_DURATION:-10s}"
RAW_PAYLOAD_BYTES="${RAW_PAYLOAD_BYTES:-256}"
LLM_DURATION="${LLM_DURATION:-10s}"
LLM_PORT="${LLM_PORT:-18088}"
LLM_MAX_TOKENS="${LLM_MAX_TOKENS:-16}"
TPC_DURATION="${TPC_DURATION:-10s}"
GQL_DURATION="${GQL_DURATION:-10s}"
# sourceips suite: standing keep-alive connections (one per VU) against a
# deliberately narrowed ephemeral port range, from 1 source IP vs
# SRC_IPS_COUNT loopback addresses. SRC_VUS must exceed the range for the
# 1-IP row to hit the ceiling; SRC_PORT_RANGE is "first last".
SRC_VUS="${SRC_VUS:-6000}"
SRC_DURATION="${SRC_DURATION:-20s}"
SRC_PORT_RANGE="${SRC_PORT_RANGE:-50000 53999}"
SRC_IPS_COUNT="${SRC_IPS_COUNT:-4}"
DB_DURATION="${DB_DURATION:-10s}"
# Warm db scenarios: queries per iteration after one persistent connect, and
# tx cycles (begin+query+commit) per iteration.
DB_WARM_QUERIES="${DB_WARM_QUERIES:-10}"
DB_TX_CYCLES="${DB_TX_CYCLES:-5}"
BENCH_PG_DSN="${BENCH_PG_DSN:-postgres://postgres:perfscale@127.0.0.1:5432/postgres}"
BENCH_MYSQL_DSN="${BENCH_MYSQL_DSN:-mysql://root:perfscale@127.0.0.1:3306/perfscale}"
# Custom k6 binary with the xk6-sql extension + postgres driver, used ONLY by
# the db suite's `k6 (xk6-sql)` row — every other k6 scenario keeps using the
# stock binary. Built by the bench workflow (see bench.yml); local runs skip
# the row when the binary is absent. Resolved after ROOT below.
K6_SQL_BIN="${K6_SQL_BIN:-}"
# pubsub suite: fixed-size payload per message and the NATS broker the nats
# rows publish to. K6_NATS_BIN mirrors K6_SQL_BIN — a custom k6 with the
# xk6-nats extension, used ONLY by the pubsub suite's k6 rows
# (resolved after ROOT below; built by the bench workflow).
PUBSUB_DURATION="${PUBSUB_DURATION:-10s}"
# sharedvars suite: per-row length and the drain scenario's queue prefill.
# K6_KV_BIN mirrors K6_SQL_BIN — a custom k6 with the xk6-kv extension, used
# ONLY by the sharedvars suite's k6 rows (resolved after ROOT below; built by
# the bench workflow).
SV_DURATION="${SV_DURATION:-10s}"
SV_PREFILL="${SV_PREFILL:-100000}"
K6_KV_BIN="${K6_KV_BIN:-}"
# BENCH_STRICT=1 (the CI default): a measured row whose metrics don't parse,
# or a perfscale correctness check that fails, fails the whole run (exit 1)
# instead of leaving a "—" row and a warning nobody reads.
BENCH_STRICT="${BENCH_STRICT:-0}"
PUBSUB_PAYLOAD_BYTES="${PUBSUB_PAYLOAD_BYTES:-256}"
BENCH_NATS_URL="${BENCH_NATS_URL:-nats://127.0.0.1:4222}"
K6_NATS_BIN="${K6_NATS_BIN:-}"
# SyTester rows: the TPS SyTester offers (its plan schema caps tps at
# 10000), its REST port, and its gRPC sender pool size. SYTESTER_JAR is resolved
# after ROOT below.
SYT_RATE="${SYT_RATE:-10000}"
SYT_PORT="${SYT_PORT:-18997}"
SYT_MAX_VUS="${SYT_MAX_VUS:-256}"
# SyTester warm-up run at the same rate before the measured one (JIT, lazy
# init); 0s disables it. Its CPU still lands in the row's resource columns.
SYT_WARMUP="${SYT_WARMUP:-5s}"
SYTESTER_JAR="${SYTESTER_JAR:-}"
SYTESTER_JAVA="${SYTESTER_JAVA:-java}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${PERFSCALE_BIN:-$ROOT/target/release/perfscale}"
METRICS="python3 $ROOT/scripts/bench_metrics.py"

if [[ ! -x "$BIN" ]]; then
  echo "building perfscale (release)..." >&2
  cargo build --release --manifest-path "$ROOT/Cargo.toml"
fi

# Native runs are quiet by default since `run --verbose` exists; the rows
# below that historically measured per-request logging pass it explicitly
# so their numbers stay comparable across versions.
LOUD=""
if "$BIN" run --help 2>/dev/null | grep -q -- '--verbose'; then
  LOUD="--verbose"
fi
WORKDIR="$(mktemp -d)"
RESULTS_D="$WORKDIR/results"
mkdir -p "$RESULTS_D"
SERVE_PID=""
TLS_SERVE_PID=""
GRPC_SERVE_PID=""
RAW_SERVE_PID=""
H2_SERVE_PID=""
H3_SERVE_PID=""
GQL_SERVE_PID=""
LLM_SERVE_PID=""
SRC_ORIG_RANGE=""
cleanup() {
  # sourceips suite narrows a machine-wide sysctl — always put it back.
  [[ -n "$SRC_ORIG_RANGE" ]] && sudo -n sysctl -qw net.ipv4.ip_local_port_range="$SRC_ORIG_RANGE" 2>/dev/null || true
  [[ -n "$SERVE_PID" ]] && kill "$SERVE_PID" 2>/dev/null || true
  [[ -n "$TLS_SERVE_PID" ]] && kill "$TLS_SERVE_PID" 2>/dev/null || true
  [[ -n "$GRPC_SERVE_PID" ]] && kill "$GRPC_SERVE_PID" 2>/dev/null || true
  [[ -n "$RAW_SERVE_PID" ]] && kill "$RAW_SERVE_PID" 2>/dev/null || true
  [[ -n "$H2_SERVE_PID" ]] && kill "$H2_SERVE_PID" 2>/dev/null || true
  [[ -n "$H3_SERVE_PID" ]] && kill "$H3_SERVE_PID" 2>/dev/null || true
  [[ -n "$GQL_SERVE_PID" ]] && kill "$GQL_SERVE_PID" 2>/dev/null || true
  [[ -n "$LLM_SERVE_PID" ]] && kill "$LLM_SERVE_PID" 2>/dev/null || true
  rm -rf "$WORKDIR"
}
trap cleanup EXIT

TARGET="http://127.0.0.1:${PORT}"
TLS_TARGET="https://127.0.0.1:${TLS_PORT}"

has_suite() { case " $SUITES " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
has_app() { case " $APPS " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
# A typo in SUITES/APPS would silently drop a suite or an engine from the
# report — fail fast. $1 variable name, $2 its value, $3 known names,
# $4 what one name is (for the message).
check_names() {
  local name
  for name in $2; do
    case " $3 " in
      *" $name "*) ;;
      *) echo "unknown $4 '$name' in $1 (known: $3)" >&2; exit 2 ;;
    esac
  done
}
check_names SUITES "$SUITES" "$KNOWN_SUITES" suite
check_names APPS "$APPS" "$KNOWN_APPS" app
HAS_HYPERFINE=0
# probe_app $1 app (= binary name) → 1 when selected in APPS and on PATH.
probe_app() {
  if ! has_app "$1"; then
    echo "skipping $1 scenarios: not in APPS" >&2
    echo 0
  elif ! command -v "$1" >/dev/null 2>&1; then
    echo "skipping $1 scenarios: $1 not on PATH" >&2
    echo 0
  else
    echo 1
  fi
}
HAS_K6=$(probe_app k6)
HAS_LOCUST=$(probe_app locust)
HAS_JMETER=$(probe_app jmeter)
# gcannon (github.com/MDA2AV/gcannon): HttpArena's io_uring HTTP/1.1 load
# generator — Linux only, built by the bench workflow.
HAS_GCANNON=$(probe_app gcannon)
# zrk (github.com/zoxy-io/zrk): HttpArena's open-model, CO-corrected HTTP
# generator (its Latency-1M profile) — runs --closed in throughput/saturation
# and -R (fixed rate) in the latency suite.
HAS_ZRK=$(probe_app zrk)
# oha (github.com/hatoo/oha, Rust/hyper) and h2load (nghttp2): independent
# HTTP/1.1 + HTTP/2 clients for the http2 suite. oha's HTTP/3 needs a build
# with the `http3` feature (OHA_H3_BIN); the release binary has no QUIC.
HAS_OHA=$(probe_app oha)
HAS_H2LOAD=$(probe_app h2load)
OHA_H3_BIN="${OHA_H3_BIN:-$ROOT/target/oha-h3/bin/oha}"
command -v hyperfine >/dev/null 2>&1 && HAS_HYPERFINE=1

# perfscale's wasm engine (scripts/build-wasm.sh nodejs) under node — the
# shape advent-of-load runs inside WebContainers. HTTP goes through node's
# fetch, so the delta against `perfscale (yaml)` is the wasm + fetch tax.
WASM_CLI="${WASM_CLI:-$ROOT/target/perfscale-wasm-nodejs/cli.cjs}"
HAS_WASM=0
if command -v node >/dev/null 2>&1 && [[ -f "$WASM_CLI" ]]; then
  HAS_WASM=1
else
  echo "skipping wasm scenarios: no node or $WASM_CLI (./scripts/build-wasm.sh nodejs)" >&2
fi

# ---------------------------------------------------------------------------
# Servers
# ---------------------------------------------------------------------------

wait_for() { # $1 url, $2 extra curl flags
  for _ in $(seq 1 50); do
    curl -fs ${2:-} "$1" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  return 1
}

"$BIN" serve --port "$PORT" >"$WORKDIR/serve.log" 2>&1 &
SERVE_PID=$!
if ! wait_for "$TARGET/health"; then
  echo "perfscale serve never came up:" >&2
  cat "$WORKDIR/serve.log" >&2
  exit 1
fi

HAS_TLS=0
if has_suite tls || has_suite http2; then
  if "$BIN" serve --help 2>/dev/null | grep -q -- '--tls'; then
    "$BIN" serve --port "$TLS_PORT" --tls >"$WORKDIR/serve-tls.log" 2>&1 &
    TLS_SERVE_PID=$!
    if wait_for "$TLS_TARGET/health" "-k"; then
      HAS_TLS=1
    else
      echo "skipping tls suite: serve --tls never came up" >&2
    fi
  else
    echo "skipping tls suite: this perfscale binary has no 'serve --tls'" >&2
  fi
fi

HAS_WS=0
if has_suite ws; then
  if "$BIN" serve --help 2>/dev/null | grep -q -- '/ws'; then
    HAS_WS=1
  else
    echo "skipping ws suite: this perfscale binary's serve has no /ws endpoint" >&2
  fi
fi

# TCP port probe for the non-HTTP fixture servers (gRPC/GraphQL examples,
# PostgreSQL).
wait_for_port() { # $1 host, $2 port
  for _ in $(seq 1 50); do
    (echo >/dev/tcp/"$1"/"$2") >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  return 1
}

# library suite fixture: the SDK hello example compiled to a wasm32-wasip2
# component. Built on demand into the shared fixtures target dir (cached in
# CI by the rust cache); skipped when the target toolchain is unavailable.
LIB_WASM="$ROOT/target/wasm-libs-fixtures/wasm32-wasip2/release/perfscale_hello_library.wasm"
HAS_LIB=0
if has_suite library; then
  if [[ -f "$LIB_WASM" ]]; then
    HAS_LIB=1
  elif command -v rustup >/dev/null 2>&1 \
    && rustup target list --installed 2>/dev/null | grep -qx wasm32-wasip2; then
    echo "building the hello library fixture (wasm32-wasip2)..." >&2
    if cargo build --release --target wasm32-wasip2 \
      --manifest-path "$ROOT/crates/perfscale-library-sdk/examples/hello/Cargo.toml" \
      --target-dir "$ROOT/target/wasm-libs-fixtures" >&2; then
      HAS_LIB=1
    fi
  fi
  [[ "$HAS_LIB" == 1 ]] || echo "skipping library suite: hello fixture unavailable (rustup target add wasm32-wasip2)" >&2
fi

REPORTER_FINAL_WASM="$ROOT/target/wasm-reporter-fixtures/wasm32-wasip2/release/perfscale_reporter_example.wasm"
REPORTER_LIFECYCLE_WASM="$ROOT/target/wasm-reporter-fixtures/wasm32-wasip2/release/perfscale_lifecycle_reporter_benchmark.wasm"
HAS_REPORTERS=0
if has_suite reporter; then
  if [[ -f "$REPORTER_FINAL_WASM" && -f "$REPORTER_LIFECYCLE_WASM" ]]; then
    HAS_REPORTERS=1
  elif command -v rustup >/dev/null 2>&1 \
    && rustup target list --installed 2>/dev/null | grep -qx wasm32-wasip2; then
    echo "building the reporter fixtures (wasm32-wasip2)..." >&2
    if cargo build --release --target wasm32-wasip2 \
      --manifest-path "$ROOT/crates/perfscale-library-sdk/examples/reporter/Cargo.toml" \
      --target-dir "$ROOT/target/wasm-reporter-fixtures" >&2 \
      && cargo build --release --target wasm32-wasip2 \
      --manifest-path "$ROOT/crates/perfscale-library-sdk/examples/lifecycle-reporter-benchmark/Cargo.toml" \
      --target-dir "$ROOT/target/wasm-reporter-fixtures" >&2; then
      HAS_REPORTERS=1
    fi
  fi
  [[ "$HAS_REPORTERS" == 1 ]] || echo "skipping reporter suite: fixtures unavailable (rustup target add wasm32-wasip2)" >&2
fi

# grpc/graphql suite targets: the repo's example servers, built on demand.
# Both are dev tools under crates/perfscale-core/examples.
example_bin() { # $1 example name → path (building if missing)
  local path="$ROOT/target/release/examples/$1"
  if [[ ! -x "$path" ]]; then
    echo "building the $1 example (release)..." >&2
    cargo build --release -p perfscale-core --example "$1" \
      --manifest-path "$ROOT/Cargo.toml" >&2 || return 1
  fi
  echo "$path"
}

GRPC_ADDR="127.0.0.1:50051"
HAS_GRPC=0
if has_suite grpc; then
  if grpc_bin=$(example_bin grpc_echo_server); then
    "$grpc_bin" "$GRPC_ADDR" >"$WORKDIR/grpc-serve.log" 2>&1 &
    GRPC_SERVE_PID=$!
    if wait_for_port 127.0.0.1 "${GRPC_ADDR##*:}"; then
      HAS_GRPC=1
    else
      echo "skipping grpc suite: grpc_echo_server never came up" >&2
    fi
  else
    echo "skipping grpc suite: failed to build grpc_echo_server" >&2
  fi
fi

RAW_ADDR="127.0.0.1:50052"
HAS_RAW=0
if has_suite raw; then
  if raw_bin=$(example_bin raw_echo_server); then
    "$raw_bin" "$RAW_ADDR" >"$WORKDIR/raw-serve.log" 2>&1 &
    RAW_SERVE_PID=$!
    if wait_for_port 127.0.0.1 "${RAW_ADDR##*:}"; then
      HAS_RAW=1
    else
      echo "skipping raw suite: raw_echo_server never came up" >&2
    fi
  else
    echo "skipping raw suite: failed to build raw_echo_server" >&2
  fi
fi

H2_ADDR="127.0.0.1:50053"
HAS_H2=0
# The http3 suite's netem rows compare against HTTP/2 prior knowledge, so
# h2_server and its YAML are needed for `SUITES=http3` alone too.
if has_suite http2 || has_suite http3; then
  if h2_bin=$(example_bin h2_server); then
    "$h2_bin" "$H2_ADDR" >"$WORKDIR/h2-serve.log" 2>&1 &
    H2_SERVE_PID=$!
    if wait_for_port 127.0.0.1 "${H2_ADDR##*:}"; then
      HAS_H2=1
    else
      echo "skipping http2 suite: h2_server never came up" >&2
    fi
  else
    echo "skipping http2 suite: failed to build h2_server" >&2
  fi
fi

H3_ADDR="127.0.0.1:50054"
H3_MULTIPLEX_VUS="${H3_MULTIPLEX_VUS:-100}"
H3_LOSS_RATE="${H3_LOSS_RATE:-1}"
H3_NETEM_DELAY="${H3_NETEM_DELAY:-20ms}"
HAS_H3=0
if has_suite http3; then
  if h3_bin=$(example_bin h3_server); then
    "$h3_bin" "$H3_ADDR" >"$WORKDIR/h3-serve.log" 2>&1 &
    H3_SERVE_PID=$!
    if kill -0 "$H3_SERVE_PID" 2>/dev/null; then
      HAS_H3=1
    else
      echo "skipping http3 suite: h3_server never came up" >&2
    fi
  else
    echo "skipping http3 suite: failed to build h3_server" >&2
  fi
fi

if has_suite http3; then
  cat >"$WORKDIR/yaml-http3.yaml" <<EOF
steps:
  - name: HTTP/3 health
    use: std/http@v1
    with:
      url: https://$H3_ADDR/health
      version: http3
      insecure: true
    check:
      status: 200
      body_contains: ok
EOF
  cat >"$WORKDIR/yaml-http3-shared.yaml" <<EOF
steps:
  - name: HTTP/3 multiplexed health
    use: std/http@v1
    with:
      url: https://$H3_ADDR/health
      version: http3
      insecure: true
      pool: shared
    check:
      status: 200
      body_contains: ok
EOF
fi

if has_suite http2 || has_suite http3; then
  # HTTP/2 negotiated by ALPN over TLS — the same transport k6 / oha / h2load
  # use against serve --tls, so client costs compare like for like.
  cat >"$WORKDIR/yaml-http2-tls.yaml" <<EOF
steps:
  - name: HTTP/2 TLS health
    use: std/http@v1
    with:
      url: "${TLS_TARGET}/health"
      version: "http2"
      insecure: true
    check:
      status: 200
EOF
  for version in http1 http2-prior; do
    cat >"$WORKDIR/yaml-$version.yaml" <<EOF
steps:
  - name: HTTP $version health
    use: std/http@v1
    with:
      url: "http://${H2_ADDR}/health"
      version: "$version"
    check:
      status: 200
EOF
  done
fi

GQL_ADDR="127.0.0.1:4000"
HAS_GQL=0
if has_suite graphql; then
  if gql_bin=$(example_bin graphql_server); then
    "$gql_bin" >"$WORKDIR/gql-serve.log" 2>&1 &
    GQL_SERVE_PID=$!
    if wait_for_port 127.0.0.1 "${GQL_ADDR##*:}"; then
      HAS_GQL=1
    else
      echo "skipping graphql suite: graphql_server never came up" >&2
    fi
  else
    echo "skipping graphql suite: failed to build graphql_server" >&2
  fi
fi

LLM_TARGET="http://127.0.0.1:${LLM_PORT}"
HAS_LLM=0
if has_suite llm; then
  TTFT_MS=2 TOK_S=2000 FAIL_PCT=0 python3 "$ROOT/examples/llm-mock.py" \
    --port "$LLM_PORT" >"$WORKDIR/llm-serve.log" 2>&1 &
  LLM_SERVE_PID=$!
  if wait_for "$LLM_TARGET/health"; then
    HAS_LLM=1
  else
    echo "skipping llm suite: llm-mock.py never came up" >&2
  fi
fi

# db suite target: a PostgreSQL the caller provides (CI service container;
# BENCH_PG_DSN). Probed by host:port from the DSN — no engine changes.
# The DSN parts are also parsed out for the competitor scenarios (locust's
# psycopg2 connect string, JMeter's JDBC URL/credentials).
DB_HOSTPORT="${BENCH_PG_DSN##*@}"   # strip userinfo
DB_HOSTPORT="${DB_HOSTPORT%%/*}"    # strip /database
DB_USERINFO="${BENCH_PG_DSN#*://}"; DB_USERINFO="${DB_USERINFO%%@*}"
DB_USER="${DB_USERINFO%%:*}"; DB_PASS="${DB_USERINFO#*:}"
DB_NAME="${BENCH_PG_DSN##*/}"
HAS_DB=0
HAS_LOCUST_DB=0
HAS_JMETER_DB=0
if has_suite db; then
  if wait_for_port "${DB_HOSTPORT%%:*}" "${DB_HOSTPORT##*:}"; then
    HAS_DB=1
  else
    echo "skipping db suite: no PostgreSQL at $DB_HOSTPORT (BENCH_PG_DSN)" >&2
  fi
fi

MYSQL_HOSTPORT="${BENCH_MYSQL_DSN##*@}"
MYSQL_HOSTPORT="${MYSQL_HOSTPORT%%/*}"
HAS_MYSQL=0
if has_suite db; then
  if wait_for_port "${MYSQL_HOSTPORT%%:*}" "${MYSQL_HOSTPORT##*:}"; then
    HAS_MYSQL=1
  else
    echo "skipping MySQL db scenarios: no server at $MYSQL_HOSTPORT (BENCH_MYSQL_DSN)" >&2
  fi
fi

if [[ "$HAS_DB" == 1 && "$HAS_LOCUST" == 1 ]]; then
  # psycopg2 must be importable from locust's own interpreter (pipx inject
  # locust psycopg2-binary) — probe the shebang interpreter, then python3 as
  # a fallback for pip-installed locust.
  locust_bin="$(command -v locust)"
  locust_py="$(head -1 "$locust_bin" 2>/dev/null | sed -n 's/^#!//p' | awk '{print $1}')"
  if [[ -n "$locust_py" && -x "$locust_py" ]] \
    && "$locust_py" -c 'import psycopg2' >/dev/null 2>&1; then
    HAS_LOCUST_DB=1
  elif python3 -c 'import psycopg2' >/dev/null 2>&1; then
    HAS_LOCUST_DB=1
  else
    echo "skipping locust db scenario: psycopg2 not in locust's env (pipx inject locust psycopg2-binary)" >&2
  fi
fi

if [[ "$HAS_DB" == 1 && "$HAS_JMETER" == 1 ]]; then
  # JMeter's JDBC sampler needs the PostgreSQL JDBC driver on its lib path.
  PG_JDBC_JAR="${BENCH_PG_JDBC_JAR:-}"
  if [[ -z "$PG_JDBC_JAR" ]]; then
    jmeter_home="$(cd "$(dirname "$(command -v jmeter)")/.." 2>/dev/null && pwd)"
    PG_JDBC_JAR="$(ls "$jmeter_home"/lib/postgresql-*.jar 2>/dev/null | head -1 || true)"
  fi
  if [[ -n "$PG_JDBC_JAR" && -f "$PG_JDBC_JAR" ]]; then
    HAS_JMETER_DB=1
  else
    echo "skipping jmeter db scenario: no postgresql JDBC jar in JMeter's lib/ (BENCH_PG_JDBC_JAR)" >&2
  fi
fi

# The k6 db row needs a custom binary with the xk6-sql extension (stock k6
# has no SQL module). Default path matches what the bench workflow builds;
# K6_SQL_BIN overrides it. NOTE: this binary is deliberately NOT on the k6
# scenarios above — the stock k6 keeps serving every other suite, and the
# custom build's k6 core version may differ from the apt-installed one.
HAS_K6_SQL=0
K6_SQL_BIN="${K6_SQL_BIN:-$ROOT/target/xk6-sql/k6}"
if [[ "$HAS_DB" == 1 ]] && has_app k6; then
  if [[ -x "$K6_SQL_BIN" ]]; then
    HAS_K6_SQL=1
  else
    echo "skipping k6 (xk6-sql) db scenario: no custom binary at $K6_SQL_BIN (built by the bench workflow)" >&2
  fi
fi

# pubsub suite target: a NATS broker at BENCH_NATS_URL (CI service container;
# locally `docker run -d -p 4222:4222 nats:2.15-alpine`). Probed by host:port
# from the URL — the same posture as the db suite's BENCH_PG_DSN.
NATS_HOSTPORT="${BENCH_NATS_URL##*://}" # strip scheme
NATS_HOSTPORT="${NATS_HOSTPORT%%/*}"    # strip any path
HAS_NATS=0
if has_suite pubsub; then
  if wait_for_port "${NATS_HOSTPORT%%:*}" "${NATS_HOSTPORT##*:}"; then
    HAS_NATS=1
  else
    echo "skipping nats pubsub scenarios: no NATS broker at $NATS_HOSTPORT (BENCH_NATS_URL)" >&2
  fi
fi

# The k6 pubsub rows need a custom binary with the xk6-nats extension (stock
# k6 has no NATS module). Same convention as K6_SQL_BIN: default path
# matches the bench workflow's build, K6_NATS_BIN overrides it.
# sharedvars suite k6 rows: NOT the stock k6 — xk6-kv is the only way k6
# shares mutable state across VUs. Same convention as K6_SQL_BIN.
HAS_K6_KV=0
K6_KV_BIN="${K6_KV_BIN:-$ROOT/target/xk6-kv/k6}"
if has_suite sharedvars && has_app k6; then
  if [[ -x "$K6_KV_BIN" ]]; then
    HAS_K6_KV=1
  else
    echo "skipping k6 (xk6-kv) sharedvars rows: no custom binary at $K6_KV_BIN (built by the bench workflow)" >&2
  fi
fi

HAS_K6_NATS=0
K6_NATS_BIN="${K6_NATS_BIN:-$ROOT/target/xk6-nats/k6}"
if [[ "$HAS_NATS" == 1 ]] && has_app k6; then
  if [[ -x "$K6_NATS_BIN" ]]; then
    HAS_K6_NATS=1
  else
    echo "skipping k6 (xk6-nats) pubsub scenarios: no custom binary at $K6_NATS_BIN (built by the bench workflow)" >&2
  fi
fi

# SyTester rows: like k6/locust/JMeter, they join every table that has a
# SyTester shape whenever SyTester is available — Java 21+ and the release
# jar (the bench workflow downloads it to target/sytester/). Probe the major
# version from `java -version`.
SYTESTER_JAR="${SYTESTER_JAR:-$ROOT/target/sytester/SyTester.jar}"
HAS_SYTESTER=0
if ! has_app sytester; then
  echo "skipping sytester rows: not in APPS" >&2
elif [[ ! -f "$SYTESTER_JAR" ]]; then
  echo "skipping sytester rows: no jar at $SYTESTER_JAR (set SYTESTER_JAR)" >&2
else
  syt_java_major="$("$SYTESTER_JAVA" -version 2>&1 | sed -n 's/.*version "\([0-9]*\).*/\1/p' | head -1)"
  if [[ "${syt_java_major:-0}" -lt 21 ]]; then
    echo "skipping sytester rows: $SYTESTER_JAVA is Java ${syt_java_major:-?}, SyTester needs 21+ (set SYTESTER_JAVA)" >&2
  else
    HAS_SYTESTER=1
  fi
fi

# ---------------------------------------------------------------------------
# Workloads
# ---------------------------------------------------------------------------

# One k6 script for every suite — load shape and target come from BENCH_* env
# vars so hyperfine/scaling/tls runs share it. summaryTrendStats adds the
# p(50)/p(99) columns the report parses.
cat >"$WORKDIR/script.js" <<'EOF'
import http from 'k6/http';
export const options = {
  vus: Number(__ENV.BENCH_VUS || 1),
  duration: __ENV.BENCH_DURATION || '15s',
  insecureSkipTLSVerify: __ENV.BENCH_INSECURE === '1',
  summaryTrendStats: ['avg', 'min', 'med', 'max', 'p(50)', 'p(90)', 'p(95)', 'p(99)'],
};
export default function () {
  http.get(__ENV.BENCH_TARGET);
}
EOF

# k6's default open model: constant-arrival-rate drops iterations when the
# pre-allocated pool is busy (the k6-style twin of perfscale-drop).
cat >"$WORKDIR/script-arrival.js" <<'EOF'
import http from 'k6/http';
export const options = {
  scenarios: {
    fixed: {
      executor: 'constant-arrival-rate',
      rate: Number(__ENV.BENCH_RATE),
      timeUnit: '1s',
      duration: __ENV.BENCH_DURATION,
      preAllocatedVUs: Number(__ENV.BENCH_VUS),
      maxVUs: Number(__ENV.BENCH_VUS),
    },
  },
  summaryTrendStats: ['avg', 'min', 'med', 'max', 'p(50)', 'p(90)', 'p(95)', 'p(99)'],
};
export default function () {
  http.get(__ENV.BENCH_TARGET);
}
EOF

# k6 native gRPC, shaped like perfscale's "channel unary": one channel per
# iteration, BENCH_CALLS unary calls over it. Counter names match the
# perfscale summary so parse_grpc_text reads both.
cat >"$WORKDIR/script-grpc.js" <<'EOF'
import grpc from 'k6/net/grpc';
import { Counter } from 'k6/metrics';
const sent = new Counter('grpc_msgs_sent');
const failed = new Counter('grpc_req_failed');
const client = new grpc.Client();
client.load([__ENV.BENCH_PROTO_DIR], 'echo.proto');
export const options = {
  vus: Number(__ENV.BENCH_VUS || 1),
  duration: __ENV.BENCH_DURATION || '10s',
  summaryTrendStats: ['avg', 'min', 'med', 'max', 'p(50)', 'p(90)', 'p(95)', 'p(99)'],
};
export default function () {
  client.connect(__ENV.BENCH_GRPC_ADDR, { plaintext: true });
  for (let i = 0; i < Number(__ENV.BENCH_CALLS || 1); i++) {
    const res = client.invoke('perfscale.test.v1.Echo/Unary', { message: 'ping' });
    sent.add(1);
    if (!res || res.status !== grpc.StatusOK) failed.add(1);
  }
  client.close();
}
EOF

cat >"$WORKDIR/locustfile.py" <<'EOF'
import os

from locust import HttpUser, task, constant


class HealthUser(HttpUser):
    wait_time = constant(0)

    def on_start(self):
        if os.environ.get("BENCH_INSECURE") == "1":
            self.client.verify = False

    @task
    def health(self):
        self.client.get("/health")
EOF

cat >"$WORKDIR/yaml-get.yaml" <<EOF
steps:
  - name: health check
    use: std/http@v1
    with:
      method: GET
      url: "${TARGET}/health"
EOF

cat >"$WORKDIR/yaml-check.yaml" <<EOF
steps:
  - name: health check
    use: std/http@v1
    with:
      method: GET
      url: "${TARGET}/health"
    check:
      status: 200
EOF

cat >"$WORKDIR/yaml-post.yaml" <<EOF
steps:
  - name: post metrics
    use: std/http@v1
    with:
      method: POST
      url: "${TARGET}/api/v1/metrics"
      body:
        lines: []
EOF

cat >"$WORKDIR/yaml-multi.yaml" <<EOF
steps:
  - name: fetch
    use: std/http@v1
    with:
      method: GET
      url: "${TARGET}/health"
    outputs: resp
  - name: follow-up
    use: std/http@v1
    with:
      method: GET
      url: "${TARGET}/health"
      headers:
        x-prev-status: "\${{ resp.status }}"
    check:
      status: 200
EOF

cat >"$WORKDIR/yaml-tls.yaml" <<EOF
steps:
  - name: tls health check
    use: std/http@v1
    with:
      method: GET
      url: "${TLS_TARGET}/health"
      insecure: true
EOF

# WebSocket echo scenario (ws suite): WS_ROUNDS same-connection round-trips
# per session against the serve target's /ws endpoint. Both engines report
# the same two metrics — ws_msgs_sent (counter) and ws_msg_rtt (trend) — so
# one parser (bench_metrics.py ws-text) fits every scenario.
{
  echo "steps:"
  echo "  - name: echo session"
  echo "    use: std/ws@v1"
  echo "    with:"
  echo "      url: \"ws://127.0.0.1:${PORT}/ws\""
  echo "      messages:"
  for i in $(seq 1 "$WS_ROUNDS"); do
    printf '        - send: m-%s\n          until_contains: m-%s\n' "$i" "$i"
  done
} >"$WORKDIR/ws.yaml"

cat >"$WORKDIR/ws-handshake.yaml" <<EOF
steps:
  - name: WebSocket handshake
    use: std/ws-connect@v1
    with:
      url: "ws://127.0.0.1:${PORT}/ws"
    outputs: conn
  - name: close WebSocket
    use: std/ws-close@v1
    with:
      id: "\${{ conn.id }}"
EOF

cat >"$WORKDIR/ws.js" <<'EOF'
import ws from 'k6/ws';
import { Trend } from 'k6/metrics';

// Same shape as the native ws scenario: BENCH_WS_ROUNDS echo round-trips on
// one connection. Message counts come from k6's built-in ws_msgs_sent
// counter (same name/shape as the native engine's); the RTT is a custom
// Trend in the same ws_msg_rtt shape.
const ROUNDS = Number(__ENV.BENCH_WS_ROUNDS || 10);
const msgRtt = new Trend('ws_msg_rtt', true);

export const options = {
  vus: Number(__ENV.BENCH_VUS || 1),
  duration: __ENV.BENCH_DURATION || '10s',
  summaryTrendStats: ['avg', 'min', 'med', 'max', 'p(50)', 'p(90)', 'p(95)', 'p(99)'],
};

export default function () {
  ws.connect(__ENV.BENCH_TARGET, {}, function (socket) {
    let seq = 0;
    let received = 0;
    let sentAt = 0;
    const pump = function () {
      sentAt = Date.now();
      socket.send('m-' + ++seq);
    };
    socket.on('open', pump);
    socket.on('message', function () {
      msgRtt.add(Date.now() - sentAt);
      if (++received >= ROUNDS) {
        socket.close();
        return;
      }
      pump();
    });
    socket.on('error', function () {
      socket.close();
    });
    // Safety net: never let a stalled server pin the VU past the duration.
    socket.setTimeout(function () {
      socket.close();
    }, 10000);
  });
}
EOF

# JMeter bench plan: one thread group hammering GET /health. The (vus,
# duration, port, protocol) shape is baked into a per-shape .jmx by
# jmeter_plan() so the wrapped run (`perfscale run --jmeter`) needs no flags —
# the CLI passes no -J properties. The plan-level ResultCollector writes a
# CSV .jtl (timestamp/elapsed/success only) when jmeter_plan() is given a
# path: the console summary has no percentiles, the .jtl has every sample.
# Without a path the collector stays disabled, so the hyperfine suites pay
# no per-sample write.
cat >"$WORKDIR/plan-template.jmx" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<jmeterTestPlan version="1.2" properties="5.0" jmeter="5.6.3">
  <hashTree>
    <TestPlan guiclass="TestPlanGui" testclass="TestPlan" testname="bench" enabled="true">
      <elementProp name="TestPlan.user_defined_variables" elementType="Arguments" guiclass="ArgumentsPanel" testclass="Arguments" testname="User Defined Variables" enabled="true">
        <collectionProp name="Arguments.arguments"/>
      </elementProp>
    </TestPlan>
    <hashTree>
      <ThreadGroup guiclass="ThreadGroupGui" testclass="ThreadGroup" testname="bench" enabled="true">
        <stringProp name="ThreadGroup.num_threads">@VUS@</stringProp>
        <stringProp name="ThreadGroup.ramp_time">1</stringProp>
        <boolProp name="ThreadGroup.scheduler">true</boolProp>
        <stringProp name="ThreadGroup.duration">@SECS@</stringProp>
        <elementProp name="ThreadGroup.main_controller" elementType="LoopController" guiclass="LoopControlPanel" testclass="LoopController" testname="Loop Controller" enabled="true">
          <boolProp name="LoopController.continue_forever">true</boolProp>
          <stringProp name="LoopController.loops">-1</stringProp>
        </elementProp>
      </ThreadGroup>
      <hashTree>
        <HTTPSamplerProxy guiclass="HttpTestSampleGui" testclass="HTTPSamplerProxy" testname="health" enabled="true">
          <stringProp name="HTTPSampler.domain">127.0.0.1</stringProp>
          <stringProp name="HTTPSampler.port">@PORT@</stringProp>
          <stringProp name="HTTPSampler.protocol">@PROTO@</stringProp>
          <stringProp name="HTTPSampler.path">/health</stringProp>
          <stringProp name="HTTPSampler.method">GET</stringProp>
          <boolProp name="HTTPSampler.use_keepalive">true</boolProp>
        </HTTPSamplerProxy>
        <hashTree/>
      </hashTree>
      <ResultCollector guiclass="SimpleDataWriter" testclass="ResultCollector" testname="jtl" enabled="@JTL_ON@">
        <boolProp name="ResultCollector.error_logging">false</boolProp>
        <objProp>
          <name>saveConfig</name>
          <value class="SampleSaveConfiguration">
            <time>true</time><latency>false</latency><timestamp>true</timestamp>
            <success>true</success><label>false</label><code>false</code>
            <message>false</message><threadName>false</threadName>
            <dataType>false</dataType><encoding>false</encoding>
            <assertions>false</assertions><subresults>false</subresults>
            <responseData>false</responseData><samplerData>false</samplerData>
            <xml>false</xml><fieldNames>true</fieldNames>
            <responseHeaders>false</responseHeaders><requestHeaders>false</requestHeaders>
            <responseDataOnError>false</responseDataOnError>
            <saveAssertionResultsFailureMessage>false</saveAssertionResultsFailureMessage>
            <assertionsResultsToSave>0</assertionsResultsToSave>
            <bytes>false</bytes><threadCounts>false</threadCounts><idleTime>false</idleTime>
          </value>
        </objProp>
        <stringProp name="filename">@JTL@</stringProp>
      </ResultCollector>
      <hashTree/>
    </hashTree>
  </hashTree>
</jmeterTestPlan>
EOF

# Materialize the JMeter plan for a shape from the template. Prints the path.
# $1 vus, $2 duration (seconds-only for JMeter: "15s" → 15), $3 .jtl path
# (optional — empty keeps the collector disabled), $4 port (default $PORT),
# $5 protocol (default http; JMeter trusts any certificate over https).
# A .jtl is removed before reuse: JMeter appends to an existing file.
jmeter_plan() {
  local jtl="${3:-}" port="${4:-$PORT}" proto="${5:-http}"
  local path="$WORKDIR/plan-$1-$2-$port-$proto${jtl:+-$(basename "$jtl" .jtl)}.jmx"
  if [[ ! -f "$path" ]]; then
    sed -e "s/@VUS@/$1/" -e "s/@SECS@/${2%s}/" -e "s/@PORT@/$port/" \
      -e "s/@PROTO@/$proto/" -e "s|@JTL@|$jtl|" \
      -e "s/@JTL_ON@/$([[ -n "$jtl" ]] && echo true || echo false)/" \
      "$WORKDIR/plan-template.jmx" >"$path"
  fi
  [[ -z "$jtl" ]] || rm -f "$jtl"
  echo "$path"
}

# Load config for the native engine / wrapped locust, one file per (vus,
# duration) pair. Prints the path.
cfg() {
  local path="$WORKDIR/config-$1-$2.yaml"
  [[ -f "$path" ]] || printf 'vus: %s\nduration: %s\n' "$1" "$2" >"$path"
  echo "$path"
}

# Command builders: $1 vus, $2 duration, $3 target base URL, $4 insecure(0/1)
# Env vars go through `env`: hyperfine ≥1.22 refuses to run a command string
# that starts with a variable assignment.
cmd_k6_native() {
  echo "env BENCH_VUS=$1 BENCH_DURATION=$2 BENCH_TARGET=$3/health BENCH_INSECURE=$4 k6 run --quiet $WORKDIR/script.js"
}
cmd_k6_wrapped() {
  echo "env BENCH_VUS=$1 BENCH_DURATION=$2 BENCH_TARGET=$3/health BENCH_INSECURE=$4 $BIN run --k6 $WORKDIR/script.js"
}
cmd_locust_native() { # $5 csv prefix
  echo "env BENCH_INSECURE=$4 locust -f $WORKDIR/locustfile.py --headless -u $1 -r $1 -t $2 --host $3 --only-summary --csv $5"
}
cmd_locust_wrapped() {
  echo "env BENCH_INSECURE=$4 $BIN run --locust $WORKDIR/locustfile.py --host $3 -c $(cfg "$1" "$2")"
}
cmd_yaml() { # $1 vus, $2 duration, $3 test file, $4 extra flags (optional)
  local flags="${4:-}"
  [[ "$flags" == *--quiet* ]] || flags="${LOUD}${flags:+ $flags}"
  echo "$BIN run -f $3 -c $(cfg "$1" "$2")${flags:+ $flags}"
}
# JMeter runs from $WORKDIR so its jmeter.log doesn't land in the repo root.
cmd_wasm() { # $1 vus, $2 duration, $3 test file
  echo "node $WASM_CLI run -f $3 -c $(cfg "$1" "$2")"
}
# $3 .jtl path, $4 port, $5 protocol — all optional, see jmeter_plan().
cmd_jmeter_native() { echo "cd $WORKDIR && jmeter -n -t $(jmeter_plan "$@")"; }
cmd_jmeter_wrapped() { echo "cd $WORKDIR && $BIN run --jmeter $(jmeter_plan "$@")"; }

# Error-boundary scenario (boundary suite): every engine ramps 0→ the current
# ladder rung over BOUNDARY_DURATION against GET /health while its periodic
# output is watched for the cumulative error rate crossing BOUNDARY_ERR_PCT
# percent. Detection differs per engine — k6 aborts itself via a threshold,
# the others are parsed from their periodic lines.
cat >"$WORKDIR/boundary.js" <<'EOF'
import http from 'k6/http';

// The threshold aborts the run the moment the cumulative error rate reaches
// BENCH_ERR_PCT percent — vus_max in the summary is then the boundary load.
const ERR_PCT = Number(__ENV.BENCH_ERR_PCT || 1);

export const options = {
  scenarios: {
    ramp: {
      executor: 'ramping-vus',
      startVUs: 0,
      stages: [{ duration: __ENV.BENCH_DURATION || '30s', target: Number(__ENV.BENCH_MAX_VUS || 5000) }],
      gracefulRampDown: '0s',
    },
  },
  thresholds: {
    // abortOnFail fires when the threshold FAILS, so the expression must be
    // the healthy direction: rate < err% holds until errors reach the limit.
    http_req_failed: [{ threshold: `rate<${ERR_PCT / 100}`, abortOnFail: true }],
  },
};

export default function () {
  http.get(__ENV.BENCH_TARGET);
}
EOF

cat >"$WORKDIR/boundary.yaml" <<EOF
steps:
  - name: health check
    use: std/http@v1
    with:
      method: GET
      url: "${TARGET}/health"
EOF

# Staged ramp config for the native engine, one file per ladder rung
# (generated lazily by boundary_native_cfg below).

cat >"$WORKDIR/boundary_locust.py" <<'EOF'
import os

from locust import HttpUser, LoadTestShape, task

MAX_VUS = int(os.environ.get("BENCH_MAX_VUS", "5000"))
DURATION_S = int(os.environ.get("BENCH_DURATION_S", "30"))


class BoundaryUser(HttpUser):
    @task
    def health(self):
        self.client.get("/health")


class RampToBoundary(LoadTestShape):
    """Linear 0→MAX_VUS over DURATION_S. Run with --csv-full-history: the
    Aggregated history rows are what the boundary parser reads."""

    def tick(self):
        run_time = self.get_run_time()
        if run_time >= DURATION_S + 5:
            return None
        vus = max(1, min(MAX_VUS, int(MAX_VUS * run_time / DURATION_S)))
        # Spawn rate scales with the rung: finish hatching by ramp end
        # (MAX_VUS // DURATION_S) instead of a fixed fraction, so high rungs
        # actually reach their target VU count.
        return (vus, max(10, MAX_VUS // DURATION_S))
EOF

# Boundary JMeter plan: threads ramp over the whole BENCH duration and the
# scheduler holds for a tail so the summariser reports the full ramp.
cat >"$WORKDIR/plan-boundary-template.jmx" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<jmeterTestPlan version="1.2" properties="5.0" jmeter="5.6.3">
  <hashTree>
    <TestPlan guiclass="TestPlanGui" testclass="TestPlan" testname="boundary" enabled="true">
      <elementProp name="TestPlan.user_defined_variables" elementType="Arguments" guiclass="ArgumentsPanel" testclass="Arguments" testname="User Defined Variables" enabled="true">
        <collectionProp name="Arguments.arguments"/>
      </elementProp>
    </TestPlan>
    <hashTree>
      <ThreadGroup guiclass="ThreadGroupGui" testclass="ThreadGroup" testname="boundary" enabled="true">
        <stringProp name="ThreadGroup.num_threads">@VUS@</stringProp>
        <stringProp name="ThreadGroup.ramp_time">@RAMP@</stringProp>
        <boolProp name="ThreadGroup.scheduler">true</boolProp>
        <stringProp name="ThreadGroup.duration">@SECS@</stringProp>
        <elementProp name="ThreadGroup.main_controller" elementType="LoopController" guiclass="LoopControlPanel" testclass="LoopController" testname="Loop Controller" enabled="true">
          <boolProp name="LoopController.continue_forever">true</boolProp>
          <stringProp name="LoopController.loops">-1</stringProp>
        </elementProp>
      </ThreadGroup>
      <hashTree>
        <HTTPSamplerProxy guiclass="HttpTestSampleGui" testclass="HTTPSamplerProxy" testname="health" enabled="true">
          <stringProp name="HTTPSampler.domain">127.0.0.1</stringProp>
          <stringProp name="HTTPSampler.port">@PORT@</stringProp>
          <stringProp name="HTTPSampler.path">/health</stringProp>
          <stringProp name="HTTPSampler.method">GET</stringProp>
          <boolProp name="HTTPSampler.use_keepalive">true</boolProp>
        </HTTPSamplerProxy>
        <hashTree/>
      </hashTree>
    </hashTree>
  </hashTree>
</jmeterTestPlan>
EOF

# library suite: the yaml-get scenario with one header value generated by a
# library call per request — WASM component (`${hello.greet(world)}`) vs the
# native builtin (`${random.ulid()}`), so the WASM-runtime overhead and the
# library-call overhead separate. The `libraries:` block lives in the config
# (lib_cfg); cold/burned differ only by PERFSCALE_CACHE_DIR.
if [[ "$HAS_LIB" == 1 ]]; then
  cat >"$WORKDIR/yaml-lib.yaml" <<EOF
steps:
  - name: health check with a library greeting
    use: std/http@v1
    with:
      method: GET
      url: "${TARGET}/health"
      headers:
        x-greeting: "\${hello.greet(world)}"
EOF
  cat >"$WORKDIR/yaml-lib-builtin.yaml" <<EOF
steps:
  - name: health check with a builtin id
    use: std/http@v1
    with:
      method: GET
      url: "${TARGET}/health"
      headers:
        x-id: "\${random.ulid()}"
EOF
  cat >"$WORKDIR/lib-hello.yaml" <<EOF
libraries:
  - use: $LIB_WASM
    as: hello
    capabilities: []
EOF
  cat >"$WORKDIR/lib-builtin.yaml" <<'EOF'
libraries:
  - use: '@std/random@v1'
    capabilities: []
EOF
fi

# Load config with a libraries: block: vus/duration from the arguments plus
# the contents of the fragment file. Prints the path.
lib_cfg() { # $1 vus, $2 duration, $3 libraries fragment
  local path="$WORKDIR/libcfg-$1-$2-$(basename "$3" .yaml).yaml"
  if [[ ! -f "$path" ]]; then
    { printf 'vus: %s\nduration: %s\n' "$1" "$2"; cat "$3"; } >"$path"
  fi
  echo "$path"
}

if [[ "$HAS_REPORTERS" == 1 ]]; then
  cat >"$WORKDIR/yaml-reporter-log.yaml" <<'EOF'
steps:
  - name: reporter overhead
    use: std/log@v1
    with:
      message: lifecycle benchmark
EOF
  cat >"$WORKDIR/reporter-final.yaml" <<EOF
vus: ${VUS}
duration: ${REPORTER_DURATION}
report:
  reporters:
    - use: wasm:${REPORTER_FINAL_WASM}
      with:
        output: ${WORKDIR}/reporter-final-output
EOF
  cat >"$WORKDIR/reporter-summary.yaml" <<EOF
vus: ${VUS}
duration: ${REPORTER_DURATION}
report:
  reporters:
    - use: wasm:${REPORTER_LIFECYCLE_WASM}
EOF
  cat >"$WORKDIR/reporter-lifecycle.yaml" <<EOF
vus: ${VUS}
duration: ${REPORTER_DURATION}
report:
  reporters:
    - use: wasm:${REPORTER_LIFECYCLE_WASM}
      trace: true
EOF
fi

# grpc suite: cold one-shot calls, repeated unary calls on one channel, and
# a bidirectional stream. Reflection is cached per URL for the whole run.
if [[ "$HAS_GRPC" == 1 ]]; then
  cat >"$WORKDIR/yaml-grpc.yaml" <<EOF
steps:
  - name: echo unary
    use: std/grpc@v1
    with:
      url: "grpc://${GRPC_ADDR}"
      reflection: true
      method: perfscale.test.v1.Echo/Unary
      payload:
        message: "bench-\${seq}"
EOF
  {
    cat <<EOF
steps:
  - name: open channel
    use: std/grpc-connect@v1
    with:
      url: "grpc://${GRPC_ADDR}"
      reflection: true
    outputs: conn
EOF
    for _ in $(seq 1 "$GRPC_WARM_CALLS"); do
      cat <<'EOF'
  - name: unary on open channel
    use: std/grpc-call@v1
    with:
      id: "${{ conn.id }}"
      method: perfscale.test.v1.Echo/Unary
      payload:
        message: "bench-${seq}"
EOF
    done
  } >"$WORKDIR/yaml-grpc-warm.yaml"
  cat >"$WORKDIR/yaml-grpc-bidi.yaml" <<EOF
steps:
  - name: open channel
    use: std/grpc-connect@v1
    with:
      url: "grpc://${GRPC_ADDR}"
      reflection: true
    outputs: conn
  - name: open bidi
    use: std/grpc-stream-open@v1
    with:
      id: "\${{ conn.id }}"
      method: perfscale.test.v1.Echo/Bidi
    outputs: stream
  - name: send messages
    use: std/grpc-stream-send@v1
    with:
      id: "\${{ stream.id }}"
      payload:
        message: "bench-\${seq}"
      repeat: ${GRPC_STREAM_MESSAGES}
  - name: receive messages
    use: std/grpc-stream-recv@v1
    with:
      id: "\${{ stream.id }}"
      count: ${GRPC_STREAM_MESSAGES}
      timeout: 5000
  - name: close stream
    use: std/grpc-stream-close@v1
    with:
      id: "\${{ stream.id }}"
EOF
fi

if [[ "$HAS_RAW" == 1 ]]; then
  raw_payload="$(head -c "$RAW_PAYLOAD_BYTES" /dev/zero | tr '\0' 'x')"
  cat >"$WORKDIR/yaml-tcp.yaml" <<EOF
steps:
  - name: TCP connect and echo
    use: std/tcp@v1
    with:
      address: "${RAW_ADDR}"
      send: "${raw_payload}"
      expect: "${raw_payload}"
      timeout: 5000
EOF
  cat >"$WORKDIR/yaml-udp.yaml" <<EOF
steps:
  - name: UDP datagram echo
    use: std/udp@v1
    with:
      address: "${RAW_ADDR}"
      send: "${raw_payload}"
      expect: "${raw_payload}"
      timeout: 5000
EOF
fi

if has_suite tpc; then
  cat >"$WORKDIR/tpc-config.yaml" <<EOF
vus: ${VUS}
duration: ${TPC_DURATION}
seed: 42
before:
  - name: open setup db
    use: std/db-connect@v1
    with:
      driver: sqlite
      dsn: "sqlite://${WORKDIR}/tpcab.db?mode=rwc"
    outputs: setup_db
  - name: initialize TPC-A/B
    use: std/db-tpcab-init@v1
    with:
      id: "\${{ setup_db.id }}"
      branches: 1
      accounts_per_branch: 1000
      tellers_per_branch: 10
      drop_existing: true
EOF
  cat >"$WORKDIR/tpc.yaml" <<EOF
steps:
  - name: open TPC-A/B db
    use: std/db-connect@v1
    with:
      driver: sqlite
      dsn: "sqlite://${WORKDIR}/tpcab.db?mode=rwc"
      scope: vu
    outputs: db
  - name: bank debit transaction
    use: std/db-tpcab@v1
    with:
      id: "\${{ db.id }}"
      branches: 1
      accounts_per_branch: 1000
      tellers_per_branch: 10
EOF
fi

# graphql suite: the same GraphQL POST for every engine. The std/http row is
# the transport-only baseline for stock k6; std/graphql adds document parsing
# and schema validation (introspection is cached once per URL per run).
if [[ "$HAS_GQL" == 1 ]]; then
  cat >"$WORKDIR/yaml-gql.yaml" <<EOF
steps:
  - name: viewer query
    use: std/graphql@v1
    with:
      url: "http://${GQL_ADDR}/graphql"
      query: |
        query { viewer { id name } }
EOF
  cat >"$WORKDIR/yaml-gql-http.yaml" <<EOF
steps:
  - name: viewer query
    use: std/http@v1
    with:
      method: POST
      url: "http://${GQL_ADDR}/graphql"
      headers:
        Content-Type: application/json
      body:
        query: |
          query { viewer { id name } }
EOF
  cat >"$WORKDIR/graphql.js" <<'EOF'
import http from 'k6/http';

export const options = {
  vus: Number(__ENV.BENCH_VUS || 10),
  duration: __ENV.BENCH_DURATION || '10s',
};

const body = JSON.stringify({ query: 'query { viewer { id name } }\n' });
const params = { headers: { 'Content-Type': 'application/json' } };

export default function () {
  http.post(__ENV.BENCH_GQL_URL, body, params);
}
EOF
  cmd_gql_k6_native() {
    echo "env BENCH_VUS=$VUS BENCH_DURATION=$GQL_DURATION BENCH_GQL_URL=http://${GQL_ADDR}/graphql k6 run --quiet $WORKDIR/graphql.js"
  }
  cmd_gql_k6_wrapped() {
    echo "env BENCH_VUS=$VUS BENCH_DURATION=$GQL_DURATION BENCH_GQL_URL=http://${GQL_ADDR}/graphql $BIN run --k6 $WORKDIR/graphql.js"
  }
fi

# db suite, perfscale native scenarios:
#   db / db-params  – cold path: connect + query per iteration (the
#                     connection drops at iteration end), SELECT 1 vs a query
#                     with a ${}-expanded bind parameter.
#   db-warm         – warm path: one scope:vu connection per VU — the
#                     per-iteration db-connect finds the parked connection
#                     (identical config ⇒ "reused", ~0ms) — then
#                     DB_WARM_QUERIES queries; no db-close (the VU-scoped
#                     connection drains when the VU exits). The same
#                     connect-once shape as the locust/k6 competitor rows.
#   db-warm-tuned   – the engine's ceiling: scope:vu + prepared:true connect
#                     (repeat queries skip the Parse round trip) and
#                     store_rows:false queries (no row materialization).
#   db-warm-tuned-rows – db-warm-tuned with store_rows:true: the delta
#                     against db-warm-tuned isolates the per-row JSON
#                     materialization cost.
#   db-warm-tx      – warm path with DB_TX_CYCLES × (tx-begin, query, commit)
#                     on the same VU-scoped connection.
#                 PostgreSQL competitor rows share one real server. MySQL
#                 and SQLite rows below are explicitly labeled baselines.
if [[ "$HAS_DB" == 1 ]]; then
  cat >"$WORKDIR/yaml-db.yaml" <<EOF
steps:
  - name: connect
    use: std/db-connect@v1
    with:
      driver: postgres
      dsn: "$BENCH_PG_DSN"
      tls: false
    outputs: conn
  - name: select one
    use: std/db-query@v1
    with:
      id: "\${{ conn.id }}"
      query: "SELECT 1"
EOF
  cat >"$WORKDIR/yaml-db-params.yaml" <<EOF
steps:
  - name: connect
    use: std/db-connect@v1
    with:
      driver: postgres
      dsn: "$BENCH_PG_DSN"
      tls: false
    outputs: conn
  - name: select with a bind param
    use: std/db-query@v1
    with:
      id: "\${{ conn.id }}"
      query: "SELECT \$1::int AS n"
      params: [ "\${rand(1,1000)}" ]
EOF
  {
    cat <<EOF
steps:
  - name: connect (vu-scoped)
    use: std/db-connect@v1
    with:
      driver: postgres
      dsn: "$BENCH_PG_DSN"
      tls: false
      scope: vu
    outputs: conn
EOF
    for i in $(seq 1 "$DB_WARM_QUERIES"); do
      cat <<EOF
  - name: warm query $i
    use: std/db-query@v1
    with:
      id: "\${{ conn.id }}"
      query: "SELECT 1"
EOF
    done
  } >"$WORKDIR/yaml-db-warm.yaml"
  {
    cat <<EOF
steps:
  - name: connect (vu-scoped, prepared)
    use: std/db-connect@v1
    with:
      driver: postgres
      dsn: "$BENCH_PG_DSN"
      tls: false
      scope: vu
      prepared: true
    outputs: conn
EOF
    for i in $(seq 1 "$DB_WARM_QUERIES"); do
      cat <<EOF
  - name: warm tuned query $i
    use: std/db-query@v1
    with:
      id: "\${{ conn.id }}"
      query: "SELECT 1"
      store_rows: false
EOF
    done
  } >"$WORKDIR/yaml-db-warm-tuned.yaml"
  # The tuned shape with row materialization back on: the delta against
  # db-warm-tuned isolates what `store_rows: false` buys.
  sed 's/      store_rows: false/      store_rows: true/' \
    "$WORKDIR/yaml-db-warm-tuned.yaml" >"$WORKDIR/yaml-db-warm-tuned-rows.yaml"
  {
    cat <<EOF
steps:
  - name: connect (vu-scoped)
    use: std/db-connect@v1
    with:
      driver: postgres
      dsn: "$BENCH_PG_DSN"
      tls: false
      scope: vu
    outputs: conn
EOF
    for i in $(seq 1 "$DB_TX_CYCLES"); do
      cat <<EOF
  - name: tx $i begin
    use: std/db-tx-begin@v1
    with:
      id: "\${{ conn.id }}"
  - name: tx $i query
    use: std/db-query@v1
    with:
      id: "\${{ conn.id }}"
      query: "SELECT 1"
  - name: tx $i commit
    use: std/db-tx-commit@v1
    with:
      id: "\${{ conn.id }}"
EOF
    done
  } >"$WORKDIR/yaml-db-warm-tx.yaml"
fi

if [[ "$HAS_MYSQL" == 1 ]]; then
  cat >"$WORKDIR/yaml-db-mysql-cold.yaml" <<EOF
steps:
  - name: connect MySQL
    use: std/db-connect@v1
    with:
      driver: mysql
      dsn: "$BENCH_MYSQL_DSN"
      tls: false
    outputs: conn
  - name: MySQL query
    use: std/db-query@v1
    with:
      id: "\${{ conn.id }}"
      query: "SELECT 1"
EOF
  {
    cat <<EOF
steps:
  - name: connect MySQL (vu-scoped, prepared)
    use: std/db-connect@v1
    with:
      driver: mysql
      dsn: "$BENCH_MYSQL_DSN"
      tls: false
      scope: vu
      prepared: true
    outputs: conn
EOF
    for _ in $(seq 1 "$DB_WARM_QUERIES"); do
      cat <<'EOF'
  - name: MySQL warm query
    use: std/db-query@v1
    with:
      id: "${{ conn.id }}"
      query: "SELECT 1"
EOF
    done
  } >"$WORKDIR/yaml-db-mysql-warm.yaml"
fi

# SQLite isolates driver and row-conversion costs without a server. It is
# intentionally a separate baseline, not a substitute for PostgreSQL rows.
if has_suite db; then
  cat >"$WORKDIR/yaml-db-sqlite-cold.yaml" <<'EOF'
steps:
  - name: connect SQLite
    use: std/db-connect@v1
    with:
      driver: sqlite
      dsn: "sqlite::memory:"
    outputs: conn
  - name: SQLite query
    use: std/db-query@v1
    with:
      id: "${{ conn.id }}"
      query: "SELECT 1"
EOF
  for prepared in false true; do
    suffix=""; [[ "$prepared" == true ]] && suffix="-prepared"
    {
      cat <<EOF
steps:
  - name: connect SQLite (vu-scoped)
    use: std/db-connect@v1
    with:
      driver: sqlite
      dsn: "sqlite::memory:"
      scope: vu
      prepared: ${prepared}
    outputs: conn
EOF
      for _ in $(seq 1 "$DB_WARM_QUERIES"); do
        cat <<'EOF'
  - name: SQLite warm query
    use: std/db-query@v1
    with:
      id: "${{ conn.id }}"
      query: "SELECT 1"
EOF
      done
    } >"$WORKDIR/yaml-db-sqlite-warm${suffix}.yaml"
  done
fi

# locust db scenario: one psycopg2 connection per simulated user (on_start),
# then SELECT 1 in a tight loop — the same warm shape as db-warm.
if [[ "$HAS_LOCUST_DB" == 1 ]]; then
  cat >"$WORKDIR/locustfile_db.py" <<'EOF'
import os
import time

import psycopg2
from locust import User, task, constant

DSN = os.environ["BENCH_PG_DSN"]


class PgUser(User):
    wait_time = constant(0)

    def on_start(self):
        self.pg = psycopg2.connect(DSN)
        self.pg.autocommit = True

    def on_stop(self):
        self.pg.close()

    @task
    def select_one(self):
        t0 = time.perf_counter()
        try:
            with self.pg.cursor() as cur:
                cur.execute("SELECT 1")
                cur.fetchone()
        except Exception as e:
            self.environment.events.request.fire(
                request_type="SQL",
                name="SELECT 1",
                response_time=(time.perf_counter() - t0) * 1000,
                response_length=0,
                exception=e,
            )
            # Reconnect once — a dropped connection must not pin the user.
            try:
                self.pg.close()
            except Exception:
                pass
            self.pg = psycopg2.connect(DSN)
            self.pg.autocommit = True
            return
        self.environment.events.request.fire(
            request_type="SQL",
            name="SELECT 1",
            response_time=(time.perf_counter() - t0) * 1000,
            response_length=0,
        )
EOF
fi

# JMeter db plan: one JDBC Connection Configuration (pool sized to the
# thread count) + one JDBC Request running SELECT 1 per loop. The DSN parts
# are baked in at materialization time.
if [[ "$HAS_JMETER_DB" == 1 ]]; then
  cat >"$WORKDIR/plan-db-template.jmx" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<jmeterTestPlan version="1.2" properties="5.0" jmeter="5.6.3">
  <hashTree>
    <TestPlan guiclass="TestPlanGui" testclass="TestPlan" testname="db" enabled="true">
      <elementProp name="TestPlan.user_defined_variables" elementType="Arguments" guiclass="ArgumentsPanel" testclass="Arguments" testname="User Defined Variables" enabled="true">
        <collectionProp name="Arguments.arguments"/>
      </elementProp>
    </TestPlan>
    <hashTree>
      <JDBCDataSource guiclass="TestBeanGUI" testclass="JDBCDataSource" testname="pg pool" enabled="true">
        <boolProp name="autocommit">true</boolProp>
        <stringProp name="checkQuery">SELECT 1</stringProp>
        <stringProp name="connectionAge">5000</stringProp>
        <stringProp name="connectionProperties"></stringProp>
        <stringProp name="dataSource">pg</stringProp>
        <stringProp name="dbUrl">jdbc:postgresql://@DBHOST@:@DBPORT@/@DBNAME@</stringProp>
        <stringProp name="driver">org.postgresql.Driver</stringProp>
        <stringProp name="initQuery"></stringProp>
        <boolProp name="keepAlive">true</boolProp>
        <stringProp name="password">@DBPASS@</stringProp>
        <stringProp name="poolMax">@VUS@</stringProp>
        <stringProp name="poolPreparedStatements"></stringProp>
        <boolProp name="preinit">false</boolProp>
        <stringProp name="timeout">10000</stringProp>
        <stringProp name="transactionIsolation">DEFAULT</stringProp>
        <!-- string, millis between idle-eviction runs; keepAlive=true parses
             it numerically — a missing/empty trimInterval kills the pool
             setup with NumberFormatException. -->
        <stringProp name="trimInterval">60000</stringProp>
        <stringProp name="username">@DBUSER@</stringProp>
      </JDBCDataSource>
      <hashTree/>
      <ThreadGroup guiclass="ThreadGroupGui" testclass="ThreadGroup" testname="db" enabled="true">
        <stringProp name="ThreadGroup.num_threads">@VUS@</stringProp>
        <stringProp name="ThreadGroup.ramp_time">1</stringProp>
        <boolProp name="ThreadGroup.scheduler">true</boolProp>
        <stringProp name="ThreadGroup.duration">@SECS@</stringProp>
        <elementProp name="ThreadGroup.main_controller" elementType="LoopController" guiclass="LoopControlPanel" testclass="LoopController" testname="Loop Controller" enabled="true">
          <boolProp name="LoopController.continue_forever">true</boolProp>
          <stringProp name="LoopController.loops">-1</stringProp>
        </elementProp>
      </ThreadGroup>
      <hashTree>
        <JDBCSampler guiclass="TestBeanGUI" testclass="JDBCSampler" testname="SELECT 1" enabled="true">
          <stringProp name="dataSource">pg</stringProp>
          <stringProp name="query">SELECT 1</stringProp>
          <stringProp name="queryType">Select Statement</stringProp>
          <stringProp name="resultVariable"></stringProp>
          <stringProp name="variableNames"></stringProp>
        </JDBCSampler>
        <hashTree/>
      </hashTree>
    </hashTree>
  </hashTree>
</jmeterTestPlan>
EOF
fi

# k6 db scenario (custom xk6-sql binary): one connection per VU opened in the
# init scope, then SELECT 1 per iteration — the same warm shape as the locust
# and JMeter rows. Metrics mirror the native engine's names
# (db_query_duration Trend, db_errors Counter) so bench_metrics.py's db-text
# parser reads it unchanged; k6's built-in `iterations` counter supplies the
# query rate (one query per iteration).
if [[ "$HAS_K6_SQL" == 1 ]]; then
  K6_SQL_DSN="$BENCH_PG_DSN"
  case "$K6_SQL_DSN" in
    *\?*) K6_SQL_DSN="$K6_SQL_DSN&sslmode=disable" ;;
    *) K6_SQL_DSN="$K6_SQL_DSN?sslmode=disable" ;;
  esac
  cat >"$WORKDIR/db-k6.js" <<'EOF'
import sql from 'k6/x/sql';
import driver from 'k6/x/sql/driver/postgres';
import { Counter, Trend } from 'k6/metrics';

// Trend in the native engine's db_query_duration shape (isTime, values are
// ms from Date.now()).
const queryDuration = new Trend('db_query_duration', true);
const errors = new Counter('db_errors');

export const options = {
  vus: Number(__ENV.BENCH_VUS || 1),
  duration: __ENV.BENCH_DURATION || '10s',
  summaryTrendStats: ['avg', 'min', 'med', 'max', 'p(50)', 'p(90)', 'p(95)', 'p(99)'],
};

// Init scope runs once per VU: one connection per VU, reused by every
// iteration below — the warm-pool shape.
const db = sql.open(driver, __ENV.BENCH_PG_SQL_DSN);

export default function () {
  const t0 = Date.now();
  try {
    db.query('SELECT 1');
  } catch (e) {
    errors.add(1);
  }
  queryDuration.add(Date.now() - t0);
}

export function teardown() {
  db.close();
}
EOF
fi

# pubsub suite, perfscale native scenarios (std/pubsub@v1):
#   publish – pure producer: one ~PUBSUB_PAYLOAD_BYTES message per iteration
#             (success = the transport accepted the publish).
#   e2e     – same-subject roundtrip: the step subscribes FIRST, publishes
#             one message, and waits for exactly that message — the payload
#             carries a `m:${vu}-${seq}:` marker and until_contains matches
#             it back (one execution = one message, so both leaves share one
#             ${seq}); the per-VU subject keeps VUs from consuming each
#             other's messages. pubsub_e2e_ms = publish-phase start →
#             consumed.
# Every row drives the same NATS broker as the k6 competitors — no
# in-process `memory`-driver rows: the comparison must share the external
# dependency. The nats rows pay connect + publish + flush per iteration
# under the default `scope: exchange`, and the `scope: vu` twins reuse one
# connection per VU (the k6 warm posture).
PS_PAD="$(printf 'x%.0s' $(seq 1 $((PUBSUB_PAYLOAD_BYTES - 16))))"

if [[ "$HAS_NATS" == 1 ]]; then
  cat >"$WORKDIR/yaml-pubsub-publish-nats.yaml" <<EOF
steps:
  - name: publish
    use: std/pubsub@v1
    with:
      driver: nats
      url: "$BENCH_NATS_URL"
      subject: "bench.pubsub"
      publish: "m:\${vu}-\${seq}:${PS_PAD}"
EOF
  cat >"$WORKDIR/yaml-pubsub-e2e-nats.yaml" <<EOF
steps:
  - name: pub/sub roundtrip
    use: std/pubsub@v1
    with:
      driver: nats
      url: "$BENCH_NATS_URL"
      subject: "bench.pubsub.vu\${vu}"
      publish: "m:\${vu}-\${seq}:${PS_PAD}"
      subscribe:
        count: 1
        until_contains: "m:\${vu}-\${seq}:"
        timeout_ms: 5000
EOF
  # scope: vu twins — one connection per VU reused across iterations (the
  # k6 warm posture).
  cat >"$WORKDIR/yaml-pubsub-publish-nats-vu.yaml" <<EOF
steps:
  - name: publish
    use: std/pubsub@v1
    with:
      driver: nats
      url: "$BENCH_NATS_URL"
      subject: "bench.pubsub"
      scope: vu
      publish: "m:\${vu}-\${seq}:${PS_PAD}"
EOF
  # scope=vu + flush=none twin — fire-and-forget publishes on a per-VU
  # connection: the exact k6 (xk6-nats, warm) posture (xk6-nats never waits
  # for the broker ack, which is why its publish latency reads 1ms-grained).
  cat >"$WORKDIR/yaml-pubsub-publish-nats-vu-noflush.yaml" <<EOF
steps:
  - name: publish
    use: std/pubsub@v1
    with:
      driver: nats
      url: "$BENCH_NATS_URL"
      subject: "bench.pubsub"
      scope: vu
      flush: none
      publish: "m:\${vu}-\${seq}:${PS_PAD}"
EOF
  cat >"$WORKDIR/yaml-pubsub-e2e-nats-vu.yaml" <<EOF
steps:
  - name: pub/sub roundtrip
    use: std/pubsub@v1
    with:
      driver: nats
      url: "$BENCH_NATS_URL"
      subject: "bench.pubsub.vu\${vu}"
      scope: vu
      publish: "m:\${vu}-\${seq}:${PS_PAD}"
      subscribe:
        count: 1
        until_contains: "m:\${vu}-\${seq}:"
        timeout_ms: 5000
EOF
fi

if [[ "$HAS_LLM" == 1 ]]; then
  for scenario in openai-stream openai-non-stream anthropic-stream; do
    endpoint=openai
    path=/v1/chat/completions
    stream=true
    case "$scenario" in
      openai-non-stream) stream=false ;;
      anthropic-stream) endpoint=anthropic; path=/v1/messages ;;
    esac
    cat >"$WORKDIR/llm-$scenario.yaml" <<EOF
steps:
  - name: $scenario
    use: std/llm@v1
    with:
      endpoint: $endpoint
      url: "$LLM_TARGET$path"
      model: mock
      prompt: "Measure sustained token streaming under load"
      max_tokens: $LLM_MAX_TOKENS
      stream: $stream
      timeout_ms: 10000
EOF
  done
fi

# k6 pubsub scenario (custom xk6-nats binary — the rongfengliang fork of
# ydarias/xk6-nats, the only community extension that actually registers its
# module on a current k6 core; Pondigo/xk6-nats never calls
# modules.Register and cannot be imported at all). Publish-only: the
# extension's subscribe handler is invoked from the nats.go delivery
# goroutine, racing the VU's sobek runtime — under load that intermittently
# panics the whole k6 process, so a k6 pub/sub roundtrip row is not
# measurable with this extension (e2e latency is native-only, honestly).
# Metrics mirror the native engine's names (pubsub_msgs_published Counter,
# pubsub_publish_ms Trend, pubsub_errors Counter) so bench_metrics.py's
# pubsub-text parser reads it unchanged. BENCH_PUBSUB_CONN=warm opens one
# connection per VU in the init scope (the db suite's xk6-sql posture);
# =cold connects per iteration — the fair twin of perfscale's nats driver,
# which connects per exchange by design.
if [[ "$HAS_K6_NATS" == 1 ]]; then
  cat >"$WORKDIR/pubsub-k6.js" <<'EOF'
import { Nats } from 'k6/x/nats';
import { Counter, Trend } from 'k6/metrics';

const CONN = __ENV.BENCH_PUBSUB_CONN || 'warm'; // warm | cold
const NATS_URL = __ENV.BENCH_NATS_URL || 'nats://127.0.0.1:4222';
const SUBJECT = 'bench.pubsub';
const PAD = __ENV.BENCH_PUBSUB_PAD || '';

const published = new Counter('pubsub_msgs_published');
const pubMs = new Trend('pubsub_publish_ms', true);
const errors = new Counter('pubsub_errors');

export const options = {
  vus: Number(__ENV.BENCH_VUS || 1),
  duration: __ENV.BENCH_DURATION || '10s',
  summaryTrendStats: ['avg', 'min', 'med', 'max', 'p(50)', 'p(90)', 'p(95)', 'p(99)'],
};

// xk6-nats throws (not returns) on connect failure; the init scope is
// per-VU, so a warm connection here is the db-suite xk6-sql posture.
const conn = CONN === 'warm' ? new Nats({ servers: [NATS_URL] }) : null;

export default function () {
  let c = conn;
  if (CONN === 'cold') {
    try {
      c = new Nats({ servers: [NATS_URL] });
    } catch (e) {
      errors.add(1);
      return;
    }
  }
  try {
    const t0 = Date.now();
    c.publish(SUBJECT, `m:${__VU}-${__ITER}:${PAD}`);
    pubMs.add(Date.now() - t0);
    published.add(1);
  } catch (e) {
    errors.add(1);
  }
  if (CONN === 'cold') {
    c.close();
  }
}

export function teardown() {
  if (conn !== null) {
    conn.close();
  }
}
EOF
fi

# ---------------------------------------------------------------------------
# /usr/bin/time instrumentation
# ---------------------------------------------------------------------------
if /usr/bin/time -v true >/dev/null 2>&1; then
  TIME_STYLE="gnu"
elif /usr/bin/time -l true >/dev/null 2>&1; then
  TIME_STYLE="bsd"
else
  TIME_STYLE=""
  echo "resource columns unavailable: /usr/bin/time not found" >&2
fi

# Run $3 (a shell command string) with stdout to $1 and `/usr/bin/time`
# stats parsed into T_* globals. T_RC carries the command's exit code.
T_WALL="?" T_USER="?" T_SYS="?" T_USER_S=0 T_SYS_S=0 T_RSS="?" T_RSS_MIB=0 T_IO="?" T_RC=0
run_timed() {
  local out="$1" tf="$WORKDIR/time.$$" cmd="$2"
  T_RC=0
  # `grep | awk || true`: with pipefail a missing stat line would otherwise
  # abort the whole bench via set -e; a "?" cell is better than no report.
  if [[ "$TIME_STYLE" == "gnu" ]]; then
    /usr/bin/time -v bash -c "$cmd" >"$out" 2>"$tf" || T_RC=$?
    T_WALL=$(grep 'Elapsed (wall clock)' "$tf" | awk -F': ' '{print $2}' || true)
    T_USER_S=$(grep -m1 'User time' "$tf" | awk -F': ' '{print $2}' || true)
    T_SYS_S=$(grep -m1 'System time' "$tf" | awk -F': ' '{print $2}' || true)
    local rss_kb io_in io_out
    rss_kb=$(grep 'Maximum resident set size' "$tf" | awk -F': ' '{print $2}' || true)
    T_RSS_MIB=$(awk "BEGIN{printf \"%.1f\", ${rss_kb:-0}/1024}")
    io_in=$(grep 'File system inputs' "$tf" | awk -F': ' '{print $2}' || true)
    io_out=$(grep 'File system outputs' "$tf" | awk -F': ' '{print $2}' || true)
    T_IO="${io_in:-0} in / ${io_out:-0} out"
  elif [[ "$TIME_STYLE" == "bsd" ]]; then
    /usr/bin/time -l bash -c "$cmd" >"$out" 2>"$tf" || T_RC=$?
    T_WALL=$(grep ' real' "$tf" | awk '{print $1"s"}' || true)
    T_USER_S=$(grep ' real' "$tf" | awk '{print $3}' || true)
    T_SYS_S=$(grep ' real' "$tf" | awk '{print $5}' || true)
    local rss_bytes io_in io_out
    rss_bytes=$(grep 'maximum resident set size' "$tf" | awk '{print $1}' || true)
    T_RSS_MIB=$(awk "BEGIN{printf \"%.1f\", ${rss_bytes:-0}/1048576}")
    io_in=$(grep 'block input operations' "$tf" | awk '{print $1}' || true)
    io_out=$(grep 'block output operations' "$tf" | awk '{print $1}' || true)
    T_IO="${io_in:-0} in / ${io_out:-0} out"
  else
    bash -c "$cmd" >"$out" 2>/dev/null || T_RC=$?
    T_USER_S=0 T_SYS_S=0 T_RSS_MIB=0 T_WALL="?" T_IO="?"
  fi
  T_USER="${T_USER_S:-0}s"
  T_SYS="${T_SYS_S:-0}s"
  T_RSS="${T_RSS_MIB} MiB"
}

cpu_per_req() { # $1 requests → µs of CPU per request, or —
  awk "BEGIN{ r=$1; if (r > 0) printf \"%.1f\", (${T_USER_S:-0}+${T_SYS_S:-0})*1000000/r; else printf \"—\" }"
}

# TIME_WAIT drain between connection-churning rows (db cold, pubsub nats —
# both connect per iteration): thousands of loopback TIME_WAIT sockets linger
# ~30-60s, and the next row then runs out of ephemeral ports mid-run
# (EADDRNOTAVAIL reads as engine errors — the machine's ceiling, not the
# engine's). Settle on the DIRECT measure — TIME_WAIT sockets against the
# target port (ss on Linux, netstat on macOS) — waiting for the count to
# drain below 1000. Up to ~2 min.
tw_timewait() { # $1 port
  local port="$1"
  # Whole-port match only: a bare ":$port" substring would also count
  # ephemeral ports that start with it (":5432" in ":54321").
  if command -v ss >/dev/null 2>&1; then
    ss -tan state time-wait 2>/dev/null | grep -cE ":$port([[:space:]]|$)" || true
  elif command -v netstat >/dev/null 2>&1; then
    netstat -an -p tcp 2>/dev/null | grep TIME_WAIT | grep -cE "[.:]$port([[:space:]]|$)" || true
  else
    echo 0
  fi
}
tw_settle() { # $1 port, $2 target name (for the log lines)
  local port="$1" name="$2" try tw
  for try in $(seq 1 24); do
    tw=$(tw_timewait "$port")
    if [[ "$tw" -lt 1000 ]]; then
      [[ "$try" == 1 ]] || echo "  ($name settled after $(( (try - 1) * 5 ))s: $tw TIME_WAIT left against port $port)" >&2
      return 0
    fi
    [[ "$try" == 1 ]] && echo "  $tw TIME_WAIT sockets against $name port $port — waiting for the drain" >&2
    sleep 5
  done
  echo "warning: still $tw TIME_WAIT sockets against port $port after 120s — the next cold row may hit EADDRNOTAVAIL" >&2
}

# Every row starts from drained ports, not just the connection-churning
# suites: a row that reconnects per call (std/grpc@v1, cold db/nats, a
# high-rate open-model row) leaves thousands of TIME_WAIT sockets, and the
# NEXT row — whatever engine — would otherwise be measured against a
# half-exhausted ephemeral range. Cheap when clean (one ss/netstat call per
# target port); the ports are the serve targets plus whichever fixture
# servers this run uses.
settle_ports() {
  local port
  for port in "$PORT" "$TLS_PORT" "${GRPC_ADDR##*:}" "${RAW_ADDR##*:}" "${H2_ADDR##*:}" "${GQL_ADDR##*:}" \
    "${DB_HOSTPORT##*:}" "${MYSQL_HOSTPORT##*:}" "${NATS_HOSTPORT##*:}"; do
    [[ -n "$port" ]] && tw_settle "$port" "target"
  done
  return 0
}

# Instrumented run + metric parse into shell vars. $1 label, $2 cmd,
# $3 parse kind (text|locust-csv), $4 file to parse (defaults to stdout log).
requests=0 rps=0 avg_ms=0 p50_ms=0 p90_ms=0 p95_ms=0 p99_ms=0 min_ms=0 max_ms=0 err_pct=0 parse_ok=0
STRICT_FAILURES=()
# Record a strict-mode failure (always printed; fatal at the end of the run
# when BENCH_STRICT=1).
strict_fail() {
  STRICT_FAILURES+=("$1")
  echo "warning: $1" >&2
}

measure() {
  local label="$1" cmd="$2" kind="${3:-text}" parse_file="${4:-}"
  local out="$WORKDIR/out.$$"
  settle_ports
  run_timed "$out" "$cmd"
  eval "$($METRICS parse "$kind" "${parse_file:-$out}")"
  if [[ "$parse_ok" != 1 ]]; then
    # Show why: exit code plus the tail of the tool's stdout and of its
    # stderr (which shares the file with /usr/bin/time's statistics).
    {
      echo "  ↳ '$label' exited $T_RC (wall ${T_WALL:-?}); stdout tail:"
      tail -n 8 "$out" 2>/dev/null | sed 's/^/      /'
      echo "  ↳ stderr tail:"
      grep -vE '^\s*(Command being timed|User time|System time|Percent of CPU|Elapsed|Average|Maximum resident|Major|Minor|Voluntary|Involuntary|Swaps|File system|Socket|Signals|Page size|Exit status|[0-9.]+ +(real|user|sys))' \
        "$WORKDIR/time.$$" 2>/dev/null | tail -n 8 | sed 's/^/      /'
    } >&2
    strict_fail "no metrics parsed for '$label'"
  fi
}

json_row() { # $1 suite file, $2 label — records last measure() + T_* values
  $METRICS append "$RESULTS_D/$1" "$2" \
    requests="$requests" rps="$rps" avg_ms="$avg_ms" p50_ms="$p50_ms" \
    p90_ms="$p90_ms" p95_ms="$p95_ms" p99_ms="$p99_ms" err_pct="$err_pct" \
    user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
}

# ---------------------------------------------------------------------------
# Scenario list shared by overhead/throughput/startup: name|builder|kind
# ---------------------------------------------------------------------------

scenario_names=()
scenario_builders=()
if [[ "$HAS_LOCUST" == 1 ]]; then
  scenario_names+=("locust (native)" "perfscale (locust)")
  scenario_builders+=("cmd_locust_native" "cmd_locust_wrapped")
fi
if [[ "$HAS_K6" == 1 ]]; then
  scenario_names+=("k6 (native)" "perfscale (k6)")
  scenario_builders+=("cmd_k6_native" "cmd_k6_wrapped")
fi
scenario_names+=("perfscale (yaml)")
scenario_builders+=("cmd_yaml_get")
cmd_yaml_get() { cmd_yaml "$1" "$2" "$WORKDIR/yaml-get.yaml"; }
cmd_yaml_get_quiet() { cmd_yaml "$1" "$2" "$WORKDIR/yaml-get.yaml" "--quiet"; }

if [[ "$HAS_WASM" == 1 ]]; then
  scenario_names+=("perfscale (wasm)")
  scenario_builders+=("cmd_wasm_get")
fi
cmd_wasm_get() { cmd_wasm "$1" "$2" "$WORKDIR/yaml-get.yaml"; }

# The yaml engine logs one line per request by default, which costs real CPU
# and syscalls under load — the quiet row shows the engine's price without
# that logging, side by side with the logged one so the comparison is honest.
HAS_QUIET=0
if "$BIN" run --help 2>/dev/null | grep -q -- '--quiet'; then
  HAS_QUIET=1
  scenario_names+=("perfscale (yaml quiet)")
  scenario_builders+=("cmd_yaml_get_quiet")
else
  echo "skipping quiet scenarios: this perfscale binary has no 'run --quiet'" >&2
fi

# JMeter rows on top (overhead/startup via hyperfine, throughput via the
# plan's .jtl): kept out of scenario_* so suites without a JMeter plan shape
# (yaml/library/…) don't inherit them.
hf_names=("${scenario_names[@]}")
hf_builders=("${scenario_builders[@]}")

# gcannon joins throughput (and saturation below) after the hyperfine lists
# are copied: it has no wrapper twin, so the startup suite's native-vs-
# wrapped pairing doesn't apply. One connection per VU, keep-alive, no
# pipelining (-p 1 — no other engine pipelines), worker threads = cores but
# never more than connections. --json is its machine-readable summary.
GCANNON_THREADS="${GCANNON_THREADS:-$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)}"
cmd_gcannon_native() { # $1 connections, $2 duration
  local t="$GCANNON_THREADS"
  [[ "$1" -lt "$t" ]] && t="$1"
  echo "gcannon $TARGET/health -c $1 -t $t -d $2 -p 1 --json"
}
if [[ "$HAS_GCANNON" == 1 ]]; then
  scenario_names+=("gcannon (native)")
  scenario_builders+=("cmd_gcannon_native")
fi
# zrk joins the same way. Closed loop (--closed: each connection sends its
# next request when the previous one returns — the model every other row
# uses); the latency suite runs it open-model instead. Threads as gcannon.
cmd_zrk_native() { # $1 connections, $2 duration, $3 rate (optional → closed)
  local t="$GCANNON_THREADS"
  [[ "$1" -lt "$t" ]] && t="$1"
  local mode="--closed"
  [[ -n "${3:-}" ]] && mode="-R $3"
  echo "zrk -t $t -c $1 -d $2 $mode --format json --plain $TARGET/health"
}
if [[ "$HAS_ZRK" == 1 ]]; then
  scenario_names+=("zrk (native)")
  scenario_builders+=("cmd_zrk_native")
fi
if [[ "$HAS_JMETER" == 1 ]]; then
  hf_names+=("jmeter (native)" "perfscale (jmeter)")
  hf_builders+=("cmd_jmeter_native" "cmd_jmeter_wrapped")
fi
# Throughput runs every scenario (gcannon/zrk included) plus the JMeter rows.
tput_names=("${scenario_names[@]}")
tput_builders=("${scenario_builders[@]}")
if [[ "$HAS_JMETER" == 1 ]]; then
  tput_names+=("jmeter (native)" "perfscale (jmeter)")
  tput_builders+=("cmd_jmeter_native" "cmd_jmeter_wrapped")
fi

build_cmd() { # $1 builder, $2 vus, $3 duration, $4 csv prefix (locust native), $5 .jtl (jmeter, optional)
  case "$1" in
    cmd_locust_native) cmd_locust_native "$2" "$3" "$TARGET" 0 "$4" ;;
    cmd_locust_wrapped) cmd_locust_wrapped "$2" "$3" "$TARGET" 0 ;;
    cmd_k6_native) cmd_k6_native "$2" "$3" "$TARGET" 0 ;;
    cmd_k6_wrapped) cmd_k6_wrapped "$2" "$3" "$TARGET" 0 ;;
    cmd_yaml_get) cmd_yaml_get "$2" "$3" ;;
    cmd_yaml_get_quiet) cmd_yaml_get_quiet "$2" "$3" ;;
    cmd_jmeter_native) cmd_jmeter_native "$2" "$3" "${5:-}" ;;
    cmd_jmeter_wrapped) cmd_jmeter_wrapped "$2" "$3" "${5:-}" ;;
    cmd_wasm_get) cmd_wasm_get "$2" "$3" ;;
    cmd_gcannon_native) cmd_gcannon_native "$2" "$3" ;;
    cmd_zrk_native) cmd_zrk_native "$2" "$3" ;;
  esac
}

run_hyperfine() { # $1 vus, $2 duration, $3 runs, $4 md out, $5 json out
  settle_ports
  local args=(--warmup "$WARMUP" --runs "$3" --export-markdown "$4" --export-json "$5")
  local i
  for i in "${!hf_names[@]}"; do
    args+=(--command-name "${hf_names[$i]}" \
      "$(build_cmd "${hf_builders[$i]}" "$1" "$2" "$WORKDIR/loc-hf")")
  done
  hyperfine "${args[@]}"
}

# ---------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------

: >"$OUTPUT"
section() { printf '\n## %s\n\n' "$1" >>"$OUTPUT"; }

$METRICS setobj "$RESULTS_D/meta.json" \
  vus="$VUS" duration="$DURATION" runs="$RUNS" \
  git="$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)" \
  timestamp="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

# --- SyTester rows ------------------------------------------------------------
# SyTester (gitverse.ru/sbertech/sytester) has no closed (VU) model: it
# generates a fixed TPS. Its rows join the throughput, saturation, grpc and
# db tables offering its maximum rate (SYT_RATE, default 10000 — the plan
# schema's tps ceiling), i.e. "as fast as SyTester goes", next to the other
# engines' fixed-VU rows. On whenever SyTester is available (HAS_SYTESTER),
# like the other competitor engines.

SYT_ON=0
if [[ "$HAS_SYTESTER" == 1 ]]; then
  SYT_ON=1
  # One SyTester row, start to finish: boot the JVM (fresh H2 db in a temp
  # dir), optionally upload a proto set (SYT_PROTO, gRPC rows), run the plan
  # template once as an unrecorded warm-up and once measured, wait for each
  # report to leave `running`, print one JSON line for the sytester-json
  # parser, then stop the JVM. $1 plan template (@NAME@ / @DUR@ are filled
  # in here), $2 measured duration. Port/java/jar come from the environment.
  cat >"$WORKDIR/sytester_run.sh" <<'EOF'
#!/usr/bin/env bash
set -u
tpl="$1" dur="$2"
api="http://127.0.0.1:${SYT_PORT}"
now() { python3 -c 'import time; print(time.time())'; }
dir="$(mktemp -d)"
cd "$dir" || exit 1
t0="$(now)"
"$SYTESTER_JAVA" -Dserver.port="$SYT_PORT" -jar "$SYTESTER_JAR" >"$dir/syt.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; rm -rf "$dir"' EXIT
up=0
for _ in $(seq 1 600); do
  curl -fs -o /dev/null "$api/show/loadedTestplans" && { up=1; break; }
  kill -0 "$pid" 2>/dev/null || break
  sleep 0.5
done
if [[ "$up" != 1 ]]; then
  echo "sytester never came up:" >&2
  tail -20 "$dir/syt.log" >&2
  exit 1
fi
boot_s="$(python3 -c "print(round($(now) - $t0, 2))")"
if [[ -n "${SYT_PROTO:-}" ]]; then
  curl -fs -o /dev/null -X POST -F protoSetName=bench -F protofiles=@"$SYT_PROTO" \
    "$api/action/uploadProtofiles" || { echo "sytester: proto upload failed" >&2; exit 1; }
fi
# $1 plan name, $2 duration → prints the final lastReport JSON.
run_plan() {
  local name="$1" d="$2" report="" status=""
  sed -e "s/@NAME@/$name/g" -e "s/@DUR@/$d/g" "$tpl" >"$dir/$name.yaml"
  curl -fs -o /dev/null -X POST -H 'Content-Type: application/yaml' \
    --data-binary @"$dir/$name.yaml" "$api/action/uploadTestplan" \
    || { echo "sytester: plan upload failed" >&2; return 1; }
  curl -fs -o /dev/null -X POST -H 'Content-Type: application/json' \
    -d "{\"testplanName\":\"$name\"}" "$api/action/start" \
    || { echo "sytester: start failed" >&2; return 1; }
  sleep "${d%s}"
  for _ in $(seq 1 120); do
    report="$(curl -fs "$api/action/lastReport?testplanName=$name" || true)"
    status="$(printf '%s' "$report" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status",""))' 2>/dev/null || true)"
    # `running`/`online` = still going; anything else (finish, stopped,
    # error) is final.
    case "$status" in ""|running|online) ;; *) break ;; esac
    sleep 0.5
  done
  printf '%s' "${report:-null}"
}
# Warm-up at the same rate first: a freshly booted JVM is still JIT-compiling
# and finishing lazy init, and would be measured at a fraction of its speed.
[[ "${SYT_WARMUP%s}" -gt 0 ]] && { run_plan bench-warmup "$SYT_WARMUP" >/dev/null || exit 1; }
report="$(run_plan bench-measured "$dur")" || exit 1
printf '{"configured_s": %s, "boot_s": %s, "report": %s}\n' "${dur%s}" "$boot_s" "${report:-null}"
EOF
  chmod +x "$WORKDIR/sytester_run.sh"

  # Every SyTester plan sets a huge errorsToStop: the default (100) aborts a
  # plan within a second of trouble, and the bench wants the error rate, not
  # an early stop.

  # get: GET /health (GENERATOR).
  cat >"$WORKDIR/syt-get.yaml" <<EOF
name: @NAME@
type: GENERATOR
logLevel: ERROR
testDuration: @DUR@
generator:
  tps: { start: ${SYT_RATE}, max: ${SYT_RATE} }
  testdata: [data]
  transportIn: [http]
  errorsToStop: 1000000000
transports:
  - name: http
    protocol: HTTP
    host: "${TARGET}/health"
    http: { method: GET }
testdatas:
  - name: data
    body: ""
EOF

  # grpc: unary echo against the repo's grpc_echo_server — SyTester's
  # gen-grpc-unary example (proto set uploaded over the REST API). Its
  # sender pool defaults to maxTPS/100 threads; give it SYT_MAX_VUS.
  cat >"$WORKDIR/syt-grpc.yaml" <<EOF
name: @NAME@
type: GENERATOR
logLevel: ERROR
testDuration: @DUR@
generator:
  tps: { start: ${SYT_RATE}, max: ${SYT_RATE} }
  testdata: [data]
  transportIn: [grpc]
  errorsToStop: 1000000000
  grpc: { maxConnections: ${SYT_MAX_VUS} }
transports:
  - name: grpc
    protocol: GRPC
    host: "http://${GRPC_ADDR}"
    request: "perfscale.test.v1.Echo.Unary"
testdatas:
  - name: data
    body: "{'message': 'bench-\${rq_uid}'}"
EOF
  # db: SELECT 1 on a warm connection — SyTester's PgJDBC transport in a
  # STEPS TPS_LOADER, perfscale's std/db-query on a VU-scoped connection.
  cat >"$WORKDIR/syt-db.yaml" <<EOF
name: @NAME@
type: STEPS
logLevel: ERROR
testDuration: @DUR@
steps:
  entry: tps
  steps:
    - name: tps
      type: TPS_LOADER
      tpsLoader:
        tps: { start: "${SYT_RATE}" }
        duration: "@DUR@"
        workload: query
        asyncMode: false
        errorsToStop: 1000000000
    - name: query
      type: PUT
      transport: pg
      testdata: sel
      timeout: 5s
transports:
  - name: pg
    protocol: POSTGRES
    host: "jdbc:postgresql://${DB_HOSTPORT}/${DB_NAME}"
    login: ${DB_USER}
    password: ${DB_PASS}
testdatas:
  - name: sel
    body: "SELECT 1"
EOF
fi

# syt_measure $1 scenario (get|grpc), $2 duration (the table's) — one
# SyTester row via measure();
# sets the usual metric vars plus boot_s. Prints nothing.
syt_measure() {
  local proto=""
  [[ "$1" == grpc ]] && proto="SYT_PROTO=$ROOT/crates/perfscale-core/proto/echo.proto"
  boot_s=0
  measure "sytester-$1" "env SYT_PORT=$SYT_PORT SYT_WARMUP=$SYT_WARMUP SYTESTER_JAVA=$SYTESTER_JAVA SYTESTER_JAR=$SYTESTER_JAR $proto $WORKDIR/sytester_run.sh $WORKDIR/syt-$1.yaml $2" sytester-json
}
SYT_LABEL="sytester (${SYT_RATE} TPS)"
SYT_NOTE="_\`$SYT_LABEL\`: SyTester Community Edition has no VU model — it offers a fixed rate, here its maximum (\`SYT_RATE\`). One JVM per row (REST-driven, ${SYT_WARMUP} warm-up first), so its CPU and RSS cover the whole JVM lifetime; latencies are whole milliseconds._"

# --- overhead ---------------------------------------------------------------

if has_suite overhead; then
  if [[ "$HAS_HYPERFINE" == 1 ]]; then
    echo "suite: overhead" >&2
    run_hyperfine "$VUS" "$DURATION" "$RUNS" "$WORKDIR/overhead.md" "$RESULTS_D/overhead.json"
    section "Wall-clock at fixed duration (hyperfine, ${DURATION})"
    cat "$WORKDIR/overhead.md" >>"$OUTPUT"
    printf '\n_All scenarios run for a fixed %s, so wall time mostly measures the\nduration itself — near-1.00 relative numbers mean the wrapper adds no wall\ntime. Startup cost is isolated in the startup suite below._\n' "$DURATION" >>"$OUTPUT"
  else
    echo "skipping overhead suite: hyperfine not on PATH" >&2
  fi
fi

# --- throughput --------------------------------------------------------------

if has_suite throughput; then
  echo "suite: throughput" >&2
  tputs_rows=""
  res_rows=""
  for i in "${!tput_names[@]}"; do
    name="${tput_names[$i]}"
    echo "  $name" >&2
    csv_prefix="$WORKDIR/loc-tput"
    jtl="$WORKDIR/tput.jtl"
    kind="text" parse_file=""
    case "${tput_builders[$i]}" in
      cmd_locust_native) kind="locust-csv" parse_file="${csv_prefix}_stats.csv" ;;
      cmd_jmeter_*) kind="jmeter-jtl" parse_file="$jtl" ;;
      cmd_gcannon_native) kind="gcannon-json" ;;
      cmd_zrk_native) kind="zrk-json" ;;
    esac
    measure "$name" \
      "$(build_cmd "${tput_builders[$i]}" "$VUS" "$DURATION" "$csv_prefix" "$jtl")" \
      "$kind" "$parse_file"
    json_row throughput.json "$name"
    tputs_rows="$tputs_rows| $name | $requests | $rps | $avg_ms | $p50_ms | $p95_ms | $p99_ms | $err_pct% |
"
    res_rows="$res_rows| $name | $T_WALL | $T_USER | $T_SYS | $(cpu_per_req "$requests") µs | $T_RSS | $T_IO |
"
  done

  if [[ "$SYT_ON" == 1 ]]; then
    echo "  $SYT_LABEL" >&2
    syt_measure get "$DURATION"
    json_row throughput.json "$SYT_LABEL"
    tputs_rows="$tputs_rows| $SYT_LABEL | $requests | $rps | $avg_ms | $p50_ms | $p95_ms | $p99_ms | $err_pct% |
"
    res_rows="$res_rows| $SYT_LABEL | $T_WALL | $T_USER | $T_SYS | $(cpu_per_req "$requests") µs | $T_RSS | $T_IO |
"
  fi

  section "Throughput & latency (${VUS} VUs, ${DURATION})"
  {
    echo "| Scenario | Requests | RPS | avg ms | p50 ms | p95 ms | p99 ms | Err |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|"
    printf '%s' "$tputs_rows"
    echo
    echo "_Same fixed duration for every scenario — compare RPS, not wall time._"
    if [[ "$HAS_GCANNON" == 1 ]]; then
      echo
      echo "_**gcannon** (HttpArena's io_uring HTTP/1.1 generator, Linux only): one"
      echo "keep-alive connection per VU, no pipelining (\`-p 1\` — no other engine"
      echo "pipelines), worker threads = cores (capped at connections). Its JSON"
      echo "summary has no p95 (shown as 0); latency is µs-resolution, client-side._"
    fi
    if [[ "$HAS_ZRK" == 1 ]]; then
      echo
      echo "_**zrk** (HttpArena's open-model generator) runs \`--closed\` here —"
      echo "one keep-alive connection per VU, next request on response, the same"
      echo "model as the other rows; threads as gcannon. Open-model numbers are in"
      echo "the fixed-rate latency section._"
    fi
    [[ "$SYT_ON" == 1 ]] && { echo; echo "$SYT_NOTE"; }
  } >>"$OUTPUT"

  section "Resources (same runs as throughput)"
  {
    echo "| Scenario | Wall | User | Sys | CPU per req | Peak RSS | IO ops |"
    echo "|---|---|---|---|---:|---|---|"
    printf '%s' "$res_rows"
    echo
    echo "_IO ops \`N in / M out\`: filesystem read (\`in\`) / write (\`out\`) operation counts"
    echo "from \`/usr/bin/time\` — GNU fs-block inputs/outputs on Linux, BSD block"
    echo "input/output operations on macOS. \`0 in\` usually means a warm page cache."
    echo "Units differ by OS; compare within this report only._"
  } >>"$OUTPUT"
fi

# --- startup -----------------------------------------------------------------

if has_suite startup; then
  if [[ "$HAS_HYPERFINE" == 1 ]]; then
    echo "suite: startup" >&2
    run_hyperfine "$VUS" "$STARTUP_DURATION" "$STARTUP_RUNS" \
      "$WORKDIR/startup.md" "$WORKDIR/startup-hf.json"
    section "Startup overhead (${STARTUP_DURATION} runs)"
    {
      echo "| Scenario | Mean [s] | Overhead vs native | Overhead vs ideal |"
      echo "|---|---:|---:|---:|"
      $METRICS startup "$WORKDIR/startup-hf.json" "$RESULTS_D/startup.json" "$STARTUP_DURATION"
      echo
      echo "_At a ${STARTUP_DURATION} test duration the wrapper's startup cost is a visible"
      echo "fraction of wall time. 'vs native' subtracts the bare engine; 'vs ideal'"
      echo "subtracts the test duration itself (startup + teardown of the whole stack)._"
    } >>"$OUTPUT"
  else
    echo "skipping startup suite: hyperfine not on PATH" >&2
  fi
fi

# --- scaling -----------------------------------------------------------------

if has_suite scaling; then
  echo "suite: scaling" >&2
  section "VU scaling (${SCALING_DURATION} per point)"
  {
    echo "| Engine | VUs | Requests | RPS | p95 ms | Err | CPU (u+s) | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"
  for engine in k6 locust jmeter yaml yaml-quiet wasm; do
    [[ "$engine" == k6 && "$HAS_K6" != 1 ]] && continue
    [[ "$engine" == locust && "$HAS_LOCUST" != 1 ]] && continue
    [[ "$engine" == jmeter && "$HAS_JMETER" != 1 ]] && continue
    [[ "$engine" == wasm && "$HAS_WASM" != 1 ]] && continue
    [[ "$engine" == yaml-quiet && "$HAS_QUIET" != 1 ]] && continue
    for v in $SCALING_VUS; do
      echo "  $engine @ $v VUs" >&2
      case "$engine" in
        k6) measure "k6@$v" "$(cmd_k6_native "$v" "$SCALING_DURATION" "$TARGET" 0)" ;;
        locust)
          measure "locust@$v" \
            "$(cmd_locust_native "$v" "$SCALING_DURATION" "$TARGET" 0 "$WORKDIR/loc-scale")" \
            locust-csv "$WORKDIR/loc-scale_stats.csv" ;;
        jmeter)
          measure "jmeter@$v" "$(cmd_jmeter_native "$v" "$SCALING_DURATION" "$WORKDIR/scale.jtl")" \
            jmeter-jtl "$WORKDIR/scale.jtl" ;;
        yaml) measure "yaml@$v" "$(cmd_yaml "$v" "$SCALING_DURATION" "$WORKDIR/yaml-get.yaml")" ;;
        yaml-quiet) measure "yaml-quiet@$v" "$(cmd_yaml "$v" "$SCALING_DURATION" "$WORKDIR/yaml-get.yaml" --quiet)" ;;
        wasm) measure "wasm@$v" "$(cmd_wasm "$v" "$SCALING_DURATION" "$WORKDIR/yaml-get.yaml")" ;;
      esac
      json_row scaling.json "$engine@$v"
      cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
      echo "| $engine | $v | $requests | $rps | $p95_ms | $err_pct% | $cpu_total | $T_RSS |" >>"$OUTPUT"
    done
  done
fi

# --- saturation ---------------------------------------------------------------

if has_suite saturation; then
  echo "suite: saturation" >&2
  section "Saturation (max RPS at ${SAT_VUS} VUs, ${SAT_DURATION})"
  {
    echo "| Engine | Requests | RPS | p95 ms | p99 ms | Err | CPU (u+s) |"
    echo "|---|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  for engine in k6 locust jmeter yaml yaml-quiet wasm gcannon zrk; do
    [[ "$engine" == k6 && "$HAS_K6" != 1 ]] && continue
    [[ "$engine" == locust && "$HAS_LOCUST" != 1 ]] && continue
    [[ "$engine" == jmeter && "$HAS_JMETER" != 1 ]] && continue
    [[ "$engine" == wasm && "$HAS_WASM" != 1 ]] && continue
    [[ "$engine" == yaml-quiet && "$HAS_QUIET" != 1 ]] && continue
    [[ "$engine" == gcannon && "$HAS_GCANNON" != 1 ]] && continue
    [[ "$engine" == zrk && "$HAS_ZRK" != 1 ]] && continue
    echo "  $engine" >&2
    case "$engine" in
      zrk) measure "zrk-sat" "$(cmd_zrk_native "$SAT_VUS" "$SAT_DURATION")" zrk-json ;;
      gcannon) measure "gcannon-sat" "$(cmd_gcannon_native "$SAT_VUS" "$SAT_DURATION")" gcannon-json ;;
      k6) measure "k6-sat" "$(cmd_k6_native "$SAT_VUS" "$SAT_DURATION" "$TARGET" 0)" ;;
      locust)
        measure "locust-sat" \
          "$(cmd_locust_native "$SAT_VUS" "$SAT_DURATION" "$TARGET" 0 "$WORKDIR/loc-sat")" \
          locust-csv "$WORKDIR/loc-sat_stats.csv" ;;
      jmeter)
        measure "jmeter-sat" "$(cmd_jmeter_native "$SAT_VUS" "$SAT_DURATION" "$WORKDIR/sat.jtl")" \
          jmeter-jtl "$WORKDIR/sat.jtl" ;;
      yaml) measure "yaml-sat" "$(cmd_yaml "$SAT_VUS" "$SAT_DURATION" "$WORKDIR/yaml-get.yaml")" ;;
      yaml-quiet) measure "yaml-quiet-sat" "$(cmd_yaml "$SAT_VUS" "$SAT_DURATION" "$WORKDIR/yaml-get.yaml" --quiet)" ;;
      wasm) measure "wasm-sat" "$(cmd_wasm "$SAT_VUS" "$SAT_DURATION" "$WORKDIR/yaml-get.yaml")" ;;
    esac
    json_row saturation.json "$engine"
    cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
    echo "| $engine | $requests | $rps | $p95_ms | $p99_ms | $err_pct% | $cpu_total |" >>"$OUTPUT"
  done
  if [[ "$SYT_ON" == 1 ]]; then
    echo "  $SYT_LABEL" >&2
    syt_measure get "$SAT_DURATION"
    json_row saturation.json "$SYT_LABEL"
    cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
    echo "| $SYT_LABEL | $requests | $rps | $p95_ms | $p99_ms | $err_pct% | $cpu_total |" >>"$OUTPUT"
  fi
  {
    echo
    echo "_Load generator and \`perfscale serve\` share this machine's CPU, so these"
    echo "ceilings include the target's cost. If two engines plateau at a similar"
    echo "RPS, the serve target (or the CPU) is likely the bottleneck, not the engine._"
    if [[ "$HAS_GCANNON" == 1 ]]; then
      echo
      echo "_**gcannon** (HttpArena's io_uring HTTP/1.1 generator, Linux only): one"
      echo "keep-alive connection per VU, no pipelining (\`-p 1\` — no other engine"
      echo "pipelines), worker threads = cores (capped at connections). Its JSON"
      echo "summary has no p95 (shown as 0); latency is µs-resolution, client-side._"
    fi
    if [[ "$HAS_ZRK" == 1 ]]; then
      echo
      echo "_**zrk** (HttpArena's open-model generator) runs \`--closed\` here —"
      echo "one keep-alive connection per VU, next request on response, the same"
      echo "model as the other rows; threads as gcannon. Open-model numbers are in"
      echo "the fixed-rate latency section._"
    fi
    [[ "$SYT_ON" == 1 ]] && { echo; echo "$SYT_NOTE"; }
  } >>"$OUTPUT"
fi

# --- latency (fixed rate, CO-corrected) --------------------------------------

if has_suite latency; then
  echo "suite: latency" >&2
  # perfscale arrival configs: a 1s ramp to LAT_RATE, then LAT_DURATION at it.
  # The pool is LAT_CONNS VUs, all pre-allocated — the same concurrency zrk
  # gets as connections.
  lat_cfg() { # $1 file, $2 co_correct (true|false)
    printf 'arrival:\n  max_vus: %s\n  pre_allocated_vus: %s\n  co_correct: %s\n  stages:\n    - { duration: 1s, rate: %s }\n    - { duration: %s, rate: %s }\n' \
      "$LAT_CONNS" "$LAT_CONNS" "$2" "$LAT_RATE" "$LAT_DURATION" "$LAT_RATE" >"$1"
  }
  lat_cfg "$WORKDIR/lat-co.yaml" true
  lat_cfg "$WORKDIR/lat-drop.yaml" false
  section "Fixed-rate latency (${LAT_RATE} req/s, ${LAT_CONNS} conns, ${LAT_DURATION})"
  {
    echo "| Engine | Achieved RPS | p50 ms | p90 ms | p99 ms | max ms | Dropped | CPU (u+s) |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  for engine in zrk perfscale-co perfscale-drop k6-drop; do
    [[ "$engine" == zrk && "$HAS_ZRK" != 1 ]] && continue
    [[ "$engine" == k6-drop && "$HAS_K6" != 1 ]] && continue
    echo "  $engine" >&2
    dropped=0
    case "$engine" in
      zrk) measure "zrk-lat" "$(cmd_zrk_native "$LAT_CONNS" "$LAT_DURATION" "$LAT_RATE")" zrk-json ;;
      perfscale-co) measure "perfscale-co-lat" "$BIN run -f $WORKDIR/yaml-get.yaml -c $WORKDIR/lat-co.yaml --quiet" arrival-text ;;
      perfscale-drop) measure "perfscale-drop-lat" "$BIN run -f $WORKDIR/yaml-get.yaml -c $WORKDIR/lat-drop.yaml --quiet" arrival-text ;;
      k6-drop) measure "k6-drop-lat" "env BENCH_RATE=$LAT_RATE BENCH_VUS=$LAT_CONNS BENCH_DURATION=$LAT_DURATION BENCH_TARGET=$TARGET/health k6 run --quiet $WORKDIR/script-arrival.js" k6-arrival-text ;;
    esac
    json_row latency.json "$engine"
    cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
    echo "| $engine | $rps | $p50_ms | $p90_ms | $p99_ms | $max_ms | $dropped | $cpu_total |" >>"$OUTPUT"
  done
  {
    echo
    echo "_Latency is measured from each request's **scheduled** start"
    echo "(coordinated-omission-corrected): zrk natively, perfscale via"
    echo "\`engine_arrival_iteration_ms\`. **perfscale-co** is"
    echo "\`arrival.co_correct: true\` (queue on saturation, sub-ms pacing);"
    echo "**perfscale-drop** is the default k6-style arrival, which drops permits"
    echo "a saturated pool cannot take — its tail looks shorter by exactly the"
    echo "requests in the Dropped column. Achieved RPS includes the 1s ramp for"
    echo "the perfscale rows. **k6-drop** is k6's constant-arrival-rate executor"
    echo "(same pool size, no ramp); its latency is \`http_req_duration\`, timed"
    echo "from the actual send rather than the scheduled start._"
  } >>"$OUTPUT"
fi

# --- yaml ---------------------------------------------------------------------

if has_suite yaml; then
  echo "suite: yaml" >&2
  section "Native YAML engine scenarios (${VUS} VUs, ${YAML_DURATION})"
  {
    echo "| Scenario | Requests | RPS | p95 ms | Err | CPU per req | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"
  yaml_scenarios="get get-quiet check post multi"
  for sc in $yaml_scenarios; do
    file="$WORKDIR/yaml-$sc.yaml"
    flags=""
    if [[ "$sc" == "get-quiet" ]]; then
      [[ "$HAS_QUIET" == 1 ]] || continue
      file="$WORKDIR/yaml-get.yaml"
      flags="--quiet"
    fi
    echo "  $sc" >&2
    measure "yaml-$sc" "$(cmd_yaml "$VUS" "$YAML_DURATION" "$file" "$flags")"
    json_row yaml.json "$sc"
    echo "| $sc | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  done
  {
    echo
    echo "_get = single GET; get-quiet = the same GET with \`--quiet\` (per-request"
    echo "logging suppressed — the delta against \`get\` is the logging cost);"
    echo "check = GET + inline \`status: 200\` check; post = POST"
    echo "with a JSON body (the serve target logs each metrics batch, so this row"
    echo "includes some target-side cost); multi = two steps with \`outputs\` +"
    echo "\`\${{ ... }}\` interpolation + check. Deltas against \`get\` price each"
    echo "feature of the step engine._"
  } >>"$OUTPUT"
fi

# --- ws ---------------------------------------------------------------------

if has_suite ws && [[ "$HAS_WS" == 1 ]]; then
  echo "suite: ws" >&2
  section "WebSocket echo (${VUS} VUs, ${WS_DURATION}, ${WS_ROUNDS} round-trips/connection)"
  {
    echo "| Scenario | Messages | Msgs/s | RTT avg ms | RTT p50 ms | RTT p95 ms | RTT p99 ms |"
    echo "|---|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  ws_target="ws://127.0.0.1:${PORT}/ws"
  # locust is not in this suite on purpose: it has no built-in WebSocket
  # support (the third-party locust-plugins WebSocketUser is out of scope).
  ws_names=()
  ws_cmds=()
  if [[ "$HAS_K6" == 1 ]]; then
    ws_names+=("k6 (native)" "perfscale (k6)")
    ws_cmds+=("BENCH_VUS=$VUS BENCH_DURATION=$WS_DURATION BENCH_WS_ROUNDS=$WS_ROUNDS BENCH_TARGET=$ws_target k6 run --quiet $WORKDIR/ws.js"
      "BENCH_VUS=$VUS BENCH_DURATION=$WS_DURATION BENCH_WS_ROUNDS=$WS_ROUNDS BENCH_TARGET=$ws_target $BIN run --k6 $WORKDIR/ws.js")
  fi
  ws_names+=("perfscale (yaml)")
  ws_cmds+=("$(cmd_yaml "$VUS" "$WS_DURATION" "$WORKDIR/ws.yaml")")
  if [[ "$HAS_WASM" == 1 ]]; then
    ws_names+=("perfscale (wasm)")
    ws_cmds+=("$(cmd_wasm "$VUS" "$WS_DURATION" "$WORKDIR/ws.yaml")")
  fi
  for i in "${!ws_names[@]}"; do
    echo "  ${ws_names[$i]}" >&2
    measure "${ws_names[$i]}" "${ws_cmds[$i]}" ws-text
    json_row ws.json "${ws_names[$i]}"
    echo "| ${ws_names[$i]} | $requests | $rps | $avg_ms | $p50_ms | $p95_ms | $p99_ms |" >>"$OUTPUT"
  done
  echo "  perfscale (handshake)" >&2
  measure "ws-handshake" "$(cmd_yaml "$VUS" "$WS_DURATION" "$WORKDIR/ws-handshake.yaml")"
  json_row ws.json "perfscale (handshake)"
  section "WebSocket handshake (${VUS} VUs, ${WS_DURATION})"
  {
    echo "| Scenario | Connections | Connections/s | p50 ms | p95 ms | p99 ms | Err | CPU per connection | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|"
    echo "| perfscale (handshake+close) | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |"
  } >>"$OUTPUT"
  {
    echo
    echo "_Each connection performs ${WS_ROUNDS} echo round-trips (send, wait for"
    echo "the echo, send the next) against \`serve\`'s \`/ws\` endpoint. Messages"
    echo "counts sent messages; RTT is send→echo latency. The k6 scenarios"
    echo "report the same two metrics via a custom Trend/Counter pair._"
  } >>"$OUTPUT"
fi

# --- boundary ---------------------------------------------------------------

if has_suite boundary; then
  echo "suite: boundary" >&2
  # High-VU ramps exhaust file descriptors fast (one socket per VU); lift the
  # soft limit to the hard cap where permitted. Best-effort: macOS and some
  # CI containers refuse, and a lower ceiling simply shows up as the
  # boundary — which is exactly what this suite measures.
  ulimit -n 1048576 2>/dev/null || ulimit -n "$(ulimit -Hn)" 2>/dev/null || true

  b_dur_s="${BOUNDARY_DURATION%s}"
  b_out="$WORKDIR/boundary-out.$$"
  b_last_rung="${BOUNDARY_LADDER##* }"
  # tr is byte-oriented and would mangle a multibyte separator — keep this
  # rendering ASCII via sed.
  b_ladder_pretty="$(echo "$BOUNDARY_LADDER" | sed 's/ /, /g')"
  section "1% error boundary (ladder: ${b_ladder_pretty} VUs, ${BOUNDARY_DURATION} per rung)"
  {
    echo "| Engine | Boundary | Achieved VUs | Achieved RPS | p95 ms | Peak RSS | CPU (u+s) |"
    echo "|---|---|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"

  # Native-engine staged-ramp config for one ladder rung. Prints the path.
  boundary_native_cfg() {
    local path="$WORKDIR/boundary-cfg-$1.yaml"
    [[ -f "$path" ]] || printf 'stages:\n  - duration: "%s"\n    target: %s\n' \
      "$BOUNDARY_DURATION" "$1" >"$path"
    echo "$path"
  }

  # Command builders, one per engine row: $1 = ladder rung (ramp target).
  b_cmd_k6_native() {
    echo "BENCH_TARGET=$TARGET/health BENCH_MAX_VUS=$1 BENCH_DURATION=$BOUNDARY_DURATION BENCH_ERR_PCT=$BOUNDARY_ERR_PCT k6 run $WORKDIR/boundary.js"
  }
  b_cmd_k6_wrapped() {
    echo "BENCH_TARGET=$TARGET/health BENCH_MAX_VUS=$1 BENCH_DURATION=$BOUNDARY_DURATION BENCH_ERR_PCT=$BOUNDARY_ERR_PCT $BIN run --k6 $WORKDIR/boundary.js"
  }
  b_cmd_locust() {
    echo "BENCH_MAX_VUS=$1 BENCH_DURATION_S=$b_dur_s locust -f $WORKDIR/boundary_locust.py --headless --host $TARGET --run-time $((b_dur_s + 10))s --csv $WORKDIR/b-loc-$1 --csv-full-history"
  }
  b_cmd_jmeter() {
    sed -e "s/@VUS@/$1/" -e "s/@RAMP@/$b_dur_s/" \
      -e "s/@SECS@/$((b_dur_s + 10))/" -e "s/@PORT@/$PORT/" \
      "$WORKDIR/plan-boundary-template.jmx" >"$WORKDIR/plan-boundary-$1.jmx"
    echo "cd $WORKDIR && HEAP='$BOUNDARY_JMETER_HEAP' jmeter -n -t $WORKDIR/plan-boundary-$1.jmx -Jsummariser.interval=2"
  }
  b_cmd_native() {
    echo "$BIN run -f $WORKDIR/boundary.yaml -c $(boundary_native_cfg "$1")${LOUD:+ $LOUD}"
  }

  # boundary_ladder $1 label, $2 parse kind, $3 command builder
  # Climbs BOUNDARY_LADDER: at each rung the engine ramps 0→rung over
  # BOUNDARY_DURATION. A rung ends the climb when the cumulative error rate
  # crosses BOUNDARY_ERR_PCT percent OR the process dies (OOM, crash — a
  # non-zero exit without a detected crossing; that IS the boundary, recorded
  # with a note). Engines that survive a rung move on to the next one.
  #
  # Before each run the target must accept fresh connections: a previous
  # engine's high-VU rung leaves tens of thousands of loopback TIME_WAIT
  # sockets behind, and with an exhausted ephemeral port range the NEXT
  # engine's every connect fails instantly (EADDRNOTAVAIL) — a bogus "1 VU,
  # 100% errors" boundary that measures the machine's drain window, not the
  # engine. The probe is 50 sequential fresh curl connections; it waits for a
  # clean round for up to ~100s (a TIME_WAIT generation is ~60s).
  boundary_settle() {
    local try fails
    for try in $(seq 1 20); do
      fails=0
      for _ in $(seq 1 50); do
        curl -sf "$TARGET/health" >/dev/null || fails=$((fails + 1))
      done
      if [[ "$fails" == 0 ]]; then
        [[ "$try" == 1 ]] || echo "  (settled after $(( (try - 1) * 5 ))s of TIME_WAIT drain)" >&2
        return 0
      fi
      [[ "$try" == 1 ]] && echo "  target not accepting fresh connections ($fails/50 failed) — waiting for TIME_WAIT drain" >&2
      sleep 5
    done
    echo "warning: target still refusing fresh connections after 100s — the next row may measure the machine, not the engine" >&2
  }

  boundary_ladder() {
    local label="$1" kind="$2" builder="$3"
    local rung crossed boundary_vus boundary_s boundary_rps rc parse_file
    local achieved_vus=0 achieved_rps=0 achieved_p95_ms=0 cpu_total
    for rung in $BOUNDARY_LADDER; do
      echo "  $label @ $rung VUs" >&2
      boundary_settle
      run_timed "$b_out" "$("$builder" "$rung")"
      rc=$T_RC
      parse_file="$b_out"
      [[ "$kind" == locust ]] && parse_file="$WORKDIR/b-loc-${rung}_stats_history.csv"
      eval "$($METRICS boundary "$kind" "$parse_file" "$rung" "$b_dur_s" "$BOUNDARY_ERR_PCT")"
      eval "$($METRICS toprung "$kind" "$parse_file")"
      cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
      # Render-only cells: 0 means "engine reports no such metric" (JMeter's
      # console has no live thread count and no percentiles) — the JSON rows
      # keep the numeric zeros.
      b_vus="$achieved_vus"; [[ "$b_vus" == 0 || "$b_vus" == 0.0 ]] && b_vus="—"
      b_p95="$achieved_p95_ms"; [[ "$b_p95" == 0 || "$b_p95" == 0.0 ]] && b_p95="—"
      if [[ "$crossed" == 1 ]]; then
        $METRICS append "$RESULTS_D/boundary.json" "$label" \
          crossed=1 boundary_vus="$boundary_vus" boundary_s="$boundary_s" \
          boundary_rps="$boundary_rps" rung="$rung" \
          achieved_vus="$achieved_vus" achieved_rps="$achieved_rps" \
          achieved_p95_ms="$achieved_p95_ms" \
          rss_mib="$T_RSS_MIB" user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}"
        echo "| $label | ${boundary_vus} VUs @ ${boundary_s}s | $b_vus | $achieved_rps | $b_p95 | $T_RSS | $cpu_total |" >>"$OUTPUT"
        return
      fi
      if [[ "$rc" != 0 ]]; then
        # Died without a detected crossing: OOM/crash at this rung counts as
        # the boundary (the engine could not finish the ramp).
        $METRICS append "$RESULTS_D/boundary.json" "$label" \
          crossed=1 boundary_vus="$rung" boundary_s=0 boundary_rps=0 \
          rung="$rung" note="process died (exit $rc)" \
          achieved_vus="$achieved_vus" achieved_rps="$achieved_rps" \
          achieved_p95_ms="$achieved_p95_ms" \
          rss_mib="$T_RSS_MIB" user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}"
        echo "| $label | ≈${rung} VUs (process died, exit $rc) | $b_vus | $achieved_rps | $b_p95 | $T_RSS | $cpu_total |" >>"$OUTPUT"
        return
      fi
    done
    $METRICS append "$RESULTS_D/boundary.json" "$label" \
      crossed=0 boundary_vus=0 boundary_s=0 boundary_rps=0 rung="$b_last_rung" \
      achieved_vus="$achieved_vus" achieved_rps="$achieved_rps" \
      achieved_p95_ms="$achieved_p95_ms" \
      rss_mib="$T_RSS_MIB" user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}"
    echo "| $label | >${b_last_rung} VUs (never crossed) | $b_vus | $achieved_rps | $b_p95 | $T_RSS | $cpu_total |" >>"$OUTPUT"
  }

  [[ "$HAS_K6" == 1 ]] && boundary_ladder "k6 (native)" k6 b_cmd_k6_native
  [[ "$HAS_K6" == 1 ]] && boundary_ladder "perfscale (k6)" k6 b_cmd_k6_wrapped
  [[ "$HAS_LOCUST" == 1 ]] && boundary_ladder "locust (native)" locust b_cmd_locust
  [[ "$HAS_JMETER" == 1 ]] && boundary_ladder "jmeter (native)" jmeter b_cmd_jmeter

  # The native run is NOT --quiet: the boundary is read from its periodic
  # [stats] stream, which quiet mode suppresses. Its boundary therefore
  # includes the per-request logging cost, unlike the yaml/throughput rows.
  boundary_ladder "perfscale (yaml)" native b_cmd_native

  {
    echo
    echo "_Every engine climbs the ladder ${BOUNDARY_LADDER} (VU ramp ceilings,"
    echo "${BOUNDARY_DURATION} per rung); the boundary is the load at which the"
    echo "cumulative error rate first reaches ${BOUNDARY_ERR_PCT}%. An engine that"
    echo "crosses stops climbing; the rest continue to the next rung. A process"
    echo "dying on the ramp (OOM, crash — non-zero exit without a detected"
    echo "crossing) counts as the boundary at that rung. Detection is"
    echo "engine-specific: k6 aborts itself via a threshold (\`vus\` at abort is"
    echo "the boundary), locust is read from \`--csv-full-history\`, jmeter from"
    echo "accumulated \`summary +\` deltas (heap: \`${BOUNDARY_JMETER_HEAP}\`), the"
    echo "native engine from its periodic \`[stats]\` lines. Wrapped locust/jmeter"
    echo "rows are omitted: the wrapper is a pass-through, the boundary is an"
    echo "engine property. The \`perfscale (yaml)\` row runs without \`--quiet\`"
    echo "(quiet suppresses \`[stats]\`), so it includes the per-request logging"
    echo "cost. The achieved columns describe the last rung the engine ran"
    echo "(the top one, or the one it crossed/died on): \`Achieved VUs\` is the"
    echo "load actually spawned (k6 progress lines, locust User Count, the"
    echo "native summary's \`vus\` peak — JMeter's console reports no thread"
    echo "count, so its cell is \`—\`); \`Achieved RPS\` is the whole-run"
    echo "average for k6/JMeter/native and the end-of-ramp rate for locust;"
    echo "p95 is \`—\` for JMeter (no percentiles in the console summary)."
    echo "Peak RSS / CPU come from \`/usr/bin/time\` on the same run —"
    echo "\`never crossed\` does not mean"
    echo "free, and these columns say what the top rung actually cost. Between"
    echo "runs the suite probes the target with 50 fresh"
    echo "connections and waits out any loopback TIME_WAIT drain left by the"
    echo "previous engine — a boundary must be the engine's, not the machine's"
    echo "exhausted ephemeral ports (the workflow also widens"
    echo "\`ip_local_port_range\` and enables \`tcp_tw_reuse\`)._"
  } >>"$OUTPUT"
fi

# --- tls ----------------------------------------------------------------------

if has_suite tls && [[ "$HAS_TLS" == 1 ]]; then
  echo "suite: tls" >&2
  section "TLS (HTTPS via \`serve --tls\`, ${VUS} VUs, ${TLS_DURATION})"
  {
    echo "| Scenario | Requests | RPS | p95 ms | Err | CPU (u+s) | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"
  if [[ "$HAS_K6" == 1 ]]; then
    measure "k6-tls" "$(cmd_k6_native "$VUS" "$TLS_DURATION" "$TLS_TARGET" 1)"
    json_row tls.json "k6"
    cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
    echo "| k6 (native) | $requests | $rps | $p95_ms | $err_pct% | $cpu_total | $T_RSS |" >>"$OUTPUT"
  fi
  if [[ "$HAS_LOCUST" == 1 ]]; then
    measure "locust-tls" \
      "$(cmd_locust_native "$VUS" "$TLS_DURATION" "$TLS_TARGET" 1 "$WORKDIR/loc-tls")" \
      locust-csv "$WORKDIR/loc-tls_stats.csv"
    json_row tls.json "locust"
    cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
    echo "| locust (native) | $requests | $rps | $p95_ms | $err_pct% | $cpu_total | $T_RSS |" >>"$OUTPUT"
  fi
  if [[ "$HAS_JMETER" == 1 ]]; then
    measure "jmeter-tls" \
      "$(cmd_jmeter_native "$VUS" "$TLS_DURATION" "$WORKDIR/tls.jtl" "$TLS_PORT" https)" \
      jmeter-jtl "$WORKDIR/tls.jtl"
    json_row tls.json "jmeter"
    cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
    echo "| jmeter (native) | $requests | $rps | $p95_ms | $err_pct% | $cpu_total | $T_RSS |" >>"$OUTPUT"
  fi
  measure "yaml-tls" "$(cmd_yaml "$VUS" "$TLS_DURATION" "$WORKDIR/yaml-tls.yaml")"
  json_row tls.json "yaml"
  cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
  echo "| perfscale (yaml) | $requests | $rps | $p95_ms | $err_pct% | $cpu_total | $T_RSS |" >>"$OUTPUT"
  {
    echo
    echo "_Self-signed certificate; all clients skip verification (k6"
    echo "\`insecureSkipTLSVerify\`, locust \`verify=False\`, JMeter's default trust-all"
    echo "SSL manager, native \`insecure: true\`)."
    echo "Compare against the plain-HTTP throughput table for the TLS tax._"
  } >>"$OUTPUT"
fi

# --- library ---------------------------------------------------------------

if has_suite library && [[ "$HAS_LIB" == 1 ]]; then
  echo "suite: library" >&2

  # Cache dirs: lib-cold stays empty (run never burns — only install does),
  # so every cold run pays full component compilation; lib-warm is burned by
  # `perfscale install` once and hit by every burned run.
  mkdir -p "$WORKDIR/lib-cold" "$WORKDIR/lib-warm"
  lib_cfg_cold="$WORKDIR/lib-cold"
  lib_cfg_warm="$WORKDIR/lib-warm"
  echo "  perfscale install (burn)" >&2
  if ! PERFSCALE_CACHE_DIR="$lib_cfg_warm" "$BIN" install \
    "$(lib_cfg "$VUS" "$LIB_DURATION" "$WORKDIR/lib-hello.yaml")" \
    >"$WORKDIR/lib-install.log" 2>&1; then
    echo "perfscale install failed (the burned rows need the burn cache):" >&2
    cat "$WORKDIR/lib-install.log" >&2
    exit 1
  fi

  lib_run() { # $1 test file, $2 config file, $3 cache env assignment
    echo "${3:+$3 }$BIN run -f $1 -c $2${LOUD:+ $LOUD}"
  }
  lib_base_cmd() { # $1 duration
    lib_run "$WORKDIR/yaml-get.yaml" "$(cfg "$VUS" "$1")" ""
  }
  lib_cold_cmd() {
    lib_run "$WORKDIR/yaml-lib.yaml" \
      "$(lib_cfg "$VUS" "$1" "$WORKDIR/lib-hello.yaml")" \
      "PERFSCALE_CACHE_DIR=$lib_cfg_cold"
  }
  lib_burned_cmd() {
    lib_run "$WORKDIR/yaml-lib.yaml" \
      "$(lib_cfg "$VUS" "$1" "$WORKDIR/lib-hello.yaml")" \
      "PERFSCALE_CACHE_DIR=$lib_cfg_warm"
  }
  lib_builtin_cmd() {
    lib_run "$WORKDIR/yaml-lib-builtin.yaml" \
      "$(lib_cfg "$VUS" "$1" "$WORKDIR/lib-builtin.yaml")" ""
  }

  # Per-run cost: hyperfine at a 1s duration, where compiling the component
  # once per run (cold) vs deserializing the burn artifact (burned) is a
  # visible fraction of wall time. Raw hyperfine JSON, same as `overhead`.
  if [[ "$HAS_HYPERFINE" == 1 ]]; then
    echo "  hyperfine (${LIB_STARTUP_DURATION} runs)" >&2
    hyperfine --warmup "$WARMUP" --runs "$LIB_RUNS" \
      --export-markdown "$WORKDIR/library-startup.md" \
      --export-json "$RESULTS_D/library-startup.json" \
      --command-name "yaml (no library)" "$(lib_base_cmd "$LIB_STARTUP_DURATION")" \
      --command-name "yaml+lib (cold cache)" "$(lib_cold_cmd "$LIB_STARTUP_DURATION")" \
      --command-name "yaml+lib (burned)" "$(lib_burned_cmd "$LIB_STARTUP_DURATION")" \
      --command-name "yaml+builtin (@std/random)" "$(lib_builtin_cmd "$LIB_STARTUP_DURATION")"
    section "WASM library: per-run cost (hyperfine, ${LIB_STARTUP_DURATION})"
    cat "$WORKDIR/library-startup.md" >>"$OUTPUT"
  else
    echo "skipping library hyperfine rows: hyperfine not on PATH" >&2
  fi

  # Per-call cost: one instrumented run per variant at the standard shape.
  section "WASM library: per-call cost (${VUS} VUs, ${LIB_DURATION})"
  {
    echo "| Scenario | Requests | RPS | p95 ms | Err | CPU per req | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"
  for variant in base cold burned builtin; do
    echo "  $variant" >&2
    measure "lib-$variant" "$(lib_${variant}_cmd "$LIB_DURATION")"
    json_row library.json "$variant"
    echo "| $variant | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  done
  {
    echo
    echo "_Every row is the same GET /health shape; the only difference is one"
    echo "generated header value per request. \`base\` has no library at all,"
    echo "\`cold\` compiles the WASM component on every run (empty cache),"
    echo "\`burned\` deserializes the \`.cwasm\` artifact \`perfscale install\`"
    echo "wrote, \`builtin\` uses the native \`@std/random@v1\`. The hyperfine"
    echo "table above prices per-run compile/deserialize; this table prices the"
    echo "per-call WASM cost (JSON marshaling, per-VU instance) — burn removes"
    echo "per-run compilation, not per-call cost._"
  } >>"$OUTPUT"
fi

# --- reporter ---------------------------------------------------------------

if has_suite reporter && [[ "$HAS_REPORTERS" == 1 ]]; then
  echo "suite: reporter" >&2
  reporter_cache="$WORKDIR/reporter-cache"
  mkdir -p "$reporter_cache"
  for variant in final summary lifecycle; do
    if ! PERFSCALE_CACHE_DIR="$reporter_cache" "$BIN" install \
      "$WORKDIR/reporter-$variant.yaml" >"$WORKDIR/reporter-install-$variant.log" 2>&1; then
      echo "reporter fixture prewarm failed ($variant):" >&2
      cat "$WORKDIR/reporter-install-$variant.log" >&2
      exit 1
    fi
  done

  reporter_base_cmd() {
    echo "env PERFSCALE_CACHE_DIR=$reporter_cache $BIN run -f $WORKDIR/yaml-reporter-log.yaml -c $(cfg "$VUS" "$REPORTER_DURATION") --quiet"
  }
  reporter_final_cmd() {
    echo "env PERFSCALE_CACHE_DIR=$reporter_cache $BIN run -f $WORKDIR/yaml-reporter-log.yaml -c $WORKDIR/reporter-final.yaml --quiet"
  }
  reporter_summary_cmd() {
    echo "env PERFSCALE_CACHE_DIR=$reporter_cache $BIN run -f $WORKDIR/yaml-reporter-log.yaml -c $WORKDIR/reporter-summary.yaml --quiet"
  }
  reporter_lifecycle_cmd() {
    echo "env PERFSCALE_CACHE_DIR=$reporter_cache $BIN run -f $WORKDIR/yaml-reporter-log.yaml -c $WORKDIR/reporter-lifecycle.yaml --quiet"
  }

  section "YAML reporter overhead (${VUS} VUs, ${REPORTER_DURATION})"
  {
    echo "| Scenario | Iterations | Iterations/s | Δ vs no reporter | CPU per iteration | Dropped events | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  reporter_base_rps=0
  for variant in base final summary lifecycle; do
    echo "  $variant" >&2
    measure "reporter-$variant" "$(reporter_${variant}_cmd)" reporter-text
    [[ "$variant" == base ]] && reporter_base_rps="$rps"
    cpu_us=$(cpu_per_req "$requests")
    dropped=$(sed -n 's/.*dropped \([0-9][0-9]*\) events under backpressure.*/\1/p' "$WORKDIR/time.$$" | tail -1)
    dropped="${dropped:-0}"
    delta=$(awk "BEGIN{ if ($reporter_base_rps > 0) printf \"%+.1f%%\", ($rps / $reporter_base_rps - 1) * 100; else printf \"—\" }")
    $METRICS append "$RESULTS_D/reporter.json" "$variant" \
      requests="$requests" rps="$rps" cpu_us_per_iteration="$cpu_us" dropped="$dropped" \
      user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
    echo "| $variant | $requests | $rps | $delta | $cpu_us µs | $dropped | $T_RSS |" >>"$OUTPUT"
  done
  {
    echo
    echo "_All rows execute the same request-less \`std/log@v1\` step with warm"
    echo "WASM burn caches. \`base\` has no reporter; \`final\` adds a 0.1"
    echo "summary reporter; \`summary\` uses the same 0.2 component with tracing"
    echo "disabled and must pay no lifecycle cost; \`lifecycle\` opts into tracing"
    echo "and queues three callbacks per iteration (\`onIteration\`, \`onStep\`, \`onStdout\`)."
    echo "The no-op guest excludes reporter business logic and artifact writes"
    echo "from the measurement; dropped events expose queue backpressure._"
  } >>"$OUTPUT"
fi

# --- grpc -------------------------------------------------------------------

if has_suite grpc && [[ "$HAS_GRPC" == 1 ]]; then
  echo "suite: grpc" >&2
  section "gRPC echo (${VUS} VUs, ${GRPC_DURATION})"
  {
    echo "| Scenario | Messages | Msgs/s | p95 ms | Err | CPU per msg | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"
  echo "  perfscale (yaml)" >&2
  measure "grpc-unary" "$(cmd_yaml "$VUS" "$GRPC_DURATION" "$WORKDIR/yaml-grpc.yaml")" grpc-text
  json_row grpc.json "perfscale (yaml)"
  echo "| perfscale (cold unary) | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  echo "  perfscale (channel unary)" >&2
  measure "grpc-channel-unary" "$(cmd_yaml "$VUS" "$GRPC_DURATION" "$WORKDIR/yaml-grpc-warm.yaml")" grpc-text
  json_row grpc.json "perfscale (channel unary)"
  echo "| perfscale (channel unary x${GRPC_WARM_CALLS}) | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  echo "  perfscale (bidi)" >&2
  measure "grpc-bidi" "$(cmd_yaml "$VUS" "$GRPC_DURATION" "$WORKDIR/yaml-grpc-bidi.yaml")" grpc-stream-text
  json_row grpc.json "perfscale (bidi)"
  echo "| perfscale (bidi x${GRPC_STREAM_MESSAGES}) | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  if [[ "$HAS_K6" == 1 ]]; then
    echo "  k6 (channel unary)" >&2
    measure "grpc-k6" "env BENCH_VUS=$VUS BENCH_DURATION=$GRPC_DURATION BENCH_CALLS=$GRPC_WARM_CALLS BENCH_GRPC_ADDR=$GRPC_ADDR BENCH_PROTO_DIR=$ROOT/crates/perfscale-core/proto k6 run --quiet $WORKDIR/script-grpc.js" grpc-text
    json_row grpc.json "k6 (channel unary)"
    awk "BEGIN { exit !($err_pct > 0) }" && strict_fail "k6 gRPC client reported $err_pct% errors"
    echo "| k6 (channel unary x${GRPC_WARM_CALLS}) | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  fi
  if [[ "$SYT_ON" == 1 ]]; then
    tw_settle "${GRPC_ADDR##*:}" grpc
    echo "  $SYT_LABEL" >&2
    syt_measure grpc "$GRPC_DURATION"
    json_row grpc.json "$SYT_LABEL"
    echo "| $SYT_LABEL | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  fi
  {
    echo
    echo "_Cold unary uses one-shot \`std/grpc@v1\` (connect → call → close)."
    echo "Channel unary opens one channel per iteration and makes"
    echo "${GRPC_WARM_CALLS} calls over it; bidi sends and receives"
    echo "${GRPC_STREAM_MESSAGES} messages on one stream. All rows use the"
    echo "repo's \`grpc_echo_server\` (plaintext, reflection cached per run)."
    echo "Stream latency is send→receive RTT; unary latency is request duration."
    echo "The k6 row is k6's native \`k6/net/grpc\` client in the same shape as"
    echo "channel unary (one channel per iteration, ${GRPC_WARM_CALLS} calls)._"
    if [[ "$SYT_ON" == 1 ]]; then
      echo
      echo "_SyTester's gRPC row (gen-grpc-unary plan, echo.proto uploaded as a"
      echo "proto set) keeps pooled channels (sender pool = ${SYT_MAX_VUS}), while"
      echo "\`std/grpc@v1\` connects per call._"
      echo
      echo "$SYT_NOTE"
    fi
  } >>"$OUTPUT"
fi

# --- raw TCP/UDP --------------------------------------------------------------

if has_suite raw && [[ "$HAS_RAW" == 1 ]]; then
  echo "suite: raw" >&2
  section "Raw TCP/UDP echo (${VUS} VUs, ${RAW_DURATION}, ${RAW_PAYLOAD_BYTES}-byte payload)"
  {
    echo "| Protocol | Requests | Requests/s | p50 ms | p95 ms | p99 ms | Err | CPU per request | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  for proto in tcp udp; do
    echo "  $proto" >&2
    measure "raw-$proto" "$(cmd_yaml "$VUS" "$RAW_DURATION" "$WORKDIR/yaml-$proto.yaml")"
    json_row raw.json "$proto"
    echo "| $proto | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  done
  {
    echo
    echo "_Every TCP iteration opens a connection, sends one payload and validates"
    echo "its echo. Every UDP iteration binds a socket, sends one datagram and"
    echo "validates its echo. These rows intentionally price the current cold"
    echo "transport actions; no persistent raw connection API is implied._"
  } >>"$OUTPUT"
fi

# --- HTTP/1.1 vs HTTP/2 --------------------------------------------------------

if has_suite http2 && [[ "$HAS_H2" == 1 ]]; then
  echo "suite: http2" >&2
  section "HTTP/1.1 vs HTTP/2 prior knowledge (${VUS} VUs, ${RAW_DURATION})"
  {
    echo "| Protocol | Requests | Requests/s | p50 ms | p95 ms | p99 ms | Err | CPU per request | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  for version in http1 http2-prior; do
    echo "  $version" >&2
    measure "http2-$version" "$(cmd_yaml "$VUS" "$RAW_DURATION" "$WORKDIR/yaml-$version.yaml")"
    json_row http2.json "$version"
    echo "| $version | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  done
  # oha / h2load: one keep-alive connection per VU, no pipelining or extra
  # streams per connection — the closed-VU model of the perfscale rows.
  cmd_oha() { # $1 extra flags, $2 url
    echo "oha --no-tui --output-format json -z $RAW_DURATION -c $VUS $1 $2"
  }
  cmd_h2load() { # $1 extra flags, $2 url
    echo "h2load -D ${RAW_DURATION%s} -c $VUS -m 1 -t $VUS $1 $2"
  }
  h2_row() { # $1 label — after measure(): JSON + report row + strict error gate
    json_row http2.json "$1"
    awk "BEGIN { exit !($err_pct > 0) }" && strict_fail "$1 reported $err_pct% errors"
    echo "| $1 | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  }
  if [[ "$HAS_OHA" == 1 ]]; then
    measure "http2-oha-h1" "$(cmd_oha "" "http://${H2_ADDR}/health")" oha-json
    h2_row "oha (HTTP/1.1)"
    measure "http2-oha-h2c" "$(cmd_oha "--http2" "http://${H2_ADDR}/health")" oha-json
    h2_row "oha (HTTP/2 prior)"
  fi
  if [[ "$HAS_H2LOAD" == 1 ]]; then
    measure "http2-h2load-h1" "$(cmd_h2load "--h1" "http://${H2_ADDR}/health")" h2load-text
    h2_row "h2load (HTTP/1.1)"
    measure "http2-h2load-h2c" "$(cmd_h2load "" "http://${H2_ADDR}/health")" h2load-text
    h2_row "h2load (HTTP/2 prior)"
  fi
  if [[ "$HAS_TLS" == 1 ]]; then
    echo "  http2 (TLS)" >&2
    measure "http2-tls" "$(cmd_yaml "$VUS" "$RAW_DURATION" "$WORKDIR/yaml-http2-tls.yaml")"
    h2_row "http2 (TLS)"
    if [[ "$HAS_OHA" == 1 ]]; then
      measure "http2-oha-tls" "$(cmd_oha "--http2 --insecure" "$TLS_TARGET/health")" oha-json
      h2_row "oha (HTTP/2 TLS)"
    fi
    if [[ "$HAS_H2LOAD" == 1 ]]; then
      measure "http2-h2load-tls" "$(cmd_h2load "" "$TLS_TARGET/health")" h2load-text
      h2_row "h2load (HTTP/2 TLS)"
    fi
  fi
  if [[ "$HAS_K6" == 1 && "$HAS_TLS" == 1 ]]; then
    measure "http2-k6" "env BENCH_VUS=$VUS BENCH_DURATION=$RAW_DURATION BENCH_TARGET=$TLS_TARGET/health BENCH_INSECURE=1 k6 run --quiet $WORKDIR/script.js"
    json_row http2.json "k6 (HTTP/2 TLS)"
    awk "BEGIN { exit !($err_pct > 0) }" && strict_fail "k6 HTTP/2 client reported $err_pct% errors"
    echo "| k6 (HTTP/2 TLS) | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  fi
  {
    echo
    echo "_Cleartext rows (http1, http2-prior and the matching oha / h2load rows) call the"
    echo "same h2_server /health endpoint. TLS rows (http2 (TLS), oha, h2load, k6) negotiate"
    echo "HTTP/2 by ALPN against serve --tls. Every client runs one connection per VU and"
    echo "one request in flight. h2load prints no latency percentiles (shown as 0)._"
  } >>"$OUTPUT"
fi

# --- HTTP/3 over QUIC -----------------------------------------------------------

if has_suite http3 && [[ "$HAS_H3" == 1 ]]; then
  echo "suite: http3" >&2
  section "HTTP/3 over QUIC (${VUS} VUs, ${RAW_DURATION})"
  {
    echo "| Protocol | Requests | Requests/s | p50 ms | p95 ms | p99 ms | Err | CPU per request | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  echo "  http3" >&2
  measure "http3" "$(cmd_yaml "$VUS" "$RAW_DURATION" "$WORKDIR/yaml-http3.yaml")"
  json_row http3.json "http3"
  echo "| http3 | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  if [[ -x "${H3CLIENT_BIN:-target/h3client}" ]]; then
    measure "http3-quic-go" "timeout --kill-after=5 $((${RAW_DURATION%s} + 30)) ${H3CLIENT_BIN:-target/h3client} --vus $VUS --duration $RAW_DURATION https://$H3_ADDR/health"
    json_row http3.json "quic-go (HTTP/3)"
    awk "BEGIN { exit !($err_pct > 0) }" && strict_fail "quic-go HTTP/3 client reported $err_pct% errors"
    echo "| quic-go (HTTP/3) | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  fi
  if [[ -x "$OHA_H3_BIN" ]]; then
    measure "http3-oha" "$OHA_H3_BIN --no-tui --output-format json -z $RAW_DURATION -c $VUS --http-version 3 --insecure https://$H3_ADDR/health" oha-json
    json_row http3.json "oha (HTTP/3)"
    awk "BEGIN { exit !($err_pct > 0) }" && strict_fail "oha HTTP/3 client reported $err_pct% errors"
    echo "| oha (HTTP/3) | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  else
    echo "skipping oha HTTP/3 row: no $OHA_H3_BIN (cargo install oha --features http3)" >&2
  fi
  measure "http3-multiplexed" "$(cmd_yaml "$H3_MULTIPLEX_VUS" "$RAW_DURATION" "$WORKDIR/yaml-http3-shared.yaml")"
  json_row http3.json "perfscale (multiplexed, $H3_MULTIPLEX_VUS streams)"
  echo "| perfscale (multiplexed, $H3_MULTIPLEX_VUS streams) | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  if [[ -x "${H3CLIENT_BIN:-target/h3client}" ]]; then
    measure "http3-quic-go-multiplexed" "timeout --kill-after=5 $((${RAW_DURATION%s} + 30)) ${H3CLIENT_BIN:-target/h3client} --shared --vus $H3_MULTIPLEX_VUS --duration $RAW_DURATION https://$H3_ADDR/health"
    json_row http3.json "quic-go (multiplexed, $H3_MULTIPLEX_VUS streams)"
    awk "BEGIN { exit !($err_pct > 0) }" && strict_fail "quic-go multiplexed HTTP/3 client reported $err_pct% errors"
    echo "| quic-go (multiplexed, $H3_MULTIPLEX_VUS streams) | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  fi
  {
    echo
    echo "_The target is h3_server with a self-signed certificate and QUIC connection reuse."
    echo "The independent quic-go and oha (h3 crate) clients use the same closed-VU"
    echo "request/response model."
    echo "TLS verification is disabled only for this loopback fixture._"
  } >>"$OUTPUT"
fi

if has_suite http3 && [[ "$HAS_H3" == 1 ]] && command -v tc >/dev/null 2>&1 && command -v sudo >/dev/null 2>&1; then
  echo "suite: http3-netem" >&2
  if sudo tc qdisc replace dev lo root netem delay "$H3_NETEM_DELAY" loss "$H3_LOSS_RATE%" 2>/dev/null; then
    section "HTTP/2 vs HTTP/3 with ${H3_NETEM_DELAY} delay and ${H3_LOSS_RATE}% packet loss (${VUS} VUs, ${RAW_DURATION})"
    {
      echo "| Protocol | Requests | Requests/s | p50 ms | p95 ms | p99 ms | Err | CPU per request | Peak RSS |"
      echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    } >>"$OUTPUT"
    for protocol in http2-prior http3; do
      [[ "$protocol" == http2-prior && "$HAS_H2" != 1 ]] && continue
      measure "http3-netem-$protocol" "$(cmd_yaml "$VUS" "$RAW_DURATION" "$WORKDIR/yaml-$protocol.yaml")"
      json_row http3.json "netem / $protocol"
      echo "| $protocol | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
    done
    sudo tc qdisc del dev lo root 2>/dev/null || true
    {
      echo
      echo "_Linux netem shapes loopback for both client and target. This suite measures"
      echo "stream independence under loss; it is not comparable to the unshaped RPS rows._"
    } >>"$OUTPUT"
  else
    echo "skipping http3 netem: cannot configure loopback qdisc" >&2
  fi
fi

# --- TPC-A/B ------------------------------------------------------------------

if has_suite tpc; then
  echo "suite: tpc" >&2
  section "TPC-A/B bank debit on SQLite (${VUS} VUs, ${TPC_DURATION})"
  {
    echo "| Scenario | Transactions | TPS | p50 ms | p95 ms | p99 ms | Err | CPU per tx | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|"
  } >>"$OUTPUT"
  measure "tpcab-sqlite" "$BIN run -f $WORKDIR/tpc.yaml -c $WORKDIR/tpc-config.yaml --quiet" tpc-text
  json_row tpc.json "perfscale (SQLite)"
  echo "| perfscale (SQLite) | $requests | $rps | $p50_ms | $p95_ms | $p99_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  {
    echo
    echo "_The \`before\` block creates 1 branch, 10 tellers and 1000 accounts."
    echo "Every measured iteration performs one atomic bank-debit transaction"
    echo "over a VU-scoped connection to the shared database. TPS counts only"
    echo "committed transactions, not individual SQL statements._"
  } >>"$OUTPUT"
fi

# --- sourceips ------------------------------------------------------------------
#
# The ~64k-connections-per-endpoint wall: a TCP connection is the 4-tuple
# (src ip, src port, dst ip, dst port), so one source address talking to one
# endpoint can hold at most as many connections as there are ephemeral
# ports. std/http@v1 `source_ips` multiplies that budget by the number of
# addresses. The suite makes the wall cheap to hit: it narrows the
# ephemeral range to SRC_PORT_RANGE (machine-wide sysctl, restored after),
# then SRC_VUS VUs each hold one keep-alive connection (`pool: dedicated` +
# 1s think time) — once from 127.0.0.1 alone, once spread over
# SRC_IPS_COUNT loopback addresses (Linux routes all of 127/8). Needs Linux
# and passwordless sudo for the sysctl (the CI runner); skipped otherwise.

if has_suite sourceips; then
  src_ok=0
  if [[ "$(uname -s)" != Linux ]]; then
    echo "skipping sourceips suite: needs Linux (ip_local_port_range sysctl, 127/8 loopback)" >&2
  elif ! command -v ss >/dev/null 2>&1; then
    echo "skipping sourceips suite: ss not found" >&2
  elif ! SRC_ORIG_RANGE="$(sysctl -n net.ipv4.ip_local_port_range 2>/dev/null | tr -s '[:space:]' ' ' | sed 's/ $//')" \
    || ! sudo -n sysctl -qw net.ipv4.ip_local_port_range="$SRC_PORT_RANGE" 2>/dev/null; then
    SRC_ORIG_RANGE=""
    echo "skipping sourceips suite: cannot set net.ipv4.ip_local_port_range (needs passwordless sudo)" >&2
  else
    src_ok=1
  fi

  if [[ "$src_ok" == 1 ]]; then
    echo "suite: sourceips" >&2
    read -r src_first src_last <<<"$SRC_PORT_RANGE"
    src_ports=$((src_last - src_first + 1))
    src_ips=""
    for i in $(seq 1 "$SRC_IPS_COUNT"); do src_ips="$src_ips${src_ips:+, }\"127.0.0.$i\""; done
    for n in 1 "$SRC_IPS_COUNT"; do
      list="\"127.0.0.1\""
      [[ "$n" == 1 ]] || list="$src_ips"
      cat >"$WORKDIR/yaml-src-$n.yaml" <<EOF
steps:
  - name: hold connection
    use: std/http@v1
    with:
      url: "${TARGET}/health"
      pool: dedicated
      timeout: 5000
      source_ips: [${list}]
  - name: think
    use: std/sleep@v1
    with:
      ms: 1000
EOF
    done

    section "Source IPs: standing connections vs the port range (${SRC_VUS} VUs, ${SRC_DURATION})"
    {
      echo "| Source IPs | Ports per IP | Port budget | Peak established | Requests | RPS | Err | p95 ms |"
      echo "|---:|---:|---:|---:|---:|---:|---:|---:|"
    } >>"$OUTPUT"
    for n in 1 "$SRC_IPS_COUNT"; do
      echo "  $n source IP(s)" >&2
      # Sample client-side ESTABLISHED sockets to the target once a second;
      # the peak is how many standing connections the run actually held.
      peak_file="$WORKDIR/src-peak-$n"
      echo 0 >"$peak_file"
      (
        peak=0
        while :; do
          c=$(ss -Htn state established "( dport = :$PORT )" 2>/dev/null | wc -l)
          if [[ "$c" -gt "$peak" ]]; then peak=$c; echo "$peak" >"$peak_file"; fi
          sleep 1
        done
      ) &
      sampler=$!
      measure "src-$n" "$(cmd_yaml "$SRC_VUS" "$SRC_DURATION" "$WORKDIR/yaml-src-$n.yaml" --quiet)"
      kill "$sampler" 2>/dev/null; wait "$sampler" 2>/dev/null || true
      peak="$(cat "$peak_file")"
      $METRICS append "$RESULTS_D/sourceips.json" "$n source IP(s)" \
        requests="$requests" rps="$rps" p95_ms="$p95_ms" err_pct="$err_pct" \
        peak_established="$peak" source_ips="$n" port_budget="$((src_ports * n))" \
        user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
      echo "| $n | $src_ports | $((src_ports * n)) | $peak | $requests | $rps | $err_pct% | $p95_ms |" >>"$OUTPUT"
    done
    sudo -n sysctl -qw net.ipv4.ip_local_port_range="$SRC_ORIG_RANGE" 2>/dev/null || true
    SRC_ORIG_RANGE=""
    {
      echo
      echo "_The ephemeral port range is narrowed to ${SRC_PORT_RANGE} (${src_ports}"
      echo "ports) for this suite only, so the per-endpoint connection wall is cheap"
      echo "to hit; production machines have ~28-64k ports, the shape is the same."
      echo "Every VU holds one keep-alive connection (\`pool: dedicated\`, 1s think"
      echo "time). From one source IP at most ~${src_ports} connections fit, the"
      echo "remaining VUs fail to connect (EADDRNOTAVAIL — counted in Err) on every"
      echo "iteration; spreading the same VUs over ${SRC_IPS_COUNT} addresses with"
      echo "\`source_ips\` multiplies the budget. Peak established = client-side"
      echo "ESTABLISHED sockets to the target, sampled once a second (\`ss\`)._"
    } >>"$OUTPUT"
  fi
fi

# --- graphql -----------------------------------------------------------------

if has_suite graphql && [[ "$HAS_GQL" == 1 ]]; then
  echo "suite: graphql" >&2
  section "GraphQL query (${VUS} VUs, ${GQL_DURATION})"
  {
    echo "| Scenario | Requests | RPS | p95 ms | Err | CPU per req | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"
  # gql_row $1 label, $2 command — the same GraphQL POST for every engine.
  # perfscale rows run with --quiet (per-step logging is pure overhead; the
  # end-of-run summary the text parser reads is kept, and the k6 rows parse
  # the same summary shape). A run that died early, parsed nothing, or
  # returned errors would be misleading next to valid rows, so fail the suite
  # (the nonzero return stops the script via set -e).
  gql_row() {
    local label="$1" cmd="$2"
    echo "  $label" >&2
    measure "$label" "$cmd"
    if [[ "$parse_ok" != 1 || "$T_RC" != 0 ]] || \
       ! awk "BEGIN{exit !($requests > 0 && $err_pct == 0)}"; then
      echo "error: graphql row '$label' invalid (rc=$T_RC parse_ok=$parse_ok requests=$requests err=$err_pct) — failing" >&2
      return 1
    fi
    json_row graphql.json "$label"
    echo "| $label | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  }
  gql_row "perfscale (graphql)" \
    "$(cmd_yaml "$VUS" "$GQL_DURATION" "$WORKDIR/yaml-gql.yaml" --quiet)"
  gql_row "perfscale (http)" \
    "$(cmd_yaml "$VUS" "$GQL_DURATION" "$WORKDIR/yaml-gql-http.yaml" --quiet)"
  if [[ "$HAS_K6" == 1 ]]; then
    gql_row "k6 (native)" "$(cmd_gql_k6_native)"
    gql_row "perfscale (k6)" "$(cmd_gql_k6_wrapped)"
  fi
  {
    echo
    echo "_The same GraphQL POST for every engine. Stock k6 and the"
    echo "\`std/http@v1\` row have no client-side schema validation — they are"
    echo "the transport-only baseline; \`std/graphql@v1\` pays document parse +"
    echo "schema validation on top (introspection is fetched once per run,"
    echo "cached per URL). Native Perfscale rows run with \`--quiet\` to match"
    echo "the k6 rows. No k6 row without a k6 on PATH._"
  } >>"$OUTPUT"
fi

# --- db ----------------------------------------------------------------------

if has_suite db; then
  echo "suite: db" >&2
  section "SQL queries (${VUS} VUs, ${DB_DURATION} per scenario)"
  {
    echo "| Scenario | Queries | QPS | p95 ms | Err | CPU per query | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"

  # db_row $1 label, $2 command, $3 parse kind, $4 queries per unit (a warm
  # iteration runs several query steps; the summary's iteration rate is
  # scaled up to a query rate), $5 parse file (optional)
  db_row() {
    local label="$1" cmd="$2" kind="$3" mult="${4:-1}" parse_file="${5:-}"
    echo "  $label" >&2
    measure "$label" "$cmd" "$kind" "$parse_file"
    if [[ "$parse_ok" != 1 ]]; then
      echo "| $label | — | — | — | — | — | — |" >>"$OUTPUT"
      return
    fi
    if [[ "$mult" != 1 ]]; then
      requests=$((requests * mult))
      rps=$(awk "BEGIN{printf \"%.2f\", $rps*$mult}")
    fi
    json_row db.json "$label"
    echo "| $label | $requests | $rps | $p95_ms | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  }

  # perfscale rows run with --quiet: the per-step firehose is pure overhead
  # (the k6 db row runs --quiet too), while the end-of-run summary the
  # db-text parser reads is kept.

  # Before each PostgreSQL-backed row the client must have ephemeral ports
  # free: the cold rows churn ~1k conn/s and leave thousands of loopback
  # TIME_WAIT sockets behind, and on macOS (no ip_local_port_range /
  # tcp_tw_reuse tuning, ~16k ephemeral ports, ~30s TIME_WAIT) the NEXT row
  # then runs out of ports mid-run — fresh connects fail with EADDRNOTAVAIL.
  # For a scope:vu row that is fatal to the measurement: the initial per-VU
  # connect fails, nothing gets parked, and every iteration retries a fresh
  # connect — silently reverting to the cold shape at ~100% errors. A small
  # probe (N connects succeed) is too weak here: it passes while thousands
  # of TIME_WAIT sockets still occupy the range. So settle on the DIRECT
  # measure — TIME_WAIT sockets against the db port (ss on Linux, netstat on
  # macOS) — waiting for the count to drain below 1000 (a 10s row at the
  # observed ~1-1.8k conn/s then fits the ~16k range). Up to ~2 min.
  # tw_timewait/tw_settle are the shared helpers defined next to measure();
  # the pubsub suite's nats rows reuse them (the nats driver connects per
  # exchange, the same churn shape).
  db_settle() {
    tw_settle "${DB_HOSTPORT##*:}" "db target"
  }

  if [[ "$HAS_DB" == 1 ]]; then
    db_settle
    db_row "perfscale (cold)" "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db.yaml" --quiet)" db-text
    db_settle
    db_row "perfscale (cold, params)" "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-params.yaml" --quiet)" db-text
    db_settle
    db_row "perfscale (warm vu, x$DB_WARM_QUERIES)" \
      "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-warm.yaml" --quiet)" \
      db-text "$DB_WARM_QUERIES"
    db_settle
    db_row "perfscale (warm vu+prepared, x$DB_WARM_QUERIES)" \
      "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-warm-tuned.yaml" --quiet)" \
      db-text "$DB_WARM_QUERIES"
    db_settle
    db_row "perfscale (warm vu+prepared+rows, x$DB_WARM_QUERIES)" \
      "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-warm-tuned-rows.yaml" --quiet)" \
      db-text "$DB_WARM_QUERIES"
    db_settle
    db_row "perfscale (warm tx, x$DB_TX_CYCLES)" \
      "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-warm-tx.yaml" --quiet)" \
      db-text "$DB_TX_CYCLES"

    if [[ "$HAS_LOCUST_DB" == 1 ]]; then
      # Plain User (no HTTP client): --host is unused but locust requires it.
      db_settle
      db_row "locust (psycopg2, warm)" \
        "env BENCH_PG_DSN='$BENCH_PG_DSN' locust -f $WORKDIR/locustfile_db.py --headless -u $VUS -r $VUS -t $DB_DURATION --host http://127.0.0.1 --only-summary --csv $WORKDIR/loc-db" \
        locust-csv 1 "$WORKDIR/loc-db_stats.csv"
    fi

    if [[ "$HAS_K6_SQL" == 1 ]]; then
      # NOT the stock k6: a custom binary with the xk6-sql extension.
      db_settle
      db_row "k6 (xk6-sql, warm)" \
        "env BENCH_VUS=$VUS BENCH_DURATION=$DB_DURATION BENCH_PG_SQL_DSN='$K6_SQL_DSN' $K6_SQL_BIN run --quiet $WORKDIR/db-k6.js" \
        db-text
    fi

    if [[ "$HAS_JMETER_DB" == 1 ]]; then
      db_secs="${DB_DURATION%s}"
      sed -e "s/@VUS@/$VUS/" -e "s/@SECS@/$db_secs/" \
        -e "s|@DBHOST@|${DB_HOSTPORT%%:*}|" -e "s/@DBPORT@/${DB_HOSTPORT##*:}/" \
        -e "s/@DBNAME@/$DB_NAME/" -e "s/@DBUSER@/$DB_USER/" -e "s/@DBPASS@/$DB_PASS/" \
        "$WORKDIR/plan-db-template.jmx" >"$WORKDIR/plan-db.jmx"
      db_settle
      db_row "jmeter (JDBC, warm pool)" \
        "cd $WORKDIR && jmeter -n -t $WORKDIR/plan-db.jmx" jmeter-summary
    fi
  fi

  if [[ "$HAS_MYSQL" == 1 ]]; then
    db_row "perfscale (MySQL cold)" \
      "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-mysql-cold.yaml" --quiet)" db-text
    db_row "perfscale (MySQL warm vu+prepared, x$DB_WARM_QUERIES)" \
      "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-mysql-warm.yaml" --quiet)" \
      db-text "$DB_WARM_QUERIES"
  fi

  db_row "perfscale (SQLite cold)" \
    "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-sqlite-cold.yaml" --quiet)" db-text
  db_row "perfscale (SQLite warm vu, x$DB_WARM_QUERIES)" \
    "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-sqlite-warm.yaml" --quiet)" \
    db-text "$DB_WARM_QUERIES"
  db_row "perfscale (SQLite warm vu+prepared, x$DB_WARM_QUERIES)" \
    "$(cmd_yaml "$VUS" "$DB_DURATION" "$WORKDIR/yaml-db-sqlite-warm-prepared.yaml" --quiet)" \
    db-text "$DB_WARM_QUERIES"

  if [[ "$SYT_ON" == 1 ]]; then
    # SyTester's PgJDBC transport, SELECT 1 per PUT step in a STEPS
    # TPS_LOADER (its step-jdbc example shape).
    db_settle
    db_row "$SYT_LABEL" "env SYT_PORT=$SYT_PORT SYT_WARMUP=$SYT_WARMUP SYTESTER_JAVA=$SYTESTER_JAVA SYTESTER_JAR=$SYTESTER_JAR $WORKDIR/sytester_run.sh $WORKDIR/syt-db.yaml $DB_DURATION" sytester-json
  fi

  {
    echo
    echo "_PostgreSQL rows use \`BENCH_PG_DSN\`; competitor rows share that"
    echo "server. MySQL rows use \`BENCH_MYSQL_DSN\`. SQLite rows are separate"
    echo "in-process baselines for driver and row-conversion costs, not"
    echo "substitutes for the server-backed comparisons. The"
    echo "\`perfscale (...)\` rows all use \`std/db-*@v1\`: **cold** = connect +"
    echo "\`SELECT 1\` per iteration (the connection drops at iteration end —"
    echo "the serverless/short-lived shape); **cold, params** = the same with a"
    echo "\`\${rand(1,1000)}\` bind parameter; **warm vu** = one \`scope: vu\`"
    echo "connection per VU (the per-iteration \`db-connect\` reuses the parked"
    echo "connection — ~0ms, \`\"reused\": true\`), then ${DB_WARM_QUERIES}"
    echo "queries per iteration; no \`db-close\`, the connection drains when the"
    echo "VU exits — the same connect-once shape as the locust/k6 rows;"
    echo "**warm vu+prepared** = the warm vu shape with \`prepared: true\`"
    echo "(repeat queries skip the Parse round trip) and \`store_rows: false\`"
    echo "(no row materialization) — the engine's ceiling (Queries/QPS count"
    echo "queries, not iterations); **warm vu+prepared+rows** = the same with"
    echo "\`store_rows: true\`, so the delta between the two rows isolates the"
    echo "per-row JSON materialization cost;"
    echo "**warm tx** = ${DB_TX_CYCLES} × \`tx-begin + SELECT 1 + commit\` per"
    echo "iteration on the VU-scoped connection (its p95 mixes"
    echo "begin/query/commit samples). The competitor rows"
    echo "repeat the warm shape: locust connects once per user with psycopg2 and"
    echo "loops \`SELECT 1\` (needs \`pipx inject locust psycopg2-binary\`); JMeter"
    echo "uses a JDBC connection pool + \`SELECT 1\` sampler (needs the PostgreSQL"
    echo "JDBC jar in JMeter's \`lib/\`; its console summary has no percentiles, so"
    echo "its p95 cell is empty and avg/min/max are console aggregates);"
    echo "**k6 (xk6-sql)** is NOT stock k6 — a custom binary built with the"
    echo "\`xk6-sql\` extension + postgres driver (one connection per VU opened in"
    echo "the init scope, \`SELECT 1\` per iteration; metrics reported in the"
    echo "native engine's \`db_query_duration\`/\`db_errors\` shapes). Its k6 core"
    echo "version may differ from the stock k6 — see the CI environment summary."
    echo "Between PostgreSQL-backed rows the suite waits until the client's"
    echo "TIME_WAIT sockets against the db port drain below 1000 (read via \`ss\`/"
    echo "\`netstat\`): the cold rows churn ~1k conn/s, and on macOS — no"
    echo "\`ip_local_port_range\`/\`tcp_tw_reuse\` tuning, ~16k ephemeral ports,"
    echo "~30s TIME_WAIT — a row started into a drained-only-partially port range"
    echo "exhausts it mid-run (EADDRNOTAVAIL shows up as Err in the cold rows;"
    echo "that ceiling is the machine's, not the engine's). The \`scope: vu\` warm"
    echo "rows open only VUS connections total, so they are immune once started"
    echo "clean._"
  } >>"$OUTPUT"
fi

# --- sharedvars ------------------------------------------------------------------
#
# Cross-VU mutable state — the create → update → delete hand-off pattern
# (one VU produces an object id, another claims it exactly once). Every
# engine runs the same loop through its own shared-state mechanism, with no
# network I/O, so the table prices the mechanism itself:
#
#   churn  append an item → pop one → increment a counter (queue stays short)
#   drain  the queue is prefilled with SV_PREFILL items; pop → increment
#
# Besides throughput the suite checks correctness — the whole point of
# shared state. Each engine reports its final counter and queue length;
# `lost` = iterations − counter, `queue Δ` = left − expected left. Up to VUS
# of either is in-flight iterations cut by the deadline (an iteration that
# appended but was stopped before its pop/increment), anything beyond is a
# race. Mechanisms:
#   perfscale   shared_variables (memory driver): append / pop / increment,
#               each one atomic lock acquisition
#   k6          xk6-kv extension (custom binary, memory backend). Its API has
#               no atomic pop or increment, so the claim is list(limit:1) +
#               delete and the counter get + set — the read-modify-write a k6
#               user must write
#   locust      a module-level deque + int: every user is a greenlet in one
#               process, and each op completes without yielding
#   jmeter      global `props` holding a ConcurrentLinkedQueue + AtomicLong
#               from JSR223 (Groovy) samplers

if has_suite sharedvars; then
  echo "suite: sharedvars" >&2
  section "Shared variables (${VUS} VUs, ${SV_DURATION} per row; drain prefill ${SV_PREFILL})"
  {
    echo "| Scenario | Engine | Iterations | Iter/s | Counter | Lost | Queue Δ | CPU per iter | Peak RSS |"
    echo "|---|---|---:|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"

  sv_secs="${SV_DURATION%s}"

  # perfscale: steps + per-scenario config; the result line is written by an
  # `after:` file-write (it must survive --quiet, which drops plain logs).
  cat >"$WORKDIR/sv-churn.test.yaml" <<'EOF'
steps:
  - name: enqueue
    use: std/set_shared_variable@v1
    with: { name: sv_queue, op: append, value: { id: "${{ __vu__ }}-${{ __iter__ }}" } }
  - name: claim
    use: std/get_shared_variable@v1
    with: { name: sv_queue, op: pop }
  - name: count
    use: std/set_shared_variable@v1
    with: { name: sv_hits, op: increment, value: 1 }
EOF
  cat >"$WORKDIR/sv-drain.test.yaml" <<'EOF'
steps:
  - name: claim
    use: std/get_shared_variable@v1
    with: { name: sv_queue, op: pop }
  - name: count
    use: std/set_shared_variable@v1
    with: { name: sv_hits, op: increment, value: 1 }
EOF
  sv_config() { # $1 scenario, $2 prefill → prints the config path
    local path="$WORKDIR/sv-$1.config.yaml"
    {
      printf 'vus: %s\nduration: %s\nallow_file_actions: true\nshared_variables:\n' "$VUS" "$SV_DURATION"
      python3 -c "import json,sys; n=int(sys.argv[1]); print('  sv_queue: ' + json.dumps([{'id': f'pre-{i}'} for i in range(n)]))" "$2"
      printf '  sv_hits: 0\n'
      cat <<EOF
after:
  - name: final hits
    use: std/get_shared_variable@v1
    with: { name: sv_hits }
    outputs: h
  - name: final queue
    use: std/get_shared_variable@v1
    with: { name: sv_queue }
    outputs: q
  - name: result
    use: std/file-write@v1
    with:
      path: $WORKDIR/sv-result-$1.txt
      content: "SV_RESULT counter=\${{ h.value }} queue=\${{ q.value }}"
EOF
    } >"$path"
    echo "$path"
  }

  cat >"$WORKDIR/sv_k6.js" <<'EOF'
import { openKv } from "k6/x/kv";
import exec from "k6/execution";

const kv = openKv({ backend: "memory" });
const MODE = __ENV.SV_MODE || "churn";
const PREFILL = Number(__ENV.SV_PREFILL || 0);

export const options = {
  vus: Number(__ENV.BENCH_VUS || 1),
  duration: __ENV.BENCH_DURATION || "10s",
  summaryTrendStats: ["avg", "min", "med", "max", "p(50)", "p(90)", "p(95)", "p(99)"],
};

export async function setup() {
  await kv.clear();
  await kv.set("sv_hits", 0);
  for (let i = 0; i < PREFILL; i++) {
    await kv.set(`q:pre-${String(i).padStart(9, "0")}`, { id: i });
  }
}

export default async function () {
  if (MODE !== "drain") {
    const id = `${exec.vu.idInTest}-${exec.vu.iterationInScenario}`;
    await kv.set(`q:${id}`, { id });
  }
  const head = await kv.list({ prefix: "q:", limit: 1 });
  if (head.length > 0) {
    await kv.delete(head[0].key);
  }
  const hits = await kv.get("sv_hits");
  await kv.set("sv_hits", hits + 1);
}

export async function teardown() {
  const hits = await kv.get("sv_hits");
  const left = (await kv.list({ prefix: "q:" })).length;
  console.log(`SV_RESULT counter=${hits} queue_len=${left}`);
}
EOF

  cat >"$WORKDIR/sv_locust.py" <<'EOF'
import collections
import itertools
import os

from locust import User, constant, events, task

QUEUE = collections.deque()
HITS = [0]
ITERS = [0]
SEQ = itertools.count()


@events.init.add_listener
def _prefill(environment, **_kw):
    for i in range(int(os.environ.get("SV_PREFILL", "0"))):
        QUEUE.append({"id": f"pre-{i}"})


@events.quitting.add_listener
def _report(environment, **_kw):
    print(f"SV_RESULT iters={ITERS[0]} counter={HITS[0]} queue_len={len(QUEUE)}", flush=True)


class SharedStateUser(User):
    wait_time = constant(0)

    @task
    def loop(self):
        if os.environ.get("SV_MODE") != "drain":
            QUEUE.append({"id": next(SEQ)})
        try:
            QUEUE.popleft()
        except IndexError:
            pass
        HITS[0] += 1
        ITERS[0] += 1
EOF

  # JMeter: a setUp group seeds the queue, the main group loops, a tearDown
  # group prints the result line (println → stdout in non-GUI mode).
  sv_jmeter_plan() { # $1 scenario, $2 prefill → prints the plan path
    local path="$WORKDIR/sv-$1.jmx" enqueue="true"
    [[ "$1" == drain ]] && enqueue="false"
    cat >"$path" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<jmeterTestPlan version="1.2" properties="5.0" jmeter="5.6.3">
  <hashTree>
    <TestPlan guiclass="TestPlanGui" testclass="TestPlan" testname="sharedvars" enabled="true">
      <boolProp name="TestPlan.tearDown_on_shutdown">true</boolProp>
      <elementProp name="TestPlan.user_defined_variables" elementType="Arguments" guiclass="ArgumentsPanel" testclass="Arguments" enabled="true">
        <collectionProp name="Arguments.arguments"/>
      </elementProp>
    </TestPlan>
    <hashTree>
      <SetupThreadGroup guiclass="SetupThreadGroupGui" testclass="SetupThreadGroup" testname="seed" enabled="true">
        <stringProp name="ThreadGroup.num_threads">1</stringProp>
        <stringProp name="ThreadGroup.ramp_time">0</stringProp>
        <elementProp name="ThreadGroup.main_controller" elementType="LoopController" guiclass="LoopControlPanel" testclass="LoopController" enabled="true">
          <boolProp name="LoopController.continue_forever">false</boolProp>
          <stringProp name="LoopController.loops">1</stringProp>
        </elementProp>
      </SetupThreadGroup>
      <hashTree>
        <JSR223Sampler guiclass="TestBeanGUI" testclass="JSR223Sampler" testname="seed" enabled="true">
          <stringProp name="scriptLanguage">groovy</stringProp>
          <stringProp name="cacheKey">true</stringProp>
          <stringProp name="script">def q = new java.util.concurrent.ConcurrentLinkedQueue()
for (int i = 0; i &lt; $2; i++) { q.add([id: "pre-" + i]) }
props.put("sv_queue", q)
props.put("sv_hits", new java.util.concurrent.atomic.AtomicLong())
SampleResult.setIgnore()</stringProp>
        </JSR223Sampler>
        <hashTree/>
      </hashTree>
      <ThreadGroup guiclass="ThreadGroupGui" testclass="ThreadGroup" testname="loop" enabled="true">
        <stringProp name="ThreadGroup.num_threads">$VUS</stringProp>
        <stringProp name="ThreadGroup.ramp_time">0</stringProp>
        <boolProp name="ThreadGroup.scheduler">true</boolProp>
        <stringProp name="ThreadGroup.duration">$sv_secs</stringProp>
        <elementProp name="ThreadGroup.main_controller" elementType="LoopController" guiclass="LoopControlPanel" testclass="LoopController" enabled="true">
          <boolProp name="LoopController.continue_forever">true</boolProp>
          <stringProp name="LoopController.loops">-1</stringProp>
        </elementProp>
      </ThreadGroup>
      <hashTree>
        <JSR223Sampler guiclass="TestBeanGUI" testclass="JSR223Sampler" testname="sv" enabled="true">
          <stringProp name="scriptLanguage">groovy</stringProp>
          <stringProp name="cacheKey">true</stringProp>
          <stringProp name="script">def q = props.get("sv_queue")
if ($enqueue) { q.add([id: ctx.getThreadNum() + "-" + vars.getIteration()]) }
q.poll()
props.get("sv_hits").incrementAndGet()</stringProp>
        </JSR223Sampler>
        <hashTree/>
      </hashTree>
      <PostThreadGroup guiclass="PostThreadGroupGui" testclass="PostThreadGroup" testname="report" enabled="true">
        <stringProp name="ThreadGroup.num_threads">1</stringProp>
        <stringProp name="ThreadGroup.ramp_time">0</stringProp>
        <elementProp name="ThreadGroup.main_controller" elementType="LoopController" guiclass="LoopControlPanel" testclass="LoopController" enabled="true">
          <boolProp name="LoopController.continue_forever">false</boolProp>
          <stringProp name="LoopController.loops">1</stringProp>
        </elementProp>
      </PostThreadGroup>
      <hashTree>
        <JSR223Sampler guiclass="TestBeanGUI" testclass="JSR223Sampler" testname="report" enabled="true">
          <stringProp name="scriptLanguage">groovy</stringProp>
          <stringProp name="script">println("SV_RESULT counter=" + props.get("sv_hits").get() + " queue_len=" + props.get("sv_queue").size())
SampleResult.setIgnore()</stringProp>
        </JSR223Sampler>
        <hashTree/>
      </hashTree>
    </hashTree>
  </hashTree>
</jmeterTestPlan>
EOF
    echo "$path"
  }

  # sv_row $1 scenario, $2 engine label, $3 command, $4 prefill, $5 extra
  # result file appended to the output before parsing (perfscale).
  sv_row() {
    local sc="$1" label="$2" cmd="$3" prefill="$4" extra="${5:-}"
    echo "  $sc / $label" >&2
    sv_counter=0 sv_queue_len=0
    # Hard per-row budget: a wedged engine (e.g. a JMeter plan that never
    # exits) must cost one "—" row and a strict failure, not the whole job.
    local guard=""
    command -v timeout >/dev/null 2>&1 && guard="timeout --kill-after=10 $((sv_secs + 180)) "
    measure "sv-$sc-$label" "$guard bash -c $(printf '%q' "$cmd")${extra:+; cat $extra}" sharedvars-text
    if [[ "$parse_ok" != 1 ]]; then
      echo "| $sc | $label | — | — | — | — | — | — | — |" >>"$OUTPUT"
      return
    fi
    # locust has no iteration-rate metric for a request-less task.
    [[ "$rps" == 0 || "$rps" == 0.00 ]] && rps=$(awk "BEGIN{printf \"%.2f\", $requests/$sv_secs}")
    local expected_left=$(( prefill > requests ? prefill - requests : 0 ))
    [[ "$sc" == churn ]] && expected_left=0
    local lost=$(( requests - sv_counter ))
    local qdelta=$(( sv_queue_len - expected_left ))
    if [[ "$label" == perfscale* ]] && { [[ ${lost#-} -gt $VUS ]] || [[ ${qdelta#-} -gt $VUS ]]; }; then
      strict_fail "sharedvars $sc/$label: lost=$lost queue Δ=$qdelta beyond the ${VUS} in-flight tolerance"
    fi
    $METRICS append "$RESULTS_D/sharedvars.json" "$sc / $label" \
      requests="$requests" rps="$rps" counter="$sv_counter" lost="$lost" \
      queue_delta="$qdelta" user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
    echo "| $sc | $label | $requests | $rps | $sv_counter | $lost | $qdelta | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  }

  for sc in churn drain; do
    prefill=0
    [[ "$sc" == drain ]] && prefill="$SV_PREFILL"
    cfg_path="$(sv_config "$sc" "$prefill")"
    rm -f "$WORKDIR/sv-result-$sc.txt"
    sv_row "$sc" "perfscale" \
      "$BIN run -f $WORKDIR/sv-$sc.test.yaml -c $cfg_path --quiet" \
      "$prefill" "$WORKDIR/sv-result-$sc.txt"
    if [[ "$HAS_K6_KV" == 1 ]]; then
      sv_row "$sc" "k6 (xk6-kv)" \
        "env SV_MODE=$sc SV_PREFILL=$prefill BENCH_VUS=$VUS BENCH_DURATION=$SV_DURATION $K6_KV_BIN run --quiet $WORKDIR/sv_k6.js 2>&1" \
        "$prefill"
    fi
    if [[ "$HAS_LOCUST" == 1 ]]; then
      sv_row "$sc" "locust" \
        "env SV_MODE=$sc SV_PREFILL=$prefill locust -f $WORKDIR/sv_locust.py --headless -u $VUS -r $VUS -t $SV_DURATION --only-summary 2>&1" \
        "$prefill"
    fi
    if [[ "$HAS_JMETER" == 1 ]]; then
      sv_row "$sc" "jmeter" \
        "cd $WORKDIR && jmeter -n -t $(sv_jmeter_plan "$sc" "$prefill")" \
        "$prefill"
    fi
  done

  {
    echo
    echo "_Same loop on every engine, no network I/O — the table prices each"
    echo "engine's cross-VU shared-state mechanism. **Lost** = iterations −"
    echo "final counter, **Queue Δ** = items left − expected (0 for churn,"
    echo "prefill − iterations for drain). Up to ${VUS} of either is an"
    echo "in-flight iteration cut by the deadline; more is a race. perfscale:"
    echo "\`shared_variables\` (memory driver, one atomic lock acquisition per"
    echo "op). **k6 (xk6-kv)** is NOT stock k6 — a custom binary with the xk6-kv"
    echo "extension (memory backend); its API has no atomic pop or increment,"
    echo "so the claim is \`list(limit:1)\` + \`delete\` and the counter \`get\` +"
    echo "\`set\` — the read-modify-write a k6 user has to write, and the races"
    echo "show up as Lost / Queue Δ. locust: a module-level deque + int (one"
    echo "process, cooperative greenlets). JMeter: \`props\` holding a"
    echo "\`ConcurrentLinkedQueue\` + \`AtomicLong\` from JSR223 Groovy samplers._"
  } >>"$OUTPUT"
fi

# --- pubsub -------------------------------------------------------------------

if has_suite pubsub; then
  echo "suite: pubsub" >&2
  section "Pub/Sub (${VUS} VUs, ${PUBSUB_DURATION} per scenario, ~${PUBSUB_PAYLOAD_BYTES}-byte payload)"
  {
    echo "| Scenario | Msgs | Msg/s | pub avg ms | pub p95 ms | e2e p95 ms | Err | CPU per msg | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"

  # pubsub_row $1 label, $2 command — one instrumented run parsed with the
  # pubsub-text kind (native summary and the xk6-nats script's k6-shaped
  # summary share the metric names). e2e cells render "—" on publish-only
  # rows.
  pubsub_row() {
    local label="$1" cmd="$2"
    echo "  $label" >&2
    iters=0 e2e_avg_ms=0 e2e_p95_ms=0 e2e_count=0
    measure "$label" "$cmd" pubsub-text
    if [[ "$parse_ok" != 1 ]]; then
      echo "| $label | — | — | — | — | — | — | — | — |" >>"$OUTPUT"
      return
    fi
    local e2e_cell="—"
    [[ "$e2e_count" -gt 0 ]] && e2e_cell="$e2e_p95_ms"
    $METRICS append "$RESULTS_D/pubsub.json" "$label" \
      requests="$requests" rps="$rps" avg_ms="$avg_ms" p50_ms="$p50_ms" \
      p90_ms="$p90_ms" p95_ms="$p95_ms" p99_ms="$p99_ms" err_pct="$err_pct" \
      iters="$iters" e2e_avg_ms="$e2e_avg_ms" e2e_p95_ms="$e2e_p95_ms" \
      e2e_count="$e2e_count" \
      user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
    echo "| $label | $requests | $rps | $avg_ms | $p95_ms | $e2e_cell | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
  }

  # perfscale rows run --quiet, like the db rows: the per-step firehose is
  # pure overhead while the end-of-run summary the parser reads is kept.

  if [[ "$HAS_NATS" == 1 ]]; then
    # The nats driver connects per exchange: like the db cold rows, each
    # broker-backed row churns loopback connections into TIME_WAIT — settle
    # the drain before the next row starts (shared tw_settle helper).
    tw_settle "${NATS_HOSTPORT##*:}" "nats target"
    pubsub_row "perfscale (nats, publish, cold)" \
      "$(cmd_yaml "$VUS" "$PUBSUB_DURATION" "$WORKDIR/yaml-pubsub-publish-nats.yaml" --quiet)"
    tw_settle "${NATS_HOSTPORT##*:}" "nats target"
    pubsub_row "perfscale (nats, pub/sub e2e, cold)" \
      "$(cmd_yaml "$VUS" "$PUBSUB_DURATION" "$WORKDIR/yaml-pubsub-e2e-nats.yaml" --quiet)"
    # scope=vu rows: one connection per VU reused across iterations — the k6
    # warm posture. They churn no sockets themselves, but the first connect of
    # each VU still needs a free ephemeral port, so the exchange rows' churn
    # must have drained first.
    tw_settle "${NATS_HOSTPORT##*:}" "nats target"
    pubsub_row "perfscale (nats, publish, warm)" \
      "$(cmd_yaml "$VUS" "$PUBSUB_DURATION" "$WORKDIR/yaml-pubsub-publish-nats-vu.yaml" --quiet)"
    # flush=none twin: publishes are fire-and-forget (enqueue measured, no
    # broker ack per iteration) — the direct twin of the k6 warm row, which
    # never awaits an ack either.
    pubsub_row "perfscale (nats, publish, warm, flush=none)" \
      "$(cmd_yaml "$VUS" "$PUBSUB_DURATION" "$WORKDIR/yaml-pubsub-publish-nats-vu-noflush.yaml" --quiet)"
    pubsub_row "perfscale (nats, pub/sub e2e, warm)" \
      "$(cmd_yaml "$VUS" "$PUBSUB_DURATION" "$WORKDIR/yaml-pubsub-e2e-nats-vu.yaml" --quiet)"
  fi

  if [[ "$HAS_K6_NATS" == 1 ]]; then
    # NOT the stock k6: a custom binary with the xk6-nats extension.
    # Publish-only rows — the extension's subscribe handler races the VU
    # runtime (see the script comment above), so there is no k6 e2e row.
    tw_settle "${NATS_HOSTPORT##*:}" "nats target"
    pubsub_row "k6 (xk6-nats, publish, warm)" \
      "env BENCH_VUS=$VUS BENCH_DURATION=$PUBSUB_DURATION BENCH_NATS_URL='$BENCH_NATS_URL' BENCH_PUBSUB_PAD='$PS_PAD' BENCH_PUBSUB_CONN=warm $K6_NATS_BIN run --quiet $WORKDIR/pubsub-k6.js"
    tw_settle "${NATS_HOSTPORT##*:}" "nats target"
    pubsub_row "k6 (xk6-nats, publish, cold)" \
      "env BENCH_VUS=$VUS BENCH_DURATION=$PUBSUB_DURATION BENCH_NATS_URL='$BENCH_NATS_URL' BENCH_PUBSUB_PAD='$PS_PAD' BENCH_PUBSUB_CONN=cold $K6_NATS_BIN run --quiet $WORKDIR/pubsub-k6.js"
  fi

  {
    echo
    echo "_Every row publishes one fixed ~${PUBSUB_PAYLOAD_BYTES}-byte message"
    echo "per iteration, and every row drives the same NATS broker — no"
    echo "in-process driver rows, so the comparison shares the dependency. The"
    echo "\`perfscale (...)\` rows use \`std/pubsub@v1\` with the async-nats"
    echo "driver against the broker at"
    echo "\`BENCH_NATS_URL\`. **cold** rows use the default \`scope: exchange\`,"
    echo "connecting per iteration (connect cost is part of the measurement"
    echo "— Msg/s there is connect+publish+flush throughput); **warm** rows"
    echo "(\`scope: vu\`) keep one connection per VU reused across iterations"
    echo "— the k6 warm posture. Flush semantics: the default \`flush: message\`"
    echo "flushes and awaits the broker ack after each iteration's publish, so"
    echo "\`pubsub_publish_ms\` measures the full round trip; **flush=none** is"
    echo "fire-and-forget (the sample measures the enqueue only) — the exact"
    echo "posture of the k6 (xk6-nats) rows, whose client never awaits an ack"
    echo "(and whose \`Date.now()\`-grained latency reads 0/1ms)."
    echo "**pub/sub e2e** rows subscribe first, publish one marked message to a"
    echo "per-VU subject, and wait for exactly that message; \`e2e p95\` is the"
    echo "broker round trip (publish → consumed), \`—\` on publish-only rows."
    echo "The **k6 (xk6-nats)** rows are NOT stock k6 — a custom binary built"
    echo "with the xk6-nats extension (the rongfengliang fork of"
    echo "ydarias/xk6-nats; see the CI environment summary for pinned versions;"
    echo "its k6 core may differ from the stock one): **warm** keeps one"
    echo "connection per VU (init scope), **cold** connects per iteration — the"
    echo "fair twin of the perfscale nats row. There is deliberately no k6"
    echo "roundtrip row: the extension invokes its subscribe handler from the"
    echo "nats.go delivery goroutine, which races the VU's JS runtime and"
    echo "intermittently panics the k6 process under load — k6 e2e is not"
    echo "measurable with this extension, so e2e latency is native-only. k6"
    echo "latencies are \`Date.now()\`-grained (1ms), so sub-millisecond publish"
    echo "samples read as 0 — compare Msg/s and the native rows for latency."
    echo "Between broker-backed rows the suite waits for the client's"
    echo "TIME_WAIT sockets against the NATS port to drain below 1000 (the db"
    echo "suite's settle helper): the cold rows churn ~1.7k conn/s, and on"
    echo "macOS (~16k ephemeral ports, ~30s TIME_WAIT, no port tuning) a 10s"
    echo "cold row exhausts the range mid-run — Err there is the machine's"
    echo "ceiling, not the engine's (the CI runner widens"
    echo "\`ip_local_port_range\` and enables \`tcp_tw_reuse\`)."
    echo "Metrics share names on both sides (\`pubsub_msgs_published\`,"
    echo "\`pubsub_publish_ms\`, \`pubsub_e2e_ms\`, \`pubsub_errors\`), parsed"
    echo "by one pubsub-text parser._"
  } >>"$OUTPUT"
fi

# --- llm ---------------------------------------------------------------------

if has_suite llm && [[ "$HAS_LLM" == 1 ]]; then
  echo "suite: llm" >&2
  section "LLM (${VUS} VUs, ${LLM_DURATION} per scenario, ${LLM_MAX_TOKENS} output tokens)"
  {
    echo "| Scenario | Requests | Req/s | TTFT p95 ms | Tokens/s avg | Tokens/s p95 | Output tokens | Err | CPU per req | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|---|"
  } >>"$OUTPUT"
  for scenario in openai-stream openai-non-stream anthropic-stream; do
    label="perfscale (llm, $scenario)"
    echo "  $label" >&2
    measure "$label" \
      "$(cmd_yaml "$VUS" "$LLM_DURATION" "$WORKDIR/llm-$scenario.yaml" --quiet)" \
      llm-text
    if [[ "$parse_ok" == 1 ]]; then
      ttft_cell="—"
      [[ "$ttft_p95_ms" != 0 ]] && ttft_cell="$ttft_p95_ms"
      $METRICS append "$RESULTS_D/llm.json" "$label" \
        requests="$requests" rps="$rps" ttft_p95_ms="$ttft_p95_ms" \
        token_avg="$token_avg" token_p95="$token_p95" output_tokens="$output_tokens" \
        err_pct="$err_pct" user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
      echo "| $label | $requests | $rps | $ttft_cell | $token_avg | $token_p95 | $output_tokens | $err_pct% | $(cpu_per_req "$requests") µs | $T_RSS |" >>"$OUTPUT"
    else
      echo "| $label | — | — | — | — | — | — | — | — | — |" >>"$OUTPUT"
    fi
  done
  {
    echo
    echo "_The target is the repository's standard-library-only"
    echo "\`examples/llm-mock.py\` (2ms TTFT, 2000 token/s pacing), not a model"
    echo "or a GPU benchmark. It implements real OpenAI/Anthropic JSON and SSE"
    echo "wire formats and token usage, so these rows regression-test the LLM"
    echo "client, stream decoding and VU scheduler without API keys or external"
    echo "network traffic. Streaming rows report TTFT; non-streaming has no TTFT"
    echo "by definition. Tokens/s is per-request output generation rate, not"
    echo "aggregate cluster throughput. Container/process CPU and RSS cover the"
    echo "load generator only._"
  } >>"$OUTPUT"
fi

# --- specjbb (opt-in; skipped silently when not selected) --------------------

# SPECjbb2015 is a separate commercial Java benchmark — not an HTTP target,
# not a load-generator competitor — so it never joins the engine tables. The
# kit is user-supplied (SPECJBB_HOME / SPECJBB_JAR); an explicitly selected
# suite with an invalid path fails the run rather than reporting fake
# success. The official `java -jar specjbb2015.jar -m <MODE>` run is never
# shortened; CPU/RSS come from /usr/bin/time on the whole run like every
# other row. Not selected → this block is skipped quietly, kit or no kit.
if has_suite specjbb; then
  echo "suite: specjbb" >&2
  SPECJBB_MODE="${SPECJBB_MODE:-COMPOSITE}"
  SPECJBB_RESULTS_DIR="${SPECJBB_RESULTS_DIR:-$PWD/specjbb-artifacts}"
  max_jops=0 critical_jops=0 mode="$SPECJBB_MODE" duration_s=0
  measure "specjbb2015 ($SPECJBB_MODE)" \
    "env SPECJBB_MODE='$SPECJBB_MODE' SPECJBB_RESULTS_DIR='$SPECJBB_RESULTS_DIR' $ROOT/scripts/bench_specjbb2015.sh" \
    specjbb-text
  [[ -n "$mode" ]] || mode="$SPECJBB_MODE"  # the trailer may be missing
  if [[ "$T_RC" != 0 ]]; then
    echo "error: specjbb suite failed (rc=$T_RC) — kit path valid? console log and SPEC report tree preserved under $SPECJBB_RESULTS_DIR" >&2
    exit 1
  fi
  if [[ "$parse_ok" != 1 ]]; then
    echo "error: specjbb run produced no max-jOPS/critical-jOPS summary — failing rather than reporting a fake result (log: $SPECJBB_RESULTS_DIR)" >&2
    exit 1
  fi
  label="specjbb2015 ($mode)"
  cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
  $METRICS append "$RESULTS_D/specjbb.json" "$label" \
    mode="$mode" max_jops="$max_jops" critical_jops="$critical_jops" \
    duration_s="$duration_s" \
    user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
  section "SPECjbb2015 (${mode} mode)"
  {
    echo "| Benchmark | Mode | max-jOPS | critical-jOPS | Duration | CPU (u+s) | Peak RSS |"
    echo "|---|---|---:|---:|---:|---:|---:|"
    echo "| $label | $mode | $max_jops | $critical_jops | ${duration_s}s | $cpu_total | $T_RSS |"
    echo
    echo "_SPECjbb2015 is a commercial Java server benchmark, not an HTTP load"
    echo "test: **jOPS are Java operations/s, NOT HTTP RPS** — never compare"
    echo "these cells against the engine tables. The official kit is supplied by"
    echo "the caller (\`SPECJBB_HOME\`/\`SPECJBB_JAR\`); the run is the unmodified"
    echo "\`java -jar specjbb2015.jar -m ${mode}\` and runs to its own"
    echo "completion. Console log and the SPEC report tree are preserved under"
    echo "\`$SPECJBB_RESULTS_DIR\`. jOPS numbers are comparable only between"
    echo "runs of the same mode (bench_compare.py enforces this)._"
  } >>"$OUTPUT"
fi

# --- renaissance (in the default suites; needs the pinned MIT jar) --------

# Renaissance (MIT distribution) is a JVM benchmark suite, not an HTTP
# target — its rows never join the engine tables. The jar is pinned and
# checksum-verified by CI (target/renaissance/); locally supply it via
# RENAISSANCE_JAR. One harness invocation per benchmark, each bounded to
# RENAISSANCE_RUN_SECONDS measured seconds (the harness's --run-seconds);
# CPU/RSS come from /usr/bin/time on the whole JVM run like every other row.
# A Java failure or a missing/empty results JSON fails the run — never a
# fake success.
if has_suite renaissance; then
  echo "suite: renaissance" >&2
  RENAISSANCE_RUN_SECONDS="${RENAISSANCE_RUN_SECONDS:-60}"
  RENAISSANCE_RESULTS_DIR="${RENAISSANCE_RESULTS_DIR:-$PWD/renaissance-artifacts}"
  declare -a ren_rows=()
  for bench in ${RENAISSANCE_BENCHMARKS:-finagle-http}; do
    benchmark="$bench" ops_per_s=0 avg_ms=0 min_ms=0 max_ms=0 repetitions=0 duration_s=0 termination=""
    measure "renaissance $bench" \
      "env RENAISSANCE_BENCHMARKS='$bench' RENAISSANCE_RUN_SECONDS='$RENAISSANCE_RUN_SECONDS' RENAISSANCE_RESULTS_DIR='$RENAISSANCE_RESULTS_DIR' $ROOT/scripts/bench_renaissance.sh" \
      renaissance-text
    if [[ "$T_RC" != 0 ]]; then
      echo "error: renaissance suite failed for $bench (rc=$T_RC) — jar valid? console log preserved under $RENAISSANCE_RESULTS_DIR" >&2
      exit 1
    fi
    if [[ "$parse_ok" != 1 ]]; then
      echo "error: renaissance run of $bench produced no measured operations (termination=${termination:-?}) — failing rather than reporting a fake result (log: $RENAISSANCE_RESULTS_DIR)" >&2
      exit 1
    fi
    label="renaissance $bench"
    cpu_total=$(awk "BEGIN{printf \"%.1fs\", ${T_USER_S:-0}+${T_SYS_S:-0}}")
    $METRICS append "$RESULTS_D/renaissance.json" "$label" \
      benchmark="$benchmark" ops_per_s="$ops_per_s" avg_ms="$avg_ms" \
      min_ms="$min_ms" max_ms="$max_ms" repetitions="$repetitions" \
      duration_s="$duration_s" \
      user_s="${T_USER_S:-0}" sys_s="${T_SYS_S:-0}" rss_mib="$T_RSS_MIB"
    ren_rows+=("| $bench | $ops_per_s | $avg_ms | $repetitions | ${duration_s}s | $cpu_total | $T_RSS |")
  done
  section "Renaissance (MIT ${RENAISSANCE_VERSION:-0.16.2}, ${RENAISSANCE_RUN_SECONDS}s measured per benchmark)"
  {
    echo "| Benchmark | ops/s | Avg op (ms) | Ops | Duration | CPU (u+s) | Peak RSS |"
    echo "|---|---:|---:|---:|---:|---:|---:|"
    printf '%s\n' "${ren_rows[@]}"
    echo
    echo "_Renaissance (MIT distribution) is a JVM benchmark suite, not an HTTP"
    echo "load test: **ops/s are measured benchmark operations/s, NOT HTTP RPS**"
    echo "— never compare these cells against the engine tables. The pinned"
    echo "release jar is checksum-verified by CI (target/renaissance/); the run"
    echo "is the harness's own \`--run-seconds\` bound. Console log and native"
    echo "JSON are preserved under \`$RENAISSANCE_RESULTS_DIR\`. ops/s are"
    echo "comparable only between runs of the same benchmark (bench_compare.py"
    echo "enforces this)._"
  } >>"$OUTPUT"
fi

# ---------------------------------------------------------------------------

# Run-to-run comparison: keep the previous results file next to $RESULTS so
# the current run can be diffed against it (bench_compare.py — regression
# tracking; exit 0 always, noisy shared runners warn rather than fail).
PREV_RESULTS="${RESULTS%.json}.prev.json"
if [[ -f "$RESULTS" ]]; then
  cp "$RESULTS" "$PREV_RESULTS"
fi

$METRICS merge "$RESULTS_D" "$RESULTS"
echo "report written to $OUTPUT"
echo "results written to $RESULTS"

if [[ -f "$PREV_RESULTS" ]]; then
  delta="$(python3 "$ROOT/scripts/bench_compare.py" "$PREV_RESULTS" "$RESULTS")" || true
  echo
  echo "$delta"
  # Report section with our own heading (the tool prints its own
  # "## Comparison with previous run" — swap it to keep one section title).
  {
    printf '\n## Delta vs previous run\n\n'
    echo "$delta" | tail -n +3
  } >>"$OUTPUT"
fi

# Strict mode: every recorded failure is listed in the report, and with
# BENCH_STRICT=1 the run fails after the report and results are written —
# so CI keeps the artifact but a silently broken row can't pass as green.
if [[ "${#STRICT_FAILURES[@]}" -gt 0 ]]; then
  {
    printf '\n## Strict checks\n\n'
    for f in "${STRICT_FAILURES[@]}"; do echo "- ❌ $f"; done
  } >>"$OUTPUT"
  echo "strict checks: ${#STRICT_FAILURES[@]} failure(s)" >&2
  if [[ "$BENCH_STRICT" == 1 ]]; then
    exit 1
  fi
fi
