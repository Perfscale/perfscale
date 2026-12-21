#!/usr/bin/env python3
"""Parsing and JSON plumbing for scripts/bench.sh.

Subcommands:
  parse <kind> <file>            kind: text | locust-csv | ws-text |
                                 grpc-text | grpc-stream-text | reporter-text | db-text |
                                 pubsub-text | llm-text | tpc-text | jmeter-summary | jmeter-jtl | sytester-json |
                                 sharedvars-text | gcannon-json | zrk-json | oha-json | h2load-text |
                                 arrival-text | specjbb-text | renaissance-text
                                 prints shell-evalable `key=value` lines
  append <json> <label> [k=v..]  append a row object to a JSON array file
  boundary <kind> <file> <max-vus> <duration-s> <err-pct>
                                 kind: native | k6 | locust | jmeter —
                                 where the ramp run first hit the error-rate
                                 threshold; prints crossed/boundary_* k=v
  toprung <kind> <file>          achieved-load metrics (vus/rps/p95) from one
                                 boundary rung's output, same kinds
  setobj <json> [k=v..]          merge keys into a JSON object file
  embed <json> <key> <file>      store a parsed JSON file under a key
  merge <dir> <out>              combine <dir>/*.json into one object keyed
                                 by basename
  startup <hyperfine-json> <out-json> <duration-secs>
                                 wrapper-overhead table from a short-duration
                                 hyperfine run; prints markdown rows
  criterion <criterion-dir> <results-json> <report-md>
                                 collect cargo-bench estimates into the
                                 results file and append a markdown table

`parse` never exits non-zero: on any failure it prints zeroed metrics plus
`parse_ok=0` so one bad scenario doesn't kill the whole bench run.
"""

import json
import os
import re
import sys

METRIC_KEYS = [
    "requests", "rps", "avg_ms", "p50_ms", "p90_ms", "p95_ms", "p99_ms",
    "min_ms", "max_ms", "err_pct",
]

UNIT_MS = {"ns": 1e-6, "µs": 1e-3, "us": 1e-3, "ms": 1.0, "s": 1000.0}
VALUE_UNIT = r"([\d.]+)(ns|µs|us|ms|s)"


def zeroed():
    return {k: 0 for k in METRIC_KEYS}


