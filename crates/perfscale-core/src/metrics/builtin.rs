//! The built-in metric families, seeded into the registry before any
//! downstream registration: `http` (the request metrics every request-like
//! step feeds, plus the run-progress gauges) and `llm` (what `std/llm@v1`
//! emits — the step lives in core, so its defs live here too).

use super::registry::{MetricDef, MetricKind, MetricsFamily};
use super::store::Metrics;

/// The HTTP family: the `http_req_*` triple plus the run-progress gauges
/// that ride every during-run snapshot. Owns the summary's `http_req_*`
/// block — rendered here, after the generic lines, exactly where the
/// hardcoded runner block used to sit (the golden tests pin the bytes).
pub(crate) struct HttpFamily;

impl MetricsFamily for HttpFamily {
    fn family(&self) -> &'static str {
        "http"
    }

    fn defs(&self) -> &'static [MetricDef] {
        &[
            MetricDef {
                name: "http_req_duration",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Request duration, recorded by every request-like step",
            },
            MetricDef {
                name: "http_req_failed",
                kind: MetricKind::Rate,
                unit: "ratio",
                description: "Share of failed requests (failed/total)",
            },
            MetricDef {
                name: "http_reqs",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Total requests",
            },
            MetricDef {
                name: "perfscale_iterations_completed",
                kind: MetricKind::Gauge,
                unit: "count",
                description: "Iterations started since run start (during-run snapshots)",
            },
            MetricDef {
                name: "perfscale_vus",
                kind: MetricKind::Gauge,
                unit: "count",
                description: "Live VU count (configured count on fixed runs)",
            },
        ]
    }

    fn summary_lines(&self, store: &Metrics, wall_secs: f64) -> Vec<String> {
        if store.total == 0 {
            return Vec::new();
        }
        let h = &store.durations_micros;
        let pct = |q: f64| -> f64 { h.value_at_quantile(q) as f64 / 1000.0 };
        let rps = store.total as f64 / wall_secs.max(0.001);
        let err = store.failures as f64 / store.total as f64 * 100.0;
        vec![
            format!(
                "http_req_duration......: avg={avg:.2}ms p(50)={p50:.2}ms p(90)={p90:.2}ms p(95)={p95:.2}ms p(99)={p99:.2}ms min={min:.2}ms max={max:.2}ms",
                avg = h.mean() / 1000.0,
                p50 = pct(0.50),
                p90 = pct(0.90),
                p95 = pct(0.95),
                p99 = pct(0.99),
                min = h.min() as f64 / 1000.0,
                max = h.max() as f64 / 1000.0,
            ),
            format!("http_req_failed........: {err:.2}%"),
            format!("http_reqs..............: {total} {rps:.2}/s", total = store.total),
        ]
    }
}

/// The LLM family: what `std/llm@v1` reports. Owns the `[stats]` extras
/// (`llm_reqs`/`llm_tok_s`) — LLM steps never produce `HttpSample`s, so this
/// is the live signal on pure-LLM runs — and a one-line `llm....` digest
/// after the generic lines, so the TTFT / tok/s / token picture reads at a
/// glance without scanning the per-metric histograms.
pub(crate) struct LlmFamily;