def parse_text(content):
    """Parse the end-of-run summary shared by k6 and perfscale's uniform
    format (`http_reqs...: N R/s`, `http_req_duration...: avg=..ms p(50)=..`).
    Units differ (k6 auto-scales to µs/ms/s); everything is normalised to ms.
    """
    out = zeroed()

    m = re.search(r"http_reqs[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))

    m = re.search(r"http_req_failed[.\s]*:\s*([\d.]+)%", content)
    if m:
        out["err_pct"] = float(m.group(1))

    m = re.search(r"http_req_duration[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))

    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def _trend_stats(out, stats_text):
    """Fill the latency fields of `out` from a `avg=..ms p(50)=..ms ...`
    stats blob (units normalised to ms)."""
    stats = {}
    for key, value, unit in re.findall(
        r"(avg|min|med|max|p\(50\)|p\(90\)|p\(95\)|p\(99\))=" + VALUE_UNIT,
        stats_text,
    ):
        stats[key] = float(value) * UNIT_MS[unit]
    out["avg_ms"] = stats.get("avg", 0)
    out["p50_ms"] = stats.get("p(50)", stats.get("med", 0))
    out["p90_ms"] = stats.get("p(90)", 0)
    out["p95_ms"] = stats.get("p(95)", 0)
    out["p99_ms"] = stats.get("p(99)", 0)
    out["min_ms"] = stats.get("min", 0)
    out["max_ms"] = stats.get("max", 0)


def parse_ws_text(content):
    """Parse the WebSocket echo-suite metrics: `ws_msgs_sent...: N R/s`
    (counter) and `ws_msg_rtt...: avg=..ms p(50)=..ms ...` (trend). Both the
    native engine and the bench k6 script emit these two lines in k6-summary
    shape, so one parser fits every ws scenario. `requests`/`rps` count
    messages, not HTTP requests.
    """
    out = zeroed()

    m = re.search(r"ws_msgs_sent[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))

    m = re.search(r"ws_msg_rtt[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))

    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_grpc_text(content):
    """Parse a pure-gRPC native run: `grpc_msgs_sent...: N R/s` (counter) and
    `grpc_req_duration...: avg=..ms p(50)=..` (trend), plus `grpc_req_failed`
    (counter) folded into err_pct. `requests`/`rps` count messages, matching
    the ws suite's convention.
    """
    out = zeroed()

    m = re.search(r"grpc_msgs_sent[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))

    m = re.search(r"grpc_req_duration[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))

    m = re.search(r"grpc_req_failed[.\s]*:\s*(\d+)\s+[\d.]+/s", content)
    if m and out["requests"]:
        out["err_pct"] = int(m.group(1)) / out["requests"] * 100

    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_grpc_stream_text(content):
    """Parse streaming calls: message throughput plus the send-to-match RTT."""
    out = parse_grpc_text(content)
    m = re.search(r"grpc_msg_rtt[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))
    return out


def parse_reporter_text(content):
    """Parse request-less YAML reporter overhead runs by their iteration rate."""
    out = zeroed()
    m = re.search(r"iterations[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))
    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_db_text(content):
    """Parse a pure-DB run: one query per iteration, so the rate comes
    from `iterations...: N R/s`; latency from the `db_query_duration...`
    trend; errors from the `db_errors` counter. Fits both the native
    engine's summary and the k6 (xk6-sql) script's k6-shaped summary
    (dot-padded names, same metric names).
    """
    out = zeroed()

    m = re.search(r"iterations[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))

    m = re.search(r"db_query_duration[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))

    m = re.search(r"^[ \t]*db_errors[.\s]*:\s*(\d+)\s+[\d.]+/s", content, re.M)
    if m and out["requests"]:
        out["err_pct"] = int(m.group(1)) / out["requests"] * 100

    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_tpc_text(content):
    """Parse committed TPC-A/B transactions and whole-transaction latency."""
    out = zeroed()
    m = re.search(r"db_tpcab_transactions[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))
    m = re.search(r"db_tpcab_duration[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))
    m = re.search(r"^[ \t]*db_tpcab_errors[.\s]*:\s*(\d+)\s+[\d.]+/s", content, re.M)
    if m and out["requests"]:
        out["err_pct"] = int(m.group(1)) / out["requests"] * 100
    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_pubsub_text(content):
    """Parse a pure-pub/sub run: message rate from the
    `pubsub_msgs_published: N R/s` counter line, publish latency from the
    `pubsub_publish_ms...` trend, errors from the `pubsub_errors` counter.
    Fits both the native engine's summary (`name: total rate/s`) and the
    k6 (xk6-nats) script's k6-shaped summary (dot-padded names, same metric
    names) — the db-text convention. Error rate is per ITERATION (failed
    connects publish nothing, so `pubsub_errors` must not be divided by the
    messages that made it) — the `iterations` line supplies the denominator.
    Also prints iters / e2e_avg_ms / e2e_p95_ms / e2e_count (e2e trend sample
    count, 0 for publish-only rows) as extra keys for the pubsub report.
    """
    out = zeroed()

    m = re.search(r"pubsub_msgs_published[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))

    iters = 0
    m = re.search(r"^[ \t]*iterations[.\s]*:\s*(\d+)\s+[\d.]+/s", content, re.M)
    if m:
        iters = int(m.group(1))

    m = re.search(r"pubsub_publish_ms[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))

    m = re.search(r"^[ \t]*pubsub_errors[.\s]*:\s*(\d+)\s+[\d.]+/s", content, re.M)
    if m:
        denom = iters or out["requests"]
        if denom:
            out["err_pct"] = int(m.group(1)) / denom * 100

    e2e_avg = e2e_p95 = 0.0
    e2e_count = 0
    m = re.search(r"pubsub_e2e_ms[.\s]*:(.*)", content)
    if m:
        stats = {}
        _trend_stats(stats, m.group(1))
        e2e_avg = stats.get("avg_ms", 0)
        e2e_p95 = stats.get("p95_ms", 0)
        m_count = re.search(r"count=(\d+)", m.group(1))
        if m_count:
            e2e_count = int(m_count.group(1))

    out["parse_ok"] = 1 if out["requests"] else 0
    return out, {
        "iters": iters,
        "e2e_avg_ms": e2e_avg,
        "e2e_p95_ms": e2e_p95,
        "e2e_count": e2e_count,
    }


def parse_specjbb_text(content):
    """Parse a SPECjbb2015 console run (via scripts/bench_specjbb2015.sh):
    the native `max-jOPS = N` / `critical-jOPS = N` result line, plus the
    runner's trailer (`specjbb_mode:`, `specjbb_duration_s:`). jOPS are NOT
    HTTP requests — `requests`/`rps` stay 0 and the values come back as the
    extra keys max_jops / critical_jops / mode / duration_s so the report and
    JSON cannot mislabel them as RPS. There are no latency percentiles in the
    SPEC summary; those cells stay 0."""
    out = zeroed()
    extra = {"max_jops": 0, "critical_jops": 0, "mode": "", "duration_s": 0.0}

    m = re.search(r"max-jOPS\s*=\s*(\d+)", content)
    if m:
        extra["max_jops"] = int(m.group(1))
    m = re.search(r"critical-jOPS\s*=\s*(\d+)", content)
    if m:
        extra["critical_jops"] = int(m.group(1))
    m = re.search(r"^specjbb_mode:\s*(\S+)", content, re.M)
    if m:
        extra["mode"] = m.group(1)
    m = re.search(r"^specjbb_duration_s:\s*([\d.]+)", content, re.M)
    if m:
        extra["duration_s"] = float(m.group(1))

    out["parse_ok"] = 1 if extra["max_jops"] else 0
    return out, extra


def parse_renaissance_text(content):
    """Parse a Renaissance console run (via scripts/bench_renaissance.sh):
    the runner's trailer (`renaissance_benchmark:`, `renaissance_json:`,
    `renaissance_duration_s:`) leads to the harness's native JSON
    (format_version 6): `data.<benchmark>.results` is one
    `{"duration_ns": …, "uptime_ns": …}` object per measured operation
    (`duration_ns` = the operation's wall time), plus `termination`.

    Reported extra keys: benchmark / ops_per_s (measured operations per
    second — NOT HTTP RPS) / avg_ms / min_ms / max_ms (per-operation time,
    milliseconds) / repetitions / duration_s / termination. The HTTP fields
    (`requests`/`rps`/percentiles) stay 0 so the report can never mislabel
    JVM operation throughput as HTTP."""
    out = zeroed()
    out["parse_ok"] = 0
    extra = {
        "benchmark": "",
        "ops_per_s": 0.0,
        "avg_ms": 0.0,
        "min_ms": 0.0,
        "max_ms": 0.0,
        "repetitions": 0,
        "duration_s": 0.0,
        "termination": "",
    }

    m = re.search(r"^renaissance_benchmark:\s*(\S+)", content, re.M)
    if m:
        extra["benchmark"] = m.group(1)
    m = re.search(r"^renaissance_duration_s:\s*([\d.]+)", content, re.M)
    if m:
        extra["duration_s"] = float(m.group(1))

    m = re.search(r"^renaissance_json:\s*(\S+)", content, re.M)
    if not m:
        out["parse_ok"] = 0
        return out, extra
    import json

    try:
        with open(m.group(1), encoding="utf-8", errors="replace") as f:
            doc = json.load(f)
    except (OSError, ValueError):
        out["parse_ok"] = 0
        return out, extra

    bench = extra["benchmark"]
    entry = (doc.get("data") or {}).get(bench) or {}
    extra["termination"] = entry.get("termination") or ""
    durations = [
        r["duration_ns"]
        for r in (entry.get("results") or [])
        if isinstance(r.get("duration_ns"), (int, float))
    ]
    if durations and extra["termination"] == "normal":
        n = len(durations)
        mean_ns = sum(durations) / n
        extra["repetitions"] = n
        extra["ops_per_s"] = round(1e9 / mean_ns, 2) if mean_ns > 0 else 0.0
        extra["avg_ms"] = round(mean_ns / 1e6, 3)
        extra["min_ms"] = round(min(durations) / 1e6, 3)
        extra["max_ms"] = round(max(durations) / 1e6, 3)
        out["parse_ok"] = 1
    return out, extra


def parse_jmeter_summary(content):
    """Parse JMeter's non-GUI console summary: the last cumulative
    `summary =` line carries the totals (samples, rate, Avg/Min/Max in ms,
    errors). No percentiles exist in this output — suites that need them
    parse the plan's `.jtl` instead (`jmeter-jtl`); p50/p90/p95/p99 stay 0."""
    out = zeroed()
    matches = re.findall(
        r"summary =\s+(\d+) in .*?=\s*([\d.]+)/s\s+Avg:\s*(\d+)\s+Min:\s*(\d+)\s+Max:\s*(\d+)\s+Err:\s*(\d+) \(([\d.]+)%\)",
        content,
    )
    if matches:
        total, rate, avg, min_ms, max_ms, _err, err_pct = matches[-1]
        out["requests"] = int(total)
        out["rps"] = float(rate)
        out["avg_ms"] = float(avg)
        out["min_ms"] = float(min_ms)
        out["max_ms"] = float(max_ms)
        out["err_pct"] = float(err_pct)
    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_jmeter_jtl(path):
    """Parse a CSV `.jtl` written by the plan's ResultCollector: one row per
    sample (`timeStamp` epoch ms, `elapsed` ms, `success`). Unlike the console
    summary this carries every sample, so percentiles are exact. RPS is the
    sample count over the span first-start → last-end."""
    import csv as csvmod

    out = zeroed()
    elapsed, failures, t0, t1 = [], 0, None, None
    with open(path, newline="", encoding="utf-8", errors="replace") as f:
        for r in csvmod.DictReader(f):
            try:
                ts, el = int(r["timeStamp"]), int(r["elapsed"])
            except (KeyError, TypeError, ValueError):
                continue
            elapsed.append(el)
            if r.get("success", "true").strip().lower() != "true":
                failures += 1
            t0 = ts if t0 is None else min(t0, ts)
            t1 = ts + el if t1 is None else max(t1, ts + el)
    if not elapsed:
        out["parse_ok"] = 0
        return out
    elapsed.sort()
    n = len(elapsed)

    def pct(q):
        return float(elapsed[min(n - 1, max(0, int(round(q * n + 0.5)) - 1))])

    span_s = max((t1 - t0) / 1000.0, 1e-3)
    out["requests"] = n
    out["rps"] = round(n / span_s, 2)
    out["avg_ms"] = round(sum(elapsed) / n, 2)
    out["p50_ms"] = pct(0.50)
    out["p90_ms"] = pct(0.90)
    out["p95_ms"] = pct(0.95)
    out["p99_ms"] = pct(0.99)
    out["min_ms"] = float(elapsed[0])
    out["max_ms"] = float(elapsed[-1])
    out["err_pct"] = round(failures / n * 100, 2)
    out["parse_ok"] = 1
    return out


def parse_sytester_json(content):
    """Parse the sytester suite wrapper's output: one JSON line
    `{"configured_s": N, "boot_s": N, "report": <GET /action/lastReport>}`.
    SyTester reports latencies in ms; percentiles live in `sytester_metrics`
    (`{"sytester_p95": {"value": "865.20", ...}}`). RPS is computed over the
    plan's configured `testDuration` — the report's `durationInSeconds` is
    rounded to whole seconds and includes the stop."""
    out = zeroed()
    extra = {"boot_s": 0.0}
    line = next((l for l in content.splitlines() if l.startswith("{")), None)
    if line is None:
        out["parse_ok"] = 0
        return out, extra
    doc = json.loads(line)
    rep = doc.get("report") or {}
    sm = rep.get("sytester_metrics") or {}

    def metric(name):
        try:
            return float(sm[name]["value"])
        except (KeyError, TypeError, ValueError):
            return 0.0

    # STEPS plans report per step (`stepStates`: JSON strings); GENERATOR
    # plans report totals. Steps carrying `latencies` are the ones that made
    # requests (PUT); loaders and SERIAL containers only count completions.
    steps = []
    for raw in (rep.get("stepStates") or {}).values():
        try:
            st = json.loads(raw) if isinstance(raw, str) else raw
        except ValueError:
            continue
        if isinstance(st, dict) and "latencies" in st:
            steps.append(st)
    if steps and not rep.get("requestsTotal"):
        return _sytester_steps(out, extra, doc, steps)
    out["requests"] = int(rep.get("requestsTotal") or metric("sytester_requests_total"))
    secs = float(doc.get("configured_s") or rep.get("durationInSeconds") or 0)
    if secs > 0:
        out["rps"] = out["requests"] / secs
    try:
        out["avg_ms"] = float((rep.get("latencies") or {}).get("avg", 0))
    except ValueError:
        out["avg_ms"] = metric("sytester_latency_avg")
    for key, name in (("p50_ms", "sytester_p50"), ("p90_ms", "sytester_p90"),
                      ("p95_ms", "sytester_p95"), ("p99_ms", "sytester_p99"),
                      ("min_ms", "sytester_latency_min"),
                      ("max_ms", "sytester_latency_max")):
        out[key] = metric(name)
    # `failedPercentage` stays 0 even with transport failures (status -1,
    # e.g. "Pending acquire queue has reached its limit") — derive it.
    failed = int(rep.get("requestsFailed") or metric("sytester_requests_failed"))
    if out["requests"]:
        out["err_pct"] = failed * 100.0 / out["requests"]
    extra["boot_s"] = float(doc.get("boot_s") or 0)
    out["parse_ok"] = 1 if out["requests"] else 0
    return out, extra


def _sytester_steps(out, extra, doc, steps):
    """Fold a STEPS report's request steps into one row: requests and
    failures summed, avg weighted by count, percentiles from the worst step
    (per-step histograms cannot be merged — the worst step bounds the
    aggregate from above)."""
    done = sum(int(st.get("completed") or 0) for st in steps)
    failed = sum(int(st.get("failed") or 0) for st in steps)
    out["requests"] = done + failed
    secs = float(doc.get("configured_s") or 0)
    if secs > 0:
        out["rps"] = out["requests"] / secs
    total_ms = sum(float(st["latencies"].get("totalMs") or 0) for st in steps)
    count = sum(int(st["latencies"].get("count") or 0) for st in steps)
    if count:
        out["avg_ms"] = total_ms / count
    for key, name in (("p50_ms", "sytester_p50"), ("p90_ms", "sytester_p90"),
                      ("p95_ms", "sytester_p95"), ("p99_ms", "sytester_p99")):
        out[key] = max(float((st.get("percentiles") or {}).get(name) or 0) for st in steps)
    out["min_ms"] = min(float(st["latencies"].get("minMs") or 0) for st in steps)
    out["max_ms"] = max(float(st["latencies"].get("maxMs") or 0) for st in steps)
    if out["requests"]:
        out["err_pct"] = failed * 100.0 / out["requests"]
    extra["boot_s"] = float(doc.get("boot_s") or 0)
    out["parse_ok"] = 1 if out["requests"] else 0
    return out, extra


def parse_sharedvars_text(content):
    """Parse a sharedvars-suite row. Iterations come from the engine's own
    counter — `iterations...: N R/s` (perfscale, k6), JMeter's `summary =`
    total, or the `SV_RESULT iters=` field (locust has no iteration
    metric for a request-less task). Every engine prints one `SV_RESULT`
    line with the final counter and the queue length; perfscale prints the
    queue itself (`queue=[...]`, counted here)."""
    out = zeroed()
    extra = {"sv_counter": 0, "sv_queue_len": 0}

    m = re.search(r"iterations[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))
    else:
        jm = parse_jmeter_summary(content)
        if jm["requests"]:
            out["requests"], out["rps"] = jm["requests"], jm["rps"]

    res = re.findall(r"SV_RESULT ([^\n]*)", content)
    if res:
        fields = res[-1]
        it = re.search(r"\biters=(\d+)", fields)
        if it and not out["requests"]:
            out["requests"] = int(it.group(1))
        c = re.search(r"\bcounter=(\d+)", fields)
        if c:
            extra["sv_counter"] = int(c.group(1))
        ql = re.search(r"\bqueue_len=(\d+)", fields)
        if ql:
            extra["sv_queue_len"] = int(ql.group(1))
        q = re.search(r"\bqueue=(\[.*\])\s*$", fields)
        if q:
            try:
                extra["sv_queue_len"] = len(json.loads(q.group(1)))
            except ValueError:
                pass
    out["parse_ok"] = 1 if out["requests"] and res else 0
    return out, extra


def parse_gcannon_json(content):
    """Parse gcannon's `--json` summary (HttpArena's io_uring load generator):
    `responses` / `rps`, latency in microseconds (`avg`, `p50`, `p90`,
    `p99`, `p999` — no p95, which stays 0), errors = non-2xx statuses plus
    connect/read/timeout errors over responses + transport errors."""
    out = zeroed()
    start = content.find("{")
    if start < 0:
        out["parse_ok"] = 0
        return out
    doc = json.loads(content[start:content.rindex("}") + 1])
    out["requests"] = int(doc.get("responses") or 0)
    out["rps"] = float(doc.get("rps") or 0)
    lat = doc.get("latency_us") or {}
    for key, name in (("avg_ms", "avg"), ("p50_ms", "p50"), ("p90_ms", "p90"),
                      ("p99_ms", "p99")):
        out[key] = float(lat.get(name) or 0) / 1000.0
    status = doc.get("status") or {}
    errors = doc.get("errors") or {}
    bad = sum(int(status.get(k) or 0) for k in ("3xx", "4xx", "5xx", "other"))
    transport = sum(int(errors.get(k) or 0) for k in ("connect", "read", "timeout"))
    total = out["requests"] + transport
    if total:
        out["err_pct"] = (bad + transport) * 100.0 / total
    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_zrk_json(content):
    """Parse zrk's `--format json` summary (HttpArena's open-model generator):
    `requests` / `achieved_rate`, latency in microseconds (`mean`, `p50`,
    `p90`, `p99`, `max` — CO-corrected in rate mode; no p95, which stays 0),
    `error_rate` as a 0..1 fraction. zrk never drops, so `dropped` is 0."""
    out = zeroed()
    start = content.find("{")
    if start < 0:
        out["parse_ok"] = 0
        return out, {}
    doc = json.loads(content[start:content.rindex("}") + 1])
    out["requests"] = int(doc.get("requests") or 0)
    out["rps"] = float(doc.get("achieved_rate") or 0)
    lat = doc.get("latency_us") or {}
    for key, name in (("avg_ms", "mean"), ("p50_ms", "p50"), ("p90_ms", "p90"),
                      ("p99_ms", "p99"), ("min_ms", "min"), ("max_ms", "max")):
        out[key] = float(lat.get(name) or 0) / 1000.0
    out["err_pct"] = float(doc.get("error_rate") or 0) * 100.0
    out["parse_ok"] = 1 if out["requests"] else 0
    return out, {"dropped": 0}


def parse_oha_json(content):
    """Parse oha's `--output-format json` summary (hatoo/oha, Rust/hyper):
    `summary.requestsPerSec`, `summary.successRate` (0..1) and
    `latencyPercentiles` / `summary.average` in seconds. Requests are the sum
    of `statusCodeDistribution`; `errorDistribution` counts transport errors."""
    out = zeroed()
    start = content.find("{")
    if start < 0:
        out["parse_ok"] = 0
        return out
    doc = json.loads(content[start:content.rindex("}") + 1])
    summary = doc.get("summary") or {}
    codes = doc.get("statusCodeDistribution") or {}
    errors = sum(int(v) for v in (doc.get("errorDistribution") or {}).values())
    ok = sum(int(v) for k, v in codes.items() if str(k).startswith("2"))
    total = sum(int(v) for v in codes.values()) + errors
    pct = doc.get("latencyPercentiles") or {}
    out["requests"] = total
    out["rps"] = float(summary.get("requestsPerSec") or 0)
    out["avg_ms"] = float(summary.get("average") or 0) * 1000.0
    for key, name in (("p50_ms", "p50"), ("p90_ms", "p90"), ("p95_ms", "p95"), ("p99_ms", "p99")):
        out[key] = float(pct.get(name) or 0) * 1000.0
    out["min_ms"] = float(summary.get("fastest") or 0) * 1000.0
    out["max_ms"] = float(summary.get("slowest") or 0) * 1000.0
    out["err_pct"] = round((total - ok) / total * 100, 2) if total else 0.0
    out["parse_ok"] = 1 if total else 0
    return out


def parse_h2load_text(content):
    """Parse h2load (nghttp2) stdout: `finished in 10.00s, 37000.10 req/s`,
    `requests: N total, … S succeeded, F failed, E errored, T timeout` and the
    `time for request:` row (min, max, mean, sd). h2load prints no latency
    percentiles, so p50/p95/p99 stay 0 like gcannon's p95."""
    out = zeroed()

    def to_ms(tok):
        m = re.match(r"([0-9.]+)(us|ms|s)$", tok)
        if not m:
            return 0.0
        v = float(m.group(1))
        return v / 1000.0 if m.group(2) == "us" else v * 1000.0 if m.group(2) == "s" else v

    rate = re.search(r"finished in [0-9.]+m?s, ([0-9.]+) req/s", content)
    req = re.search(r"requests: (\d+) total, \d+ started, \d+ done, (\d+) succeeded", content)
    if not rate or not req:
        out["parse_ok"] = 0
        return out
    total, succeeded = int(req.group(1)), int(req.group(2))
    out["requests"] = total
    out["rps"] = float(rate.group(1))
    row = re.search(r"time for request:\s+(\S+)\s+(\S+)\s+(\S+)", content)
    if row:
        out["min_ms"], out["max_ms"], out["avg_ms"] = (to_ms(t) for t in row.groups())
    out["err_pct"] = round((total - succeeded) / total * 100, 2) if total else 0.0
    out["parse_ok"] = 1 if total else 0
    return out

def parse_k6_arrival_text(content):
    """Parse a k6 constant-arrival-rate summary for the latency suite: the
    usual `parse_text` fields (latency from `http_req_duration`, i.e. measured
    from the actual send, not the scheduled start) plus `dropped_iterations`
    as `dropped` — k6 drops permits a saturated VU pool cannot take."""
    out = parse_text(content)
    m = re.search(r"dropped_iterations[.\s]*:\s*(\d+)", content)
    return out, {"dropped": int(m.group(1)) if m else 0}


def parse_arrival_text(content):
    """Parse a perfscale arrival-rate summary for the latency suite: counts
    and errors as `parse_text`, but the latency fields come from the
    CO-corrected `engine_arrival_iteration_ms` trend (measured from each
    iteration's scheduled start), plus `dropped_iterations` as `dropped`."""
    out = parse_text(content)
    m = re.search(r"engine_arrival_iteration_ms[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))
    else:
        out["parse_ok"] = 0
    m = re.search(r"dropped_iterations[.\s]*:\s*(\d+)", content)
    return out, {"dropped": int(m.group(1)) if m else 0}


def parse_locust_csv(path):
    """Parse the `Aggregated` row of locust's `--csv` stats output —
    the same source perfscale's locust runner reads."""
    import csv as csvmod

    out = zeroed()
    with open(path, newline="") as f:
        rows = list(csvmod.DictReader(f))
    agg = next((r for r in rows if r.get("Name") == "Aggregated"), None)
    if agg is None:
        out["parse_ok"] = 0
        return out

    def col(name):
        try:
            return float(agg.get(name) or 0)
        except ValueError:
            return 0.0

    out["requests"] = int(col("Request Count"))
    out["rps"] = col("Requests/s")
    out["avg_ms"] = col("Average Response Time")
    out["p50_ms"] = col("50%")
    out["p90_ms"] = col("90%")
    out["p95_ms"] = col("95%")
    out["p99_ms"] = col("99%")
    out["min_ms"] = col("Min Response Time")
    out["max_ms"] = col("Max Response Time")
    failures = col("Failure Count")
    out["err_pct"] = failures / out["requests"] * 100 if out["requests"] else 0.0
    out["parse_ok"] = 1 if out["requests"] else 0
    return out


def parse_llm_text(content):
    """Parse native std/llm runs: requests, TTFT, output rate and token counts."""
    out = zeroed()
    m = re.search(r"iterations[.\s]*:\s*(\d+)\s+([\d.]+)/s", content)
    if m:
        out["requests"] = int(m.group(1))
        out["rps"] = float(m.group(2))
    m = re.search(r"llm_ttft_ms[.\s]*:(.*)", content)
    if m:
        _trend_stats(out, m.group(1))
    token_avg = token_p95 = 0.0
    m = re.search(r"llm_tokens_per_sec[.\s]*:(.*)", content)
    if m:
        stats = dict(re.findall(r"(avg|p\(95\))=([\d.]+)", m.group(1)))
        token_avg = float(stats.get("avg", 0))
        token_p95 = float(stats.get("p(95)", 0))
    m = re.search(r"llm_completion_tokens[.\s]*:\s*(\d+)", content)
    output_tokens = int(m.group(1)) if m else 0
    m = re.search(r"^llm[.\s]*:.*\bfailed=(\d+)", content, re.MULTILINE)
    failed = int(m.group(1)) if m else 0
    if out["requests"]:
        out["err_pct"] = failed / out["requests"] * 100
    out["parse_ok"] = 1 if out["requests"] and output_tokens else 0
    return out, {
        "ttft_p95_ms": out["p95_ms"],
        "token_avg": token_avg,
        "token_p95": token_p95,
        "output_tokens": output_tokens,
    }


def cmd_parse(kind, path):
    extra = {}
    try:
        if kind == "locust-csv":
            metrics = parse_locust_csv(path)
        elif kind == "ws-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_ws_text(f.read())
        elif kind == "grpc-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_grpc_text(f.read())
        elif kind == "grpc-stream-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_grpc_stream_text(f.read())
        elif kind == "reporter-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_reporter_text(f.read())
        elif kind == "db-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_db_text(f.read())
        elif kind == "tpc-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_tpc_text(f.read())
        elif kind == "pubsub-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_pubsub_text(f.read())
        elif kind == "llm-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_llm_text(f.read())
        elif kind == "sytester-json":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_sytester_json(f.read())
        elif kind == "jmeter-jtl":
            metrics = parse_jmeter_jtl(path)
        elif kind == "specjbb-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_specjbb_text(f.read())
        elif kind == "renaissance-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_renaissance_text(f.read())
        elif kind == "zrk-json":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_zrk_json(f.read())
        elif kind == "k6-arrival-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_k6_arrival_text(f.read())
        elif kind == "arrival-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_arrival_text(f.read())
        elif kind == "oha-json":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_oha_json(f.read())
        elif kind == "h2load-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_h2load_text(f.read())
        elif kind == "gcannon-json":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_gcannon_json(f.read())
        elif kind == "sharedvars-text":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics, extra = parse_sharedvars_text(f.read())
        elif kind == "jmeter-summary":
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_jmeter_summary(f.read())
        else:
            with open(path, encoding="utf-8", errors="replace") as f:
                metrics = parse_text(f.read())
    except (OSError, ValueError) as e:
        print(f"bench_metrics: {e}", file=sys.stderr)
        metrics = zeroed()
        metrics["parse_ok"] = 0

    for k, v in metrics.items():
        print(f"{k}={v:.2f}" if isinstance(v, float) else f"{k}={v}")
    for k, v in extra.items():
        print(f"{k}={v:.2f}" if isinstance(v, float) else f"{k}={v}")


# ---------------------------------------------------------------------------
# boundary suite: ramp 0→ a ladder rung (max_vus) and find where the error
# rate first reaches BOUNDARY_ERR_PCT (default 1%). One parser per engine's
# periodic output; all report the same shape: crossed=0|1, boundary_vus,
# boundary_s, boundary_rps. crossed=0 means the run never hit the threshold —
# bench.sh then either climbs to the next rung or renders ">last rung".
# ---------------------------------------------------------------------------


def _boundary_out(crossed, vus, secs, rps):
    return {
        "crossed": crossed,
        "boundary_vus": round(vus),
        "boundary_s": round(secs, 1),
        "boundary_rps": round(rps, 2),
    }


# Minimum cumulative sample count before a locust/jmeter history row may
# declare a crossing — a single failure inside a tiny first-interval sample
# must not read as a 1%+ error rate.
MIN_BOUNDARY_SAMPLES = 500


def boundary_native(path, max_vus, duration_s, err_pct):
    """Native engine's periodic `[stats] ts=.. rps=.. err_pct=.. .. vus=N`
    lines (one every 5s; err_pct is cumulative, vus= only on staged runs)."""
    with open(path, encoding="utf-8", errors="replace") as f:
        lines = [l for l in f if l.startswith("[stats] ")]
    first_ts = None
    for line in lines:
        m_err = re.search(r"err_pct=([\d.]+)", line)
        if not m_err:  # reqs=0 warmup lines carry no err_pct
            continue
        m_ts = re.search(r"ts=(\d+)", line)
        ts = int(m_ts.group(1)) if m_ts else 0
        if first_ts is None:
            first_ts = ts
        if float(m_err.group(1)) >= err_pct:
            m_vus = re.search(r"vus=(\d+)", line)
            m_rps = re.search(r"rps=([\d.]+)", line)
            secs = (ts - first_ts) / 1000.0 + 5.0  # lines are 5s apart
            vus = int(m_vus.group(1)) if m_vus else max_vus * min(secs, duration_s) / duration_s
            return _boundary_out(1, vus, secs, float(m_rps.group(1)) if m_rps else 0)
    return _boundary_out(0, 0, 0, 0)


def boundary_k6(path, max_vus, duration_s, err_pct):
    """k6 ramping-vus run with `http_req_failed: rate<X abortOnFail`: the
    summary's cumulative error rate tells whether the threshold tripped; the
    last `running (Ts), N/MAX VUs` progress line then gives the exact abort
    point (vus_max is useless here — k6 pre-allocates it to the ramp target)."""
    with open(path, encoding="utf-8", errors="replace") as f:
        content = f.read()
    m_err = re.search(r"http_req_failed[.\s]*:\s*([\d.]+)%", content)
    if not m_err or float(m_err.group(1)) < err_pct:
        return _boundary_out(0, 0, 0, 0)
    progress = re.findall(r"running \((?:(\d+)m)?([\d.]+)s\), (\d+)/(\d+) VUs", content)
    vus = secs = 0
    if progress:
        # The final line post-abort reads 0/MAX VUs (teardown) — take the
        # peak-VU line instead; on a monotonic ramp-up that is the abort point.
        mins, s, vus_s, _ = max(progress, key=lambda m: int(m[2]))
        vus, secs = int(vus_s), int(mins or 0) * 60 + float(s)
    m_it = re.search(r"iterations[.\s]*:\s*\d+\s+([\d.]+)/s", content)
    return _boundary_out(
        1, vus, secs, float(m_it.group(1)) if m_it else 0
    )


def boundary_locust(path, max_vus, duration_s, err_pct):
    """locust `--csv-full-history` stats_history: Aggregated rows carry the
    cumulative Total Request/Failure Counts plus the live User Count."""
    import csv

    with open(path, encoding="utf-8", errors="replace", newline="") as f:
        rows = [r for r in csv.DictReader(f) if r.get("Name") == "Aggregated"]
    if not rows:
        return _boundary_out(0, 0, 0, 0)
    first_ts = int(rows[0]["Timestamp"])
    for r in rows:
        total = int(r.get("Total Request Count") or 0)
        failed = int(r.get("Total Failure Count") or 0)
        # Min-sample floor: a 1s history row at ramp start may hold a handful
        # of requests, where a single stray failure (e.g. one reset connection
        # right after the previous engine's ramp) reads as 2-100% errors and
        # reports a nonsense boundary like "1 VU". A genuinely breaking engine
        # crosses the floor within a second of ramping.
        if total >= MIN_BOUNDARY_SAMPLES and failed / total * 100 >= err_pct:
            return _boundary_out(
                1,
                int(r.get("User Count") or 0),
                int(r["Timestamp"]) - first_ts,
                float(r.get("Requests/s") or 0),
            )
    return _boundary_out(0, 0, 0, 0)


def boundary_jmeter(path, max_vus, duration_s, err_pct):
    """jmeter non-GUI `summary +` interval deltas (see
    -Jsummariser.interval=2): errors are accumulated across intervals until
    the cumulative rate reaches the threshold; the VU level is derived from
    the elapsed time on the linear ramp."""
    total = errors = 0
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            m = re.search(
                r"summary \+\s+(\d+) in (\d+):(\d+):(\d+) =\s+([\d.]+)/s.*?Err:\s+(\d+)",
                line,
            )
            if not m:
                continue
            total += int(m.group(1))
            errors += int(m.group(6))
            # Same min-sample floor as the locust parser: the first 2s
            # interval holds too few samples for a cumulative rate to be
            # meaningful.
            if total >= MIN_BOUNDARY_SAMPLES and errors / total * 100 >= err_pct:
                secs = int(m.group(2)) * 3600 + int(m.group(3)) * 60 + int(m.group(4))
                vus = max_vus * min(secs, duration_s) / duration_s
                return _boundary_out(1, vus, secs, float(m.group(5)))
    return _boundary_out(0, 0, 0, 0)


def cmd_boundary(kind, path, max_vus, duration_s, err_pct):
    parsers = {
        "native": boundary_native,
        "k6": boundary_k6,
        "locust": boundary_locust,
        "jmeter": boundary_jmeter,
    }
    try:
        metrics = parsers[kind](path, int(max_vus), float(duration_s), float(err_pct))
    except (OSError, ValueError, KeyError) as e:
        print(f"bench_metrics: boundary: {e}", file=sys.stderr)
        metrics = _boundary_out(0, 0, 0, 0)
    for k, v in metrics.items():
        print(f"{k}={v}")


# ---------------------------------------------------------------------------
# toprung: achieved-load metrics from one boundary rung's output, reported
# for the top completed rung of the ladder. Every parser prints the same
# shape: achieved_vus (actually spawned, 0 = unknown), achieved_rps,
# achieved_p95_ms (0 = the engine reports no percentiles — JMeter's console
# summary). RPS semantics differ per engine by what its summary offers:
# whole-run average (k6, JMeter, native) or end-of-ramp rate (locust).
# ---------------------------------------------------------------------------


def _toprung_out(vus, rps, p95_ms):
    return {
        "achieved_vus": round(vus),
        "achieved_rps": round(rps, 2),
        "achieved_p95_ms": round(p95_ms, 2),
    }


def toprung_k6(path):
    """k6 text summary of a non-quiet ramping-vus run: achieved VUs from the
    peak `running (Ts), N/MAX VUs` progress line, RPS from the `iterations`
    counter (whole-run average), p95 from `http_req_duration`."""
    with open(path, encoding="utf-8", errors="replace") as f:
        content = f.read()
    progress = re.findall(r"running \((?:(\d+)m)?([\d.]+)s\), (\d+)/(\d+) VUs", content)
    vus = max((int(m[2]) for m in progress), default=0)
    m_it = re.search(r"iterations[.\s]*:\s*\d+\s+([\d.]+)/s", content)
    rps = float(m_it.group(1)) if m_it else 0
    m_dur = re.search(r"http_req_duration[.\s]*:(.*)", content)
    p95 = 0.0
    if m_dur:
        stats = {}
        _trend_stats(stats, m_dur.group(1))
        p95 = stats.get("p95_ms", 0)
    return _toprung_out(vus, rps, p95)


def toprung_locust(path):
    """locust `--csv-full-history` stats_history: achieved VUs = peak User
    Count, RPS = end-of-ramp Requests/s (rate at the peak VU level), p95 from
    the last Aggregated row's 95% column."""
    import csv

    with open(path, encoding="utf-8", errors="replace", newline="") as f:
        rows = [r for r in csv.DictReader(f) if r.get("Name") == "Aggregated"]
    if not rows:
        return _toprung_out(0, 0, 0)
    vus = max(int(r.get("User Count") or 0) for r in rows)
    rps = float(rows[-1].get("Requests/s") or 0)

    def p95_of(r):
        try:
            return float(r.get("95%") or 0)
        except ValueError:  # early rows may carry "N/A"
            return 0.0

    p95 = p95_of(rows[-1])
    if p95 == 0:
        p95 = next((p for p in (p95_of(r) for r in reversed(rows)) if p > 0), 0.0)
    return _toprung_out(vus, rps, p95)


def toprung_jmeter(path):
    """jmeter non-GUI console: the final cumulative `summary =` line carries
    the whole-run average rate. The console has neither live thread counts
    nor percentiles — achieved_vus and p95 stay 0 (rendered as '—')."""
    with open(path, encoding="utf-8", errors="replace") as f:
        content = f.read()
    matches = re.findall(r"summary =\s+\d+ in .*?=\s*([\d.]+)/s", content)
    rps = float(matches[-1]) if matches else 0
    return _toprung_out(0, rps, 0)


def toprung_native(path):
    """Native staged run: achieved VUs from the end-of-run summary's
    `vus...: N min=.. max=..` peak (the periodic `[stats]` lines are useless
    here — the final one is emitted after the VUs have drained and reads
    vus=0), RPS = whole-run average from the `iterations` counter, p95 from
    `http_req_duration`."""
    with open(path, encoding="utf-8", errors="replace") as f:
        content = f.read()
    vus = 0
    m_vus = re.search(r"^vus[.\s]*:\s*\d+\s+min=\d+\s+max=(\d+)", content, re.M)
    if m_vus:
        vus = int(m_vus.group(1))
    else:  # fallback: peak of the periodic [stats] lines
        for line in content.splitlines():
            m = re.match(r"\[stats\] .*vus=(\d+)", line)
            if m:
                vus = max(vus, int(m.group(1)))
    m_it = re.search(r"iterations[.\s]*:\s*\d+\s+([\d.]+)/s", content)
    rps = float(m_it.group(1)) if m_it else 0
    m_dur = re.search(r"http_req_duration[.\s]*:(.*)", content)
    p95 = 0.0
    if m_dur:
        stats = {}
        _trend_stats(stats, m_dur.group(1))
        p95 = stats.get("p95_ms", 0)
    return _toprung_out(vus, rps, p95)


def cmd_toprung(kind, path):
    parsers = {
        "native": toprung_native,
        "k6": toprung_k6,
        "locust": toprung_locust,
        "jmeter": toprung_jmeter,
    }
    try:
        metrics = parsers[kind](path)
    except (OSError, ValueError, KeyError) as e:
        print(f"bench_metrics: toprung: {e}", file=sys.stderr)
        metrics = _toprung_out(0, 0, 0)
    for k, v in metrics.items():
        print(f"{k}={v}")


def coerce(raw):
    # Only plain decimal literals become numbers: float() would also accept
    # scientific notation, turning a digit-leading git SHA like "6963e24"
    # into 6.963e+27 in the results JSON.
    if re.fullmatch(r"-?\d+", raw):
        return int(raw)
    if re.fullmatch(r"-?(?:\d+\.\d*|\.\d+)", raw):
        return float(raw)
    return raw


def kv_pairs(args):
    return {k: coerce(v) for k, v in (a.split("=", 1) for a in args)}


def load_json(path, default):
    if os.path.exists(path):
        with open(path) as f:
            return json.load(f)
    return default


def dump_json(path, data):
    with open(path, "w") as f:
        json.dump(data, f, indent=2)
        f.write("\n")


def cmd_append(path, label, kvs):
    rows = load_json(path, [])
    rows.append({"label": label, **kv_pairs(kvs)})
    dump_json(path, rows)


def cmd_setobj(path, kvs):
    obj = load_json(path, {})
    obj.update(kv_pairs(kvs))
    dump_json(path, obj)


def cmd_embed(path, key, src):
    obj = load_json(path, {})
    with open(src) as f:
        obj[key] = json.load(f)
    dump_json(path, obj)


def cmd_merge(directory, out):
    merged = {}
    for name in sorted(os.listdir(directory)):
        if name.endswith(".json"):
            with open(os.path.join(directory, name)) as f:
                merged[name[: -len(".json")]] = json.load(f)
    dump_json(out, merged)


def duration_secs(s):
    """'30s' / '1m' / '1m30s' / bare seconds → float seconds."""
    total, num = 0.0, ""
    for ch in s.strip():
        if ch.isdigit() or ch == ".":
            num += ch
        elif ch in "hms" and num:
            total += float(num) * {"h": 3600, "m": 60, "s": 1}[ch]
            num = ""
    return total + (float(num) if num else 0.0)


def cmd_startup(hyperfine_json, out_json, duration):
    """Wrapper overhead from a short-duration hyperfine run.

    At a 1s test duration the perfscale wrapper's startup cost is a visible
    fraction of the wall time instead of noise on top of 30s. `vs native`
    subtracts the matching bare engine; `vs ideal` subtracts the configured
    test duration itself (startup + teardown of the whole stack).
    """
    with open(hyperfine_json) as f:
        results = json.load(f)["results"]
    ideal = duration_secs(duration)
    means = {r["command"]: r["mean"] for r in results}

    native_for = {
        "perfscale (k6)": "k6 (native)",
        "perfscale (locust)": "locust (native)",
        "perfscale (jmeter)": "jmeter (native)",
    }

    rows = []
    for r in results:
        name = r["command"]
        native = native_for.get(name)
        overhead_native = means[name] - means[native] if native in means else None
        rows.append({
            "label": name,
            "mean_s": round(r["mean"], 4),
            "stddev_s": round(r.get("stddev") or 0, 4),
            "overhead_vs_native_ms": (
                round(overhead_native * 1000, 1)
                if overhead_native is not None else None
            ),
            "overhead_vs_ideal_ms": round((r["mean"] - ideal) * 1000, 1),
        })

    dump_json(out_json, rows)
    for row in rows:
        vs_native = (
            f"{row['overhead_vs_native_ms']:+.1f} ms"
            if row["overhead_vs_native_ms"] is not None else "—"
        )
        print(
            f"| {row['label']} | {row['mean_s']:.3f} ± {row['stddev_s']:.3f} "
            f"| {vs_native} | {row['overhead_vs_ideal_ms']:+.1f} ms |"
        )


def cmd_criterion(criterion_dir, results_json, report_md):
    """Collect `cargo bench` (criterion) mean estimates.

    Reads target/criterion/<bench>/new/estimates.json, stores nanosecond
    means in the results file, and appends a human table to the report.
    """
    benches = {}
    for name in sorted(os.listdir(criterion_dir)):
        est = os.path.join(criterion_dir, name, "new", "estimates.json")
        if not os.path.exists(est):
            continue
        with open(est) as f:
            data = json.load(f)
        benches[name] = round(data["mean"]["point_estimate"], 1)  # ns

    obj = load_json(results_json, {})
    obj["criterion"] = benches
    dump_json(results_json, obj)

    def fmt(ns):
        if ns >= 1e6:
            return f"{ns / 1e6:.2f} ms"
        if ns >= 1e3:
            return f"{ns / 1e3:.2f} µs"
        return f"{ns:.0f} ns"

    with open(report_md, "a") as f:
        f.write("\n## Micro-benchmarks (criterion)\n\n")
        f.write("| Benchmark | Mean |\n|---|---:|\n")
        for name, ns in benches.items():
            f.write(f"| {name} | {fmt(ns)} |\n")


def main():
    cmd = sys.argv[1]
    if cmd == "parse":
        cmd_parse(sys.argv[2], sys.argv[3])
    elif cmd == "append":
        cmd_append(sys.argv[2], sys.argv[3], sys.argv[4:])
    elif cmd == "setobj":
        cmd_setobj(sys.argv[2], sys.argv[3:])
    elif cmd == "embed":
        cmd_embed(sys.argv[2], sys.argv[3], sys.argv[4])
    elif cmd == "merge":
        cmd_merge(sys.argv[2], sys.argv[3])
    elif cmd == "startup":
        cmd_startup(sys.argv[2], sys.argv[3], sys.argv[4])
    elif cmd == "criterion":
        cmd_criterion(sys.argv[2], sys.argv[3], sys.argv[4])
    elif cmd == "boundary":
        cmd_boundary(sys.argv[2], sys.argv[3], *sys.argv[4:7])
    elif cmd == "toprung":
        cmd_toprung(sys.argv[2], sys.argv[3])
    else:
        sys.exit(f"bench_metrics: unknown subcommand '{cmd}'")


if __name__ == "__main__":
    main()