impl MetricsFamily for LlmFamily {
    fn family(&self) -> &'static str {
        "llm"
    }

    fn defs(&self) -> &'static [MetricDef] {
        &[
            MetricDef {
                name: "llm_ttft_ms",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Time to first token",
            },
            MetricDef {
                name: "llm_tokens_per_sec",
                kind: MetricKind::Histogram,
                unit: "tok/s",
                description: "Completion throughput per request",
            },
            MetricDef {
                name: "llm_prompt_tokens",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Prompt tokens, summed across requests",
            },
            MetricDef {
                name: "llm_completion_tokens",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Completion tokens, summed across requests",
            },
            MetricDef {
                name: "llm_chunks",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Streamed chunks, summed across requests",
            },
        ]
    }

    fn stats_extras(&self, store: &Metrics) -> String {
        let mut out = match store.hists.get("llm_tokens_per_sec") {
            // Samples are stored in microseconds (ms * 1000) like every
            // custom histogram; tok/s means are read back in plain units.
            Some(tps) if !tps.is_empty() => {
                format!(
                    " llm_reqs={} llm_tok_s={:.1}",
                    tps.len(),
                    tps.mean() / 1000.0
                )
            }
            _ => String::new(),
        };
        // Cumulative TTFT p95 — the number an LLM SLO is usually written
        // against; absent on non-streamed runs.
        if let Some(ttft) = store.hists.get("llm_ttft_ms").filter(|h| !h.is_empty()) {
            let p95 = ttft.value_at_quantile(0.95) as f64 / 1000.0;
            out.push_str(&format!(" llm_ttft_p95={p95:.1}"));
        }
        out
    }

    fn summary_lines(&self, store: &Metrics, wall_secs: f64) -> Vec<String> {
        let ttft = store.hists.get("llm_ttft_ms").filter(|h| !h.is_empty());
        let tps = store
            .hists
            .get("llm_tokens_per_sec")
            .filter(|h| !h.is_empty());
        // One `_failed` sample per invocation that produced the histogram
        // sample — the larger of the two is the request count.
        let rate = |name: &str| store.rates.get(name).copied().unwrap_or((0, 0));
        let (reqs, failed) = [
            rate("llm_ttft_ms_failed"),
            rate("llm_tokens_per_sec_failed"),
        ]
        .into_iter()
        .max_by_key(|(total, _)| *total)
        .unwrap_or((0, 0));
        if reqs == 0 && ttft.is_none() && tps.is_none() {
            return Vec::new();
        }
        let q = |h: &hdrhistogram::Histogram<u64>, p: f64| h.value_at_quantile(p) as f64 / 1000.0;
        let mut line = format!(
            "llm....................: reqs={reqs} {rps:.2}/s failed={failed}",
            rps = reqs as f64 / wall_secs.max(0.001),
        );
        if let Some(h) = ttft {
            line.push_str(&format!(
                " ttft_p50={:.0}ms ttft_p95={:.0}ms",
                q(h, 0.50),
                q(h, 0.95)
            ));
        }
        if let Some(h) = tps {
            line.push_str(&format!(
                " tok_s_avg={:.1} tok_s_p50={:.1}",
                h.mean() / 1000.0,
                q(h, 0.50)
            ));
        }
        let tokens = |name: &str| store.counters.get(name).copied();
        if let (Some(i), Some(o)) = (tokens("llm_prompt_tokens"), tokens("llm_completion_tokens")) {
            line.push_str(&format!(" tokens_in={i:.0} tokens_out={o:.0}"));
        }
        vec![line]
    }
}

/// Engine self-observability (RFC 010 family for what the
/// `engine_metrics:` probe records — see [`super::engine`]). Rendering
/// stays generic: the lag histogram and the depth gauge need no
/// family-owned shapes.
pub(crate) struct EngineFamily;

impl MetricsFamily for EngineFamily {
    fn family(&self) -> &'static str {
        "engine"
    }

    fn defs(&self) -> &'static [MetricDef] {
        &[
            MetricDef {
                name: "engine_scheduler_lag_ms",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Tokio scheduler lag: probe wake-up delay (actual minus expected)",
            },
            MetricDef {
                name: "engine_log_channel_depth_max",
                kind: MetricKind::Gauge,
                unit: "lines",
                description: "Peak pending lines in the bounded run-log channel",
            },
            MetricDef {
                name: "engine_arrival_queue_wait_ms",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Arrival profile: scheduled-to-actual iteration start delay (coordinated omission)",
            },
            MetricDef {
                name: "engine_arrival_iteration_ms",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Arrival profile: queue wait + iteration body, measured from the scheduled start",
            },
            MetricDef {
                name: "dropped_iterations",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Arrival permits no worker could serve (pool saturated at arrival.max_vus)",
            },
            MetricDef {
                name: "engine_log_lines_dropped",
                kind: MetricKind::Counter,
                unit: "lines",
                description: "Per-step log lines dropped because the bounded run-log channel was full",
            },
        ]
    }
}

/// `std/pubsub@v1` metrics (emitted by the core step in `step/pubsub.rs` —

/// The DB family: what the `std/db-*` steps emit (connect, query,
/// transactions, TPC-A/B), including the classified `db_errors_*` split.
pub(crate) struct DbFamily;

impl MetricsFamily for DbFamily {
    fn family(&self) -> &'static str {
        "db"
    }

    fn defs(&self) -> &'static [MetricDef] {
        &[
            MetricDef {
                name: "db_connect_duration",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Connect + pool setup latency (std/db-connect@v1, success)",
            },
            MetricDef {
                name: "db_query_duration",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Query latency (std/db-query@v1, tx steps); includes the fresh connect in per-query mode",
            },
            MetricDef {
                name: "db_rows",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Rows returned, or rows affected when the statement returned none",
            },
            MetricDef {
                name: "db_errors",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed DB steps, total",
            },
            MetricDef {
                name: "db_errors_connection",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed DB steps: connection errors",
            },
            MetricDef {
                name: "db_errors_constraint",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed DB steps: constraint violations",
            },
            MetricDef {
                name: "db_errors_deadlock",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed DB steps: lock contention (SQLite BUSY/LOCKED, Postgres 40001/40P01, MySQL 1213)",
            },
            MetricDef {
                name: "db_errors_timeout",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed DB steps: timeouts",
            },
            MetricDef {
                name: "db_errors_other",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed DB steps: anything else",
            },
            MetricDef {
                name: "db_tpcab_transactions",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Committed TPC-A/B bank-debit transactions; its rate is TPS",
            },
            MetricDef {
                name: "db_tpcab_duration",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Whole TPC-A/B transaction latency, retries included",
            },
            MetricDef {
                name: "db_tpcab_init_duration",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "One-time TPC-A/B initialization latency",
            },
            MetricDef {
                name: "db_tpcab_errors",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed TPC-A/B transactions (after retries)",
            },
            MetricDef {
                name: "db_tpcab_retries",
                kind: MetricKind::Counter,
                unit: "count",
                description: "TPC-A/B lock-contention retries (max_retries, like pgbench --max-tries)",
            },
        ]
    }
}

/// the pro packages only ship the broker drivers, so the defs live here).
pub(crate) struct PubsubFamily;

impl MetricsFamily for PubsubFamily {
    fn family(&self) -> &'static str {
        "pubsub"
    }

    fn defs(&self) -> &'static [MetricDef] {
        &[
            MetricDef {
                name: "pubsub_msgs_published",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Messages accepted by the transport",
            },
            MetricDef {
                name: "pubsub_msgs_received",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Messages counted toward the subscribe expectation",
            },
            MetricDef {
                name: "pubsub_publish_ms",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Publish-call latency per message (nats, flush=message: the batch flush+ack folds into the last sample; flush=none: enqueue only)",
            },
            MetricDef {
                name: "pubsub_connect_ms",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "Broker connect time per exchange that opened a connection (scope=exchange: every exchange; scope=vu: first exchange of each VU)",
            },
            MetricDef {
                name: "pubsub_errors",
                kind: MetricKind::Counter,
                unit: "count",
                description: "Failed exchanges (connect/publish errors, subscribe shortfalls); 0 per success",
            },
            MetricDef {
                name: "pubsub_e2e_ms",
                kind: MetricKind::Histogram,
                unit: "ms",
                description: "End-to-end latency: publish-phase start to message receipt",
            },
        ]
    }
}

/// The reporter family (issue #12): the streaming reporters' own
/// delivery/drop counters. Names carry NO `_total` suffix — the exporters
/// add it like for every counter, so the shipped series are
/// `perfscale_report_dropped_series_total{reporter=…}` etc. The values never
/// touch the run's metrics store mid-run (they would feed back into the
/// stream); the fan-out injects them into snapshots, and the CLI folds them
/// into the end-of-run `report@v1` document.
pub(crate) struct ReportFamily;

impl MetricsFamily for ReportFamily {
    fn family(&self) -> &'static str {
        "report"
    }

    fn defs(&self) -> &'static [MetricDef] {
        &[
            MetricDef {
                name: "perfscale_report_dropped_series",
                kind: MetricKind::Counter,
                unit: "count",
                description:
                    "Series dropped by a streaming reporter's max_series cardinality guard",
            },
            MetricDef {
                name: "perfscale_report_dropped_snapshots",
                kind: MetricKind::Counter,
                unit: "count",
                description:
                    "Snapshots dropped by a streaming reporter's bounded queue (oldest first)",
            },
            MetricDef {
                name: "perfscale_report_errors",
                kind: MetricKind::Counter,
                unit: "count",
                description:
                    "Batches a streaming reporter dropped after exhausting retries or as poison",
            },
        ]
    }
}
