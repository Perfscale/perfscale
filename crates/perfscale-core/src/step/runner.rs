//! Native load runner — the VU loop and metrics heart of the engine.
//!
//! # Role in the pipeline
//!
//! [`run_native`] drives a whole run: one-time `before:` setup steps, the VU
//! loop, then `after:` teardown steps on every exit path (normal finish,
//! failed setup, interrupt). It returns a [`NativeRunOutcome`] carrying the
//! combined `std/thresholds@v1` gate result, which the CLI turns into the
//! process exit code. [`run_steps`] is the same thing without setup/teardown
//! or static variables.
//!
//! # The VU loop
//!
//! Three load profiles, resolved from the config by
//! [`crate::step::schedule::Schedule`]:
//!
//! - **fixed** (`vus` + `duration`): `config.vus` tokio tasks each repeat the
//!   step list until the duration expires.
//! - **ramping VUs** (`stages:`): a supervisor tracks the piecewise-linear
//!   target-VU curve, spawning VU tasks on the way up and flagging the newest
//!   ones to exit (at their next between-steps check) on the way down.
//! - **arrival-rate** (`arrival:`): a dispatcher emits iteration permits on a
//!   schedule inverted from the rate integral; a worker pool (growing lazily
//!   to `max_vus`) runs one iteration per permit. Saturated-pool permits are
//!   dropped into the `dropped_iterations` metric.
//!
//! One context (`step::context::Context`) per VU is seeded
//! once with the `before:` outputs (`${{ config.* }}`), static
//! `${{ vars.* }}`, the fail-closed file/process permissions, and the VU's
//! HTTP client shard — each VU keeps exactly one warm connection pool (see
//! the sharded clients in `step::actions`). Steps run strictly sequentially
//! via `step::actions::execute_action`, interpolating `${{ … }}` against the
//! context as they go. After every iteration the context's parked
//! connections are drained, so a Live Connection never outlives its
//! iteration (see `step::resources` and the `perfscale-connection` crate).
//!
//! # Metrics and summary
//!
//! Every step's timing and failure folds into the shared, internally
//! sharded [`ShardedMetrics`] store — fixed-size HDR histograms, not
//! per-request samples — which readers merge on demand and summarise at
//! the end in a k6-compatible text format so downstream parsers
//! (dashboards, `perfscale serve`) work the same for all three engines.
//! The first SIGINT/SIGTERM asks the VU loop to stop (it notices between
//! steps) and the run still proceeds through `after:` and the summary; a
//! second signal exits the process immediately.

use crate::rt::Instant;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::log_mask::SecretRegistry;
use crate::report::lifecycle::{ActionDetail, LifecycleBatch, LifecycleEvent};
use crate::report::MetricSnapshot;
use crate::runner::{LogLine, LogSource};
use crate::step::schedule::{lerp_segments, DispatchCursor, Schedule, Segment};
use crate::step::{
    actions::{execute_action, LogTag},
    context::Context,
    process::ProcessRegistry,
    RunConfig, Step,
};

impl From<LogTag> for LogSource {
    fn from(t: LogTag) -> Self {
        match t {
            LogTag::Out | LogTag::User => LogSource::Stdout,
            LogTag::Err => LogSource::Stderr,
            LogTag::Sys => LogSource::System,
        }
    }
}

// ---------------------------------------------------------------------------
// Shared metrics
// ---------------------------------------------------------------------------

// The store lives in the metrics module (RFC 010); re-exported so the
// historical `step::runner::Metrics` path keeps working (benches, contexts,
// thresholds). The run shares the sharded wrapper across VUs.
pub use crate::metrics::{Metrics, ShardedMetrics};

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// What a native run concluded, beyond the streamed log lines.
#[derive(Debug, Default)]
pub struct NativeRunOutcome {
    /// Combined result of every `std/thresholds@v1` gate that ran in
    /// `after:` — `None` when the config had no thresholds step.
    pub thresholds: Option<crate::step::thresholds::ThresholdsSummary>,
    /// Fatal load-profile error (a broken `stages:`/`arrival:` block): the
    /// load never started. Maps to a non-zero exit code, like a failed
    /// thresholds gate.
    pub config_error: Option<String>,
}

impl NativeRunOutcome {
    /// True when a thresholds gate evaluated to `fail` — the CLI turns this
    /// into a non-zero exit code for CI.
    pub fn thresholds_failed(&self) -> bool {
        self.thresholds.as_ref().is_some_and(|t| t.status == "fail")
    }

    /// True when the run should exit non-zero: a violated `fail` gate or a
    /// fatal load-configuration error.
    pub fn failed(&self) -> bool {
        self.thresholds_failed() || self.config_error.is_some()
    }
}

/// Execute `steps` under `config` load and stream [`LogLine`]s through `tx`.
///
/// Returns once the configured duration has elapsed and all VUs have finished
/// their current iteration.
///
/// With `quiet`, per-iteration success output (request lines, sleep markers,
/// passing checks) is dropped at the source — not just filtered at print time
/// — so a busy loop skips the formatting and channel traffic too. Errors,
/// failing checks, and the final metric summary always come through.
///
/// This is the no-setup entry point: equivalent to [`run_native`] with no
/// `before`/`after` steps and no static variables. Kept for callers (and
/// tests) that only have a step list and a run config.
pub async fn run_steps(
    steps: Vec<Step>,
    config: RunConfig,
    quiet: bool,
    tx: mpsc::Sender<LogLine>,
) {
    run_native(
        steps,
        Vec::new(),
        Vec::new(),
        config,
        Map::new(),
        Map::new(),
        Vec::new(),
        quiet,
        tx,
        None,
    )
    .await;
}

/// Execute a native test with optional one-time `before` setup and `after`
/// teardown, plus static `variables` and shared mutable `shared_variables`.
///
/// `before` steps run once, in order, before any VU is spawned. Each step's
/// `outputs` is collected into a `config` object exposed to every test step as
/// `${{ config.<name>.<field> }}`; `variables` is exposed as `${{ vars.* }}`.
/// If any setup step fails, the run aborts before spawning VUs — a broken
/// setup would make every iteration fail identically, so failing fast is
/// clearer than a wall of downstream errors.
///
/// `shared_variables` declares the names `std/set_shared_variable@v1` /
/// `std/get_shared_variable@v1` steps may use (name → initial value, type
/// inferred from it). Declarations are validated against every step and
/// seeded into the shared store before anything runs — an undeclared name or
/// an op/type mismatch is a configuration error, not a mid-run surprise.
///
/// `after` steps run once on every exit path — normal finish, failed
/// `before`, or interrupted run — best-effort: a failing teardown step is
/// logged but does not abort the rest. After them, any managed child
/// processes still alive are stopped automatically.
///
/// The first SIGINT/SIGTERM asks the VU loop to stop (it notices between
/// steps) and the run proceeds through the usual teardown; a second signal
/// exits the process immediately.
///
/// Frozen run settings handed to every library call as
/// `CallCtx.settings_json` (RFC 005 settings). Built once at run start —
/// the string is identical for every VU, iteration, and call of the run.
///
/// Shape: `{"vus", "duration_ms", "seed", "stages", "arrival", "variables",
/// "extensions"}`.
/// `vus`/`duration_ms` describe only the fixed load profile; staged and
/// arrival-rate runs leave them null and carry the profile in
/// `stages`/`arrival` as declared, with durations normalized to
/// milliseconds. `variables` are the config's `variables:` with `${{ env.* }}`
/// resolved through the same interpolation steps use — which also records
/// every resolved env value into `secrets`, so the values libraries now
/// receive stay masked in the run log.
fn build_library_settings(config: &RunConfig, vars: &Value, secrets: &SecretRegistry) -> Arc<str> {
    let staged = !config.stages.is_empty() || config.arrival.is_some();
    let (vus, duration_ms, stages, arrival) = if staged {
        let stages = if config.stages.is_empty() {
            Value::Null
        } else {
            Value::Array(
                config
                    .stages
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "duration_ms": super::parse_duration_ms(&s.duration),
                            "target": s.target,
                        })
                    })
                    .collect(),
            )
        };
        let arrival = match &config.arrival {
            None => Value::Null,
            Some(a) => serde_json::json!({
                "max_vus": a.max_vus,
                "pre_allocated_vus": a.pre_allocated_vus,
                "stages": a.stages.iter().map(|s| serde_json::json!({
                    "duration_ms": super::parse_duration_ms(&s.duration),
                    "rate": s.rate,
                })).collect::<Vec<_>>(),
            }),
        };
        (Value::Null, Value::Null, stages, arrival)
    } else {
        (
            Value::from(config.vus),
            Value::from(super::parse_duration_ms(&config.duration)),
            Value::Null,
            Value::Null,
        )
    };

    let mut scratch = Context::new();
    scratch.secrets = secrets.clone();
    let variables = match vars {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), scratch.interpolate_value(v)))
                .collect(),
        ),
        other => other.clone(),
    };

    let settings = serde_json::json!({
        "vus": vus,
        "duration_ms": duration_ms,
        "seed": config.seed,
        "stages": stages,
        "arrival": arrival,
        "variables": variables,
        // Library-claimed config extension blocks (issue #10), already
        // validated against the claiming libraries' schemas at run start.
        "extensions": config.config_extensions,
    });
    Arc::from(settings.to_string())
}

#[cfg(feature = "wasm-libs")]
type LifecycleSink = crate::report::lifecycle_wasm::LifecycleSink;
#[cfg(not(feature = "wasm-libs"))]
#[derive(Clone)]
struct LifecycleSink;

#[cfg(not(feature = "wasm-libs"))]
impl LifecycleSink {
    fn disabled() -> Self {
        Self
    }

    fn is_enabled(&self) -> bool {
        false
    }

    fn batch(&self, _vu_id: u32) -> LifecycleBatch {
        LifecycleBatch::new(0, false)
    }

    fn emit(&self, _event: LifecycleEvent) {}

    fn emit_batch(&self, _batch: LifecycleBatch) {}
}

fn lifecycle_sink(
    run_id: &str,
    config: &RunConfig,
    steps: &[Step],
    before: &[Step],
    after: &[Step],
) -> LifecycleSink {
    #[cfg(feature = "wasm-libs")]
    {
        let Some(report) = &config.report else {
            return LifecycleSink::disabled();
        };
        eprintln!("runner diagnostic: lifecycle config serialization");
        let configuration = serde_json::to_value(config).unwrap_or(Value::Null);
        eprintln!("runner diagnostic: lifecycle scenario serialization");
        let scenario = serde_json::json!({
            "steps": steps,
            "before": before,
            "after": after,
        });
        crate::report::lifecycle_wasm::start_run(run_id, report, configuration, scenario)
            .unwrap_or_else(|error| {
                eprintln!("[report] failed to start lifecycle reporter: {error}");
                LifecycleSink::disabled()
            })
    }
    #[cfg(not(feature = "wasm-libs"))]
    {
        let _ = (run_id, config, steps, before, after);
        LifecycleSink::disabled()
    }
}

macro_rules! lifecycle_event {
    ($sink:expr, $event:expr $(,)?) => {
        if $sink.is_enabled() {
            $sink.emit($event);
        }
    };
}

/// Returns a [`NativeRunOutcome`]: the combined `std/thresholds@v1` gate
/// result, so the caller (CLI) can exit non-zero when a `severity: fail`
/// gate was violated.
///
/// When `config.report.during_run` is set and `metrics_tx` is `Some`, a
/// snapshot pump sends a cumulative [`MetricSnapshot`] over the channel every
/// `report.interval_ms` while the VUs run (try_send only — a stalled consumer
/// never backpressures the VU loop). Every snapshot also carries the
/// run-progress gauges (`iterations_completed`, `vus`), so even a run whose
/// steps record no samples yet — e.g. a pure-LLM run mid-request — streams a
/// non-empty batch every interval. With `gpu.enabled` on, each snapshot
/// also carries the GPU gauge samples taken since the previous one. The
/// channel's receiver is typically driven by a
/// [`crate::report::DuringRunShipper`]. With no `report` block (or
/// `during_run: false`) no task is spawned and the channel stays silent.
// The argument list mirrors the config file's sections; bundling them into an
// options struct would just rename the same count.
#[allow(clippy::too_many_arguments)]
pub async fn run_native(
    steps: Vec<Step>,
    before: Vec<Step>,
    after: Vec<Step>,
    config: RunConfig,
    variables: Map<String, Value>,
    shared_variables: Map<String, Value>,
    libraries: Vec<crate::library::LibraryRef>,
    quiet: bool,
    tx: mpsc::Sender<LogLine>,
    metrics_tx: Option<mpsc::Sender<MetricSnapshot>>,
) -> NativeRunOutcome {
    // Run identity for `report@v1` (issue #9): an engine-generated run id
    // and the run-start timestamp, fixed before any VU spawns.
    // A trusted embedder (perfscaled) may pin the controlplane-issued run
    // id so every worker of a logical run shares it; standalone runs keep
    // the generated UUID. Never settable from YAML (`serde(skip)`).
    eprintln!("runner diagnostic: entered");
    let run_id = config
        .run_id_override
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let started_ms = crate::rt::SystemTime::now()
        .duration_since(crate::rt::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let started_at = crate::summary::iso8601_utc(started_ms.div_euclid(1000) as u64);

    let vars = if variables.is_empty() {
        Value::Null
    } else {
        Value::Object(variables)
    };
    // Resolved `${{ inputs.* }}` values (issue #11) — the CLI resolves them
    // (`-i` > env file > default) before the run; Null when undeclared.
    let inputs = crate::inputs::inputs_namespace(&config.input_values);

    // Managed child processes live for the whole run — whether they were
    // spawned in `before`, a test step or `after`, everything still alive at
    // the end is stopped via `shutdown_all` on every exit path.
    let registry = Arc::new(ProcessRegistry::new());

    // One secret registry per run: every context (`before`, VUs, `after`)
    // shares it, and every line sent to the run log is masked against it —
    // a resolved `${{ env.NAME }}` value must never appear in the log.
    let secrets = SecretRegistry::new();

    // Step labels (issue #12) interpolate once, before the run —
    // `${{ inputs.* }}` and `${{ env.* }}` resolve here, so the VU loop
    // records against constant label sets.
    let mut label_scratch = Context::new();
    label_scratch.secrets = secrets.clone();
    label_scratch.set_shared("inputs", Arc::new(inputs.clone()));
    let mut steps = steps;
    let mut before = before;
    let mut after = after;
    for step in steps.iter_mut().chain(&mut before).chain(&mut after) {
        if let Some(labels) = &mut step.labels {
            for v in labels.values_mut() {
                *v = label_scratch.interpolate(v);
            }
        }
    }

    // Report config errors (unknown reporter, missing destination) are
    // fail-fast — before any setup step runs, like the library checks below.
    // The reserved engine labels (`run_id`, `worker`) can never be user-set
    // at any level (run, reporter, step) — same fail-fast contract.
    {
        let check = match &config.report {
            Some(report) => crate::report::validate_reporters(&report.reporters)
                .and_then(|()| crate::report::validate_labels(&report.labels, "report.labels")),
            None => Ok(()),
        };
        let check = check.and_then(|()| {
            for step in steps.iter().chain(&before).chain(&after) {
                if let Some(labels) = &step.labels {
                    let map: Map<String, Value> = labels
                        .iter()
                        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                        .collect();
                    crate::report::validate_labels(
                        &map,
                        &format!(
                            "step '{}'",
                            step.name.as_deref().unwrap_or(step.action.as_str())
                        ),
                    )?;
                }
            }
            Ok(())
        });
        if let Err(msg) = check {
            emit(
                &tx,
                LogSource::Stderr,
                &format!("invalid report configuration: {msg}"),
                &secrets,
            )
            .await;
            registry.shutdown_all().await;
            emit(
                &tx,
                LogSource::System,
                "Done — configuration error",
                &secrets,
            )
            .await;
            return NativeRunOutcome {
                config_error: Some(msg),
                ..NativeRunOutcome::default()
            };
        }
    }

    eprintln!("runner diagnostic: reporters validated");
    // Library declarations are validated before anything runs (RFC 005):
    // unknown refs, capability grants without `allow_library_capabilities`,
    // and alias collisions are configuration errors, not mid-run surprises.
    let library_set = match crate::library::validate_libraries_with_policy(
        &libraries,
        config.allow_library_capabilities,
        config.allow_process_actions,
        config.fs_root.as_deref(),
    ) {
        Ok(v) if v.is_empty() => None,
        Ok(v) => Some(Arc::new(crate::library::LibrarySet { libraries: v })),
        Err(msg) => {
            emit(
                &tx,
                LogSource::Stderr,
                &format!("invalid library configuration: {msg}"),
                &secrets,
            )
            .await;
            registry.shutdown_all().await;
            emit(
                &tx,
                LogSource::System,
                "Done — configuration error",
                &secrets,
            )
            .await;
            return NativeRunOutcome {
                config_error: Some(msg),
                ..NativeRunOutcome::default()
            };
        }
    };

    // Config extension blocks (issue #10): the config document's unknown
    // top-level keys must be claimed by a loaded library and satisfy its
    // schema — fail-fast, before anything runs.
    let mut config = config;
    if let Some(set) = &library_set {
        match crate::library::validate_config_extensions(&config.config_extensions, &set.libraries)
        {
            Ok(validated) => config.config_extensions = validated,
            Err(msg) => {
                emit(
                    &tx,
                    LogSource::Stderr,
                    &format!("invalid configuration: {msg}"),
                    &secrets,
                )
                .await;
                registry.shutdown_all().await;
                emit(
                    &tx,
                    LogSource::System,
                    "Done — configuration error",
                    &secrets,
                )
                .await;
                return NativeRunOutcome {
                    config_error: Some(msg),
                    ..NativeRunOutcome::default()
                };
            }
        }
    } else if !config.config_extensions.is_empty() {
        // Extensions with no libraries loaded: every key is unknown.
        let msg = crate::library::validate_config_extensions(&config.config_extensions, &[])
            .expect_err("extensions with no libraries always fail");
        emit(
            &tx,
            LogSource::Stderr,
            &format!("invalid configuration: {msg}"),
            &secrets,
        )
        .await;
        registry.shutdown_all().await;
        emit(
            &tx,
            LogSource::System,
            "Done — configuration error",
            &secrets,
        )
        .await;
        return NativeRunOutcome {
            config_error: Some(msg),
            ..NativeRunOutcome::default()
        };
    }

    // Run settings handed to every library call as `CallCtx.settings_json`
    // (RFC 005): built once here, frozen for the whole run. After the
    // library resolution above — it carries the validated extension blocks.
    let settings_json = build_library_settings(&config, &vars, &secrets);

    // Run-scoped per-library metrics recorder (RFC 005): every generator
    // minted by any context of the run counts and times its library calls
    // into this; the run summary reports it as the `libraries:` section.
    let library_metrics = library_set.as_ref().map(|set| {
        Arc::new(crate::library::LibraryMetrics::new(
            set.libraries.iter().map(|l| l.alias.clone()),
        ))
    });

    // Shared-variable declarations are validated and seeded before anything
    // runs — a step referencing an undeclared name or an op incompatible with
    // the declared type is a configuration error, not a mid-run surprise.
    let shared_setup = match super::shared_variable::validate_shared_variable_usage(
        &before,
        &steps,
        &after,
        &shared_variables,
    ) {
        Ok(()) => super::shared_variable::seed_shared_variables(&shared_variables)
            .await
            .map_err(|msg| format!("failed to seed shared variables: {msg}")),
        Err(msg) => Err(msg),
    };
    if let Err(msg) = shared_setup {
        emit(
            &tx,
            LogSource::Stderr,
            &format!("invalid shared variable configuration: {msg}"),
            &secrets,
        )
        .await;
        registry.shutdown_all().await;
        emit(
            &tx,
            LogSource::System,
            "Done — configuration error",
            &secrets,
        )
        .await;
        return NativeRunOutcome {
            config_error: Some(msg),
            ..NativeRunOutcome::default()
        };
    }

    eprintln!("runner diagnostic: shared variables ready");
    // `abort_on_fail` / `http_debug` on `after:` thresholds steps: the
    // combination rules are configuration errors, not mid-run surprises —
    // fail before any setup runs, like the report/library checks above.
    if let Err(msg) = super::thresholds::validate_abort_gates(&steps, &before, &after) {
        emit(
            &tx,
            LogSource::Stderr,
            &format!("invalid abort gate configuration: {msg}"),
            &secrets,
        )
        .await;
        registry.shutdown_all().await;
        emit(
            &tx,
            LogSource::System,
            "Done — configuration error",
            &secrets,
        )
        .await;
        return NativeRunOutcome {
            config_error: Some(msg),
            ..NativeRunOutcome::default()
        };
    }

    // Created up front (not after setup) so `after:` thresholds steps get a
    // metrics handle on every exit path — including a failed `before`, where
    // it is simply empty. Internally sharded: every VU's step fold lands on
    // its worker thread's home shard, and readers merge on demand.
    let metrics = Arc::new(ShardedMetrics::default());

    // First SIGINT/SIGTERM flips this flag (soft stop); a second one exits
    // the process outright. The handler task is aborted when the run ends.
    let stop = Arc::new(AtomicBool::new(false));
    let interrupt_handler = spawn_interrupt_handler(Arc::clone(&stop), tx.clone(), secrets.clone());

    let after_shared = AfterShared {
        registry: Arc::clone(&registry),
        metrics: Arc::clone(&metrics),
        secrets: secrets.clone(),
        libraries: library_set.clone(),
        library_metrics: library_metrics.clone(),
        settings_json: settings_json.clone(),
    };

    // Resolve the load profile up front: a broken `stages:`/`arrival:` block
    // must fail before any setup runs, not mid-run.
    let schedule = match config.resolve_schedule() {
        Ok(s) => s,
        Err(msg) => {
            emit(
                &tx,
                LogSource::Stderr,
                &format!("invalid load configuration: {msg}"),
                &secrets,
            )
            .await;
            registry.shutdown_all().await;
            emit(
                &tx,
                LogSource::System,
                "Done — configuration error",
                &secrets,
            )
            .await;
            interrupt_handler.abort();
            return NativeRunOutcome {
                config_error: Some(msg),
                ..NativeRunOutcome::default()
            };
        }
    };

    eprintln!("runner diagnostic: schedule resolved");
    // --- One-time setup ---
    let lifecycle = lifecycle_sink(&run_id, &config, &steps, &before, &after);
    if !before.is_empty() {
        lifecycle_event!(
            &lifecycle,
            LifecycleEvent::json("onBefore", serde_json::json!({"run_id": run_id})),
        );
    }
    let config_seed = match run_before(
        &before,
        &vars,
        &inputs,
        &config,
        &registry,
        &secrets,
        &library_set,
        &library_metrics,
        &settings_json,
        quiet,
        &tx,
        &lifecycle,
    )
    .await
    {
        Ok(v) => v,
        Err(msg) => {
            lifecycle_event!(
                &lifecycle,
                LifecycleEvent::json(
                    "onError",
                    serde_json::json!({
                        "run_id": run_id,
                        "phase": "before",
                        "error": msg,
                    }),
                ),
            );
            emit(
                &tx,
                LogSource::Stderr,
                &format!("Setup failed, aborting run: {msg}"),
                &secrets,
            )
            .await;
            // Teardown still runs: a `before` step may have started a process
            // (or grabbed anything else `after` exists to clean up) before
            // the one that failed.
            if !after.is_empty() {
                lifecycle_event!(
                    &lifecycle,
                    LifecycleEvent::json("onAfter", serde_json::json!({"run_id": run_id}))
                );
            }
            run_after(
                &after,
                &Value::Null,
                &vars,
                &inputs,
                &config,
                &after_shared,
                quiet,
                &tx,
                &lifecycle,
            )
            .await;
            registry.shutdown_all().await;
            emit(&tx, LogSource::System, "Done — setup error", &secrets).await;
            interrupt_handler.abort();
            return NativeRunOutcome::default();
        }
    };

    eprintln!("runner diagnostic: before complete");
    let iter_count = Arc::new(AtomicU64::new(0));
    let started = Instant::now();

    let steps = Arc::new(steps);
    // Declaration order for the report@v1 `steps` section.
    let report_steps = Arc::clone(&steps);
    // Shared, immutable across VUs — cloned into each VU's context once.
    let config_seed = Arc::new(config_seed);
    let vars = Arc::new(vars);
    let inputs = Arc::new(inputs);

    // k6-style mid-run threshold abort: the `after:` gates marked
    // `abort_on_fail: true` are monitored against the live metrics while the
    // VUs run. Params interpolate once here (post-setup `config`, `vars`,
    // `inputs`); the final `after:` step re-evaluates everything and stays
    // the single recorded gate result — the monitor never records.
    let abort_gates = {
        let mut scratch = Context::new();
        scratch.secrets = secrets.clone();
        if !vars.is_null() {
            scratch.set("vars", (*vars).clone());
        }
        if !inputs.is_null() {
            scratch.set("inputs", (*inputs).clone());
        }
        if !config_seed.is_null() {
            scratch.set("config", (*config_seed).clone());
        }
        super::thresholds::collect_abort_gates(&after, |step| {
            scratch.interpolate_value(&step_params(step))
        })
    };
    // `http_debug: error` on any abort gate turns on failed-request/check
    // diagnostics for the whole VU phase.
    let http_debug_errors = abort_gates.iter().any(|g| g.http_debug_errors);
    let abort_monitor = if abort_gates.is_empty() {
        None
    } else {
        Some(spawn_abort_monitor(
            abort_gates,
            Arc::clone(&metrics),
            Arc::clone(&stop),
            tx.clone(),
            secrets.clone(),
        ))
    };

    // Staged/arrival runs track the live-VU gauge so the summary and the
    // [stats] reporter can report the *observed* concurrency; fixed runs skip
    // the atomics entirely.
    let active_vus = match &schedule {
        Schedule::Fixed { .. } => None,
        _ => Some(Arc::new(AtomicU64::new(0))),
    };
    let test_reads_last = steps_read_last(&steps);
    static RUN_EPOCH: AtomicU64 = AtomicU64::new(1);
    let shared = VuShared {
        steps,
        run_epoch: RUN_EPOCH.fetch_add(1, Ordering::Relaxed),
        test_reads_last,
        metrics: Arc::clone(&metrics),
        iter_count: Arc::clone(&iter_count),
        config_seed: Arc::clone(&config_seed),
        vars: Arc::clone(&vars),
        inputs: Arc::clone(&inputs),
        fs_root: config.fs_root.clone(),
        allow_file_actions: config.allow_file_actions,
        allow_process_actions: config.allow_process_actions,
        max_response_body_bytes: config.max_response_body_bytes,
        keep_response_body: config.keep_response_body,
        libraries: library_set.clone(),
        library_metrics: library_metrics.clone(),
        run_seed: config.seed,
        settings_json: settings_json.clone(),
        webrtc: config.webrtc.clone(),
        processes: Arc::clone(&registry),
        secrets: secrets.clone(),
        stop: Arc::clone(&stop),
        quiet,
        tx: tx.clone(),
        lifecycle: lifecycle.clone(),
        active_vus,
        http_debug_errors,
    };

    // Periodic [stats] reporter: one machine-readable line every 5s while the
    // VUs run, so downstream consumers can chart latency/throughput over time.
    // Staged/arrival runs append the current live-VU count (`vus=N`) — fixed
    // runs keep the exact historical format (downstream parsers depend on it).
    let reporter = {
        let metrics = Arc::clone(&metrics);
        let iter_count = Arc::clone(&iter_count);
        let gauge = shared.active_vus.clone();
        let tx = tx.clone();
        let secrets = secrets.clone();
        crate::rt::spawn(async move {
            const INTERVAL_SECS: u64 = 5;
            let mut interval = crate::rt::time::interval(Duration::from_secs(INTERVAL_SECS));
            interval.tick().await; // consume the immediate first tick
            let mut prev_total: u64 = 0;
            loop {
                interval.tick().await;
                let ts_ms = crate::rt::SystemTime::now()
                    .duration_since(crate::rt::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let iters = iter_count.load(Ordering::Relaxed);
                let line = {
                    let m = metrics.merged();
                    let total = m.total_requests();
                    let mut line =
                        m.stats_line(ts_ms, total - prev_total, INTERVAL_SECS as f64, iters);
                    prev_total = total;
                    if let Some(gauge) = &gauge {
                        line.push_str(&format!(" vus={}", gauge.load(Ordering::Relaxed)));
                    }
                    line
                };
                emit(&tx, LogSource::Stdout, &line, &secrets).await;
            }
        })
    };

    // GPU sampler: spans exactly the VU phase, so utilization/VRAM/temp/power
    // line up with the load on the [stats] timeline. Best-effort — a missing
    // GPU/tool warns once and the run continues without GPU metrics. Started
    // before the snapshot pump so the pump can drain its live buffer.
    let gpu_session = crate::gpu::start(config.gpu.as_deref(), &tx).await;

    // Engine self-observability probe (`engine_metrics:`): scheduler lag and
    // log-channel depth, recorded into the same metrics store while the VUs
    // run. None unless enabled — a regular run spawns nothing.
    let engine_probe = crate::metrics::engine::start(
        config.engine_metrics.as_deref(),
        Arc::clone(&metrics),
        tx.clone(),
    );

    // Family background samplers (RFC 010): metrics produced between steps
    // (e.g. periodic WebRTC getStats polling in pro builds) start here, at
    // the top of the VU phase. Built-in families register no samplers.
    let sampler_ctx = crate::metrics::SamplerContext {
        metrics: Arc::clone(&metrics),
        stop: Arc::clone(&stop),
    };
    for family in crate::metrics::families() {
        family.start_samplers(&sampler_ctx);
    }

    eprintln!("runner diagnostic: VU phase starts");
    // During-run metrics streaming: one cumulative snapshot every
    // `report.interval_ms` for the reporter fan-out at the other end of
    // `metrics_tx`. Independent of the 5s [stats] reporter; spans the VU
    // phase like it and is aborted next to it. The sender and identity are
    // retained for the terminal cumulative snapshot sent before the channel
    // closes (the reporters' final flush must land the last values).
    let mut stream_sender = None;
    let metrics_stream = match (&config.report, metrics_tx) {
        (Some(report), Some(snap_tx)) if report.during_run => {
            // Surface it in the run log: the controlplane task log is the
            // only place an operator can see what the agent decided to do.
            emit(
                &tx,
                LogSource::System,
                &format!(
                    "during-run metrics: snapshots every {}ms (batch ≤ {}, gates: cpu {}%, ram {}%, disk {}%, network {} Mbps)",
                    report.interval().as_millis(),
                    report.batch_size,
                    report.max_cpu_percent,
                    report.max_ram_percent,
                    report.max_disk_percent,
                    report.max_network_mbps,
                ),
                &secrets,
            )
            .await;
            // Run-level labels resolve once, before the run (`${{ inputs.* }}`
            // / `${{ env.* }}`), and ride every snapshot for the reporters.
            let mut scratch = Context::new();
            scratch.secrets = secrets.clone();
            scratch.set_shared("inputs", Arc::clone(&inputs));
            let run_labels: Map<String, Value> = report
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), scratch.interpolate_value(v)))
                .collect();
            let identity = StreamIdentity {
                run_id: run_id.clone(),
                started_ms,
                labels: run_labels,
            };
            stream_sender = Some((snap_tx.clone(), identity.clone()));
            Some(spawn_metrics_stream(
                Arc::clone(&metrics),
                snap_tx,
                report.interval(),
                gpu_session.as_ref().map(|s| s.buffer()),
                StreamProgress {
                    iterations: Arc::clone(&iter_count),
                    active_vus: shared.active_vus.clone(),
                    fixed_vus: match &schedule {
                        Schedule::Fixed { vus, .. } => *vus as u64,
                        _ => 0,
                    },
                },
                identity,
            ))
        }
        _ => None,
    };

    let summary_shape = match &schedule {
        Schedule::Fixed { vus, duration_ms } => {
            let (vus, duration_ms) = (*vus, *duration_ms);
            let deadline = started + Duration::from_millis(duration_ms);
            // Keep the historical "(30s)" shape for whole-second runs; show
            // milliseconds when the duration is sub-second.
            let dur = if duration_ms % 1000 == 0 {
                format!("{}s", duration_ms / 1000)
            } else {
                format!("{duration_ms}ms")
            };
            emit(
                &tx,
                LogSource::System,
                &format!(
                    "Starting {vus} VU{} for {} ({dur})",
                    if vus == 1 { "" } else { "s" },
                    config.duration
                ),
                &secrets,
            )
            .await;
            let mut handles = Vec::with_capacity(vus as usize);
            for vu_id in 1..=vus {
                handles.push(spawn_vu(vu_id, &shared, deadline, None));
            }
            for h in handles {
                let _ = h.await;
            }
            SummaryShape::Fixed(vus)
        }
        Schedule::RampingVus { segments } => {
            SummaryShape::Observed(supervise_ramping(&shared, segments, started, &tx).await)
        }
        Schedule::ArrivalRate {
            segments,
            max_vus,
            pre_allocated_vus,
            co_correct,
        } => SummaryShape::Observed(
            supervise_arrival(
                &shared,
                segments,
                *max_vus,
                *pre_allocated_vus,
                *co_correct,
                started,
                &tx,
            )
            .await,
        ),
    };
    reporter.abort();
    // The abort monitor's watch ends with the VU phase: it must never fire
    // during `after:` teardown (the final gate evaluation belongs to the
    // `after` step itself, which records the run's single gate result).
    if let Some(monitor) = abort_monitor {
        monitor.abort();
    }
    // The engine probe stops with the reporter — the summary reads the
    // store right after, and no probe write may interleave with that read.
    if let Some(probe) = engine_probe {
        probe.abort();
    }
    // Stopping the pump ends the tick stream; before the sender is dropped
    // (closing the channel for the reporters' final flush), one terminal
    // cumulative snapshot carries the final values every reporter must land.
    if let Some(task) = metrics_stream {
        task.abort();
        if let Some((snap_tx, identity)) = stream_sender {
            let mut snap = build_snapshot(
                &metrics.merged(),
                &identity,
                progress_snapshot(&iter_count, &shared.active_vus, &schedule),
                Vec::new(),
            );
            snap.terminal = true;
            // Bounded: a jammed channel must not hold run teardown hostage —
            // the reporters' final flush delivers what arrived in time.
            let _ = crate::rt::time::timeout(Duration::from_secs(2), snap_tx.send(snap)).await;
        }
    }
    let gpu_summary = gpu_session.and_then(|s| s.stop());

    eprintln!("runner diagnostic: VU phase complete");
    // Teardown on every non-setup-failure path: `after` steps (best-effort),
    // then stop whatever managed processes are still alive.
    if !after.is_empty() {
        lifecycle_event!(
            &lifecycle,
            LifecycleEvent::json("onAfter", serde_json::json!({"run_id": run_id}))
        );
    }
    run_after(
        &after,
        &config_seed,
        &vars,
        &inputs,
        &config,
        &after_shared,
        quiet,
        &tx,
        &lifecycle,
    )
    .await;
    eprintln!("runner diagnostic: after complete");
    registry.shutdown_all().await;

    let wall_secs = started.elapsed().as_secs_f64();
    let total_iters = iter_count.load(Ordering::Relaxed);
    let (lines, thresholds) = {
        let m = metrics.merged();
        let lines = match summary_shape {
            SummaryShape::Fixed(vus) => m.summary_lines(wall_secs, total_iters, vus),
            SummaryShape::Observed((last, min_vus, max_vus)) => {
                m.summary_lines_observed(wall_secs, total_iters, last, min_vus, max_vus)
            }
        };
        (lines, m.thresholds_summary())
    };
    for line in &lines {
        emit(&tx, LogSource::Stdout, line, &secrets).await;
    }
    // Machine-readable gate result for the run summary JSON / CI: one line,
    // consumed like the other summary lines downstream.
    if let Some(ref t) = thresholds {
        if t.status == "fail" {
            lifecycle_event!(
                &lifecycle,
                LifecycleEvent::json(
                    "onError",
                    serde_json::json!({
                        "phase": "thresholds",
                        "error": t,
                    }),
                ),
            );
        }
        emit(
            &tx,
            LogSource::Stdout,
            &format!(
                "thresholds: {}",
                serde_json::to_string(t).expect("thresholds summary is always serializable")
            ),
            &secrets,
        )
        .await;
    }
    // GPU block, when the run collected it: a compact human-readable
    // device/aggregate view, then the machine-readable `gpu: {...}` line
    // (timeseries included) — consumed like the thresholds line downstream.
    if let Some(ref g) = gpu_summary {
        for line in g.console_lines() {
            emit(&tx, LogSource::Stdout, &line, &secrets).await;
        }
        emit(
            &tx,
            LogSource::Stdout,
            &format!(
                "gpu: {}",
                serde_json::to_string(g).expect("gpu summary is always serializable")
            ),
            &secrets,
        )
        .await;
    }
    // Per-library metrics (RFC 005), when the run declared libraries and any
    // call happened: one machine-readable `libraries: {...}` line, consumed
    // like the thresholds/gpu lines downstream. No calls → no line, so
    // non-library runs stay byte-identical to before.
    if let Some(lm) = &library_metrics {
        if let Some(summary) = lm.summary() {
            emit(
                &tx,
                LogSource::Stdout,
                &format!(
                    "libraries: {}",
                    serde_json::to_string(&summary)
                        .expect("library summary is always serializable")
                ),
                &secrets,
            )
            .await;
        }
    }
    // Machine-readable `report@v1` document (issue #9): emitted only when
    // the run config declares end-of-run reporters. One compact line,
    // consumed downstream like the thresholds/gpu/libraries lines; the CLI
    // parses it and drives the reporters. Samples are included up to the
    // largest configured `max_samples` — each reporter re-truncates to its
    // own knob at render time.
    if let Some(report_cfg) = config.report.as_ref().filter(|r| !r.reporters.is_empty()) {
        let max_samples = report_cfg.reporters.iter().map(|r| r.max_samples()).max();
        // Labels interpolate like variables do (inputs and env), and their
        // resolved values join the masking registry so a `${{ env.* }}`
        // label never leaks into the log in cleartext.
        let mut scratch = Context::new();
        scratch.secrets = secrets.clone();
        scratch.set_shared("inputs", Arc::clone(&inputs));
        let labels: Map<String, Value> = report_cfg
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), scratch.interpolate_value(v)))
            .collect();
        let (vus, vus_gauge) = match summary_shape {
            SummaryShape::Fixed(v) => (Some(v), v as u64),
            SummaryShape::Observed((last, _, _)) => (None, last),
        };
        let report = crate::report::v1::build_report_v1(
            &metrics.merged(),
            thresholds.as_ref(),
            gpu_summary.as_ref(),
            &crate::report::v1::ReportContext {
                run_id: run_id.clone(),
                engine: "native".into(),
                perfscale_version: env!("CARGO_PKG_VERSION").to_string(),
                vus,
                started_at: started_at.clone(),
                wall_secs,
                labels,
                step_order: report_steps
                    .iter()
                    .map(|s| {
                        (
                            s.name.clone().unwrap_or_else(|| s.action.clone()),
                            s.action.clone(),
                        )
                    })
                    .collect(),
                iterations: total_iters,
                vus_gauge,
                max_samples,
            },
        );
        emit(
            &tx,
            LogSource::Stdout,
            &format!(
                "report: {}",
                serde_json::to_string(&report).expect("report is always serializable")
            ),
            &secrets,
        )
        .await;
    }
    // Lossy per-step logging: if the bounded log channel backpressured
    // (slow stdout consumer), per-request lines were dropped — the summary
    // above went out via guaranteed delivery and is complete. Surface the
    // dropped total once, loudly.
    let dropped_logs = metrics
        .merged()
        .counters
        .get(crate::metrics::engine::LOG_LINES_DROPPED_METRIC)
        .copied()
        .unwrap_or(0.0);
    if dropped_logs > 0.0 {
        emit(
            &tx,
            LogSource::Stderr,
            &format!(
                "log channel overflow: {} per-step log lines were dropped (the summary above is complete; only request-level output was lost)",
                dropped_logs as u64
            ),
            &secrets,
        )
        .await;
    }
    emit(
        &tx,
        LogSource::System,
        &format!("Done — {wall_secs:.1}s wall clock"),
        &secrets,
    )
    .await;
    interrupt_handler.abort();
    NativeRunOutcome {
        thresholds,
        config_error: None,
    }
}

/// Snapshot pump for during-run metrics streaming: every `interval`, lock
/// [`Metrics`], ship one cumulative [`MetricSnapshot`] via `try_send`. A full
/// channel drops the snapshot (rate-limited warning) — streaming must never
/// backpressure the VU loop; downstream each reporter's bounded queue drops
/// the oldest snapshot on overflow (`perfscale_report_dropped_snapshots_total`),
/// never the VUs. Abort to stop; the runner then sends one terminal
/// cumulative snapshot before dropping the sender, which closes the channel
/// for the reporters' final flush.
///
/// With `gpu` set (a running [`crate::gpu::GpuSession`]'s buffer), each
/// snapshot also carries the GPU gauge samples appended since the previous
/// tick — a cursor over the shared buffer, so every GPU sample streams
/// exactly once while the run is still going.
///
/// Every snapshot also carries the run-progress gauges
/// (`iterations_completed`, `vus` from `progress`), so a snapshot is never
/// empty while the run is alive — a pure-LLM run records no metric samples
/// until its first request completes, and without the gauges the reporters
/// would flatten those snapshots to nothing.
fn spawn_metrics_stream(
    metrics: Arc<ShardedMetrics>,
    tx: mpsc::Sender<MetricSnapshot>,
    interval: Duration,
    gpu: Option<Arc<Mutex<Vec<crate::gpu::GpuSample>>>>,
    progress: StreamProgress,
    identity: StreamIdentity,
) -> crate::rt::JoinHandle<()> {
    crate::rt::spawn(async move {
        let mut ticker = crate::rt::time::interval(interval);
        ticker.tick().await; // consume the immediate first tick
        let mut dropped: u64 = 0;
        let mut gpu_cursor: usize = 0;
        loop {
            ticker.tick().await;
            // Drain only what is new since the last tick. `get(cursor..)`
            // rather than indexing: `GpuSession::stop` takes the buffer at
            // run end, which can briefly race the pump's final tick.
            let gpu_samples = gpu
                .as_ref()
                .map(|buf| {
                    let guard = buf.lock().unwrap();
                    let new = guard.get(gpu_cursor..).unwrap_or(&[]).to_vec();
                    gpu_cursor = guard.len();
                    new
                })
                .unwrap_or_default();
            let snap = build_snapshot(
                &metrics.merged(),
                &identity,
                (progress.iterations.load(Ordering::Relaxed), progress.vus()),
                gpu_samples,
            );
            if tx.try_send(snap).is_err() {
                dropped += 1;
                if dropped % 10 == 1 {
                    tracing::warn!(
                        dropped,
                        "metrics snapshot channel full — dropping snapshots"
                    );
                }
            }
        }
    })
}

/// Run identity stamped on every [`MetricSnapshot`] (issue #12): the
/// engine-generated `run_id`, the run start (cumulative temporality start)
/// and the interpolated run-level labels.
#[derive(Clone)]
struct StreamIdentity {
    run_id: String,
    started_ms: i64,
    labels: Map<String, Value>,
}

/// Build one cumulative snapshot from the merged store: the legacy aggregate
/// map (thresholds/serve consumers) plus the label-aware series with HDR
/// bucket counts (issue #12 streaming exporters).
fn build_snapshot(
    m: &Metrics,
    identity: &StreamIdentity,
    progress: (u64, u64),
    gpu: Vec<crate::gpu::GpuSample>,
) -> MetricSnapshot {
    let ts_ms = crate::rt::SystemTime::now()
        .duration_since(crate::rt::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let series = m
        .labeled_series()
        .iter()
        .map(|((name, labels), s)| {
            let agg = match s.kind {
                crate::step::thresholds::MetricKind::Sample => {
                    crate::step::thresholds::MetricAgg::sample(
                        s.hist.as_ref().expect("sample series carry a histogram"),
                    )
                }
                crate::step::thresholds::MetricKind::Counter => {
                    crate::step::thresholds::MetricAgg::counter(s.counter)
                }
                crate::step::thresholds::MetricKind::Rate => {
                    crate::step::thresholds::MetricAgg::rate(s.rate.0, s.rate.1)
                }
            };
            // Non-empty HDR buckets: (upper bound, count) pairs,
            // milliseconds — the source for Prometheus classic/native and
            // OTLP exponential histograms. `iter_all` walks every bin, so
            // stop once the histogram's whole count is accounted for.
            let buckets = s
                .hist
                .as_ref()
                .map(|h| {
                    let mut out: Vec<crate::report::stream::BucketCount> = Vec::new();
                    let mut accounted = 0u64;
                    for b in h.iter_all() {
                        let n = b.count_since_last_iteration();
                        if n > 0 {
                            out.push(crate::report::stream::BucketCount {
                                le_ms: h.highest_equivalent(b.value_iterated_to()) as f64 / 1000.0,
                                count: n,
                            });
                            accounted += n;
                            if accounted >= h.len() {
                                break;
                            }
                        }
                    }
                    out
                })
                .unwrap_or_default();
            crate::report::stream::SeriesSnapshot {
                name: name.clone(),
                labels: labels.clone(),
                agg,
                gauge: s.is_gauge,
                buckets,
            }
        })
        .collect();
    MetricSnapshot {
        ts_ms,
        metrics: m.metric_snapshot(),
        iterations_completed: progress.0,
        vus: progress.1,
        gpu,
        run_id: identity.run_id.clone(),
        started_ms: identity.started_ms,
        labels: identity.labels.clone(),
        series,
        terminal: false,
    }
}

/// `(iterations, vus)` for a snapshot outside the pump (the terminal one).
fn progress_snapshot(
    iter_count: &Arc<AtomicU64>,
    active_vus: &Option<Arc<AtomicU64>>,
    schedule: &Schedule,
) -> (u64, u64) {
    let vus = active_vus
        .as_ref()
        .map(|g| g.load(Ordering::Relaxed))
        .unwrap_or(match schedule {
            Schedule::Fixed { vus, .. } => *vus as u64,
            _ => 0,
        });
    (iter_count.load(Ordering::Relaxed), vus)
}

/// Run-liveness gauges the snapshot pump stamps on every [`MetricSnapshot`].
struct StreamProgress {
    /// Iterations started since run start (the VU loop's shared counter).
    iterations: Arc<AtomicU64>,
    /// Live-VU gauge for staged/arrival runs; `None` on fixed runs, which
    /// report `fixed_vus` instead.
    active_vus: Option<Arc<AtomicU64>>,
    /// The resolved fixed-profile VU count.
    fixed_vus: u64,
}

impl StreamProgress {
    fn vus(&self) -> u64 {
        self.active_vus
            .as_ref()
            .map(|g| g.load(Ordering::Relaxed))
            .unwrap_or(self.fixed_vus)
    }
}

// ---------------------------------------------------------------------------
// VU tasks and load supervisors
// ---------------------------------------------------------------------------

/// Everything a VU task needs beyond its id — assembled once per run, cloned
/// per spawn.
struct VuShared {
    steps: Arc<Vec<Step>>,
    /// See [`Context::run_epoch`].
    run_epoch: u64,
    /// See [`Context::test_reads_last`] — computed once per run.
    test_reads_last: bool,
    metrics: Arc<ShardedMetrics>,
    iter_count: Arc<AtomicU64>,
    config_seed: Arc<Value>,
    vars: Arc<Value>,
    /// Resolved `${{ inputs.* }}` values (issue #11) — Null when the run
    /// declares no inputs.
    inputs: Arc<Value>,
    fs_root: Option<std::path::PathBuf>,
    allow_file_actions: bool,
    allow_process_actions: bool,
    max_response_body_bytes: u64,
    keep_response_body: bool,
    /// Validated library bindings + the run's `seed:` — every VU context and
    /// every generator it mints draws from these (RFC 005).
    libraries: Option<Arc<crate::library::LibrarySet>>,
    /// Run-scoped per-library metrics recorder (RFC 005).
    library_metrics: Option<Arc<crate::library::LibraryMetrics>>,
    run_seed: Option<u64>,
    /// Frozen run settings JSON for library call contexts (RFC 005).
    settings_json: Arc<str>,
    /// WebRTC media-plane config (RFC 007), from the run's `webrtc:` block.
    webrtc: Option<crate::yaml::WebRtcConfig>,
    processes: Arc<ProcessRegistry>,
    /// The run's secret registry — every VU context records its resolved
    /// `${{ env.NAME }}` values here, and `execute_step` masks them out of
    /// the run log.
    secrets: SecretRegistry,
    stop: Arc<AtomicBool>,
    quiet: bool,
    tx: mpsc::Sender<LogLine>,
    lifecycle: LifecycleSink,
    /// Live-VU gauge for staged/arrival runs (incremented on task start,
    /// decremented on exit). `None` for fixed runs — the count never changes.
    active_vus: Option<Arc<AtomicU64>>,
    /// `http_debug: error` was requested by an `after:` abort gate: emit one
    /// masked diagnostic JSON line per failed step action / failed check.
    http_debug_errors: bool,
}

impl VuShared {
    /// A fresh per-VU context: isolated `${{ }}` state, the fail-closed
    /// file/process gates, and the VU's HTTP client shard.
    fn base_context(&self, vu_id: u32) -> Context {
        let mut ctx = Context::new();
        ctx.test_reads_last = self.test_reads_last;
        ctx.run_epoch = self.run_epoch;
        ctx.http_client_shard = (vu_id as usize - 1) % crate::step::actions::client_shard_count();
        ctx.allow_file_actions = self.allow_file_actions;
        ctx.allow_process_actions = self.allow_process_actions;
        ctx.max_response_body_bytes = self.max_response_body_bytes;
        ctx.keep_response_body = self.keep_response_body;
        ctx.fs_root = self.fs_root.clone();
        ctx.libraries = self.libraries.clone();
        ctx.library_metrics = self.library_metrics.clone();
        ctx.run_seed = self.run_seed;
        ctx.settings_json = self.settings_json.clone();
        ctx.webrtc = self.webrtc.clone();
        ctx.vu_id = vu_id as u64;
        ctx.processes = Some(Arc::clone(&self.processes));
        ctx.log_tx = Some(self.tx.clone());
        ctx.secrets = self.secrets.clone();
        ctx.quiet = self.quiet;
        // Per-VU contexts share the run's metrics accumulator so actions can
        // record background-sampled metrics (e.g. periodic WebRTC getStats)
        // that outlive a single step.
        ctx.run_metrics = Some(Arc::clone(&self.metrics));
        if !self.config_seed.is_null() {
            ctx.set("config", (*self.config_seed).clone());
        }
        if !self.vars.is_null() {
            ctx.set("vars", (*self.vars).clone());
        }
        if !self.inputs.is_null() {
            ctx.set("inputs", (*self.inputs).clone());
        }
        ctx
    }
}

/// The `vus` summary line for a finished run: the fixed configured count, or
/// the observed (last, min, max) concurrency for staged/arrival runs.
enum SummaryShape {
    Fixed(u32),
    Observed((u64, u64, u64)),
}

/// Samples the live-VU gauge into (last, min, max) — staged/arrival runs
/// report these observed values in the summary's `vus` line.
struct VuSampler {
    active: Arc<AtomicU64>,
    last: AtomicU64,
    min: AtomicU64,
    max: AtomicU64,
}

impl VuSampler {
    fn new(active: Arc<AtomicU64>) -> Self {
        Self {
            active,
            last: AtomicU64::new(0),
            min: AtomicU64::new(u64::MAX),
            max: AtomicU64::new(0),
        }
    }

    fn sample(&self) {
        let v = self.active.load(Ordering::SeqCst);
        self.last.store(v, Ordering::SeqCst);
        self.min.fetch_min(v, Ordering::SeqCst);
        self.max.fetch_max(v, Ordering::SeqCst);
    }

    /// (last, min, max) observed; (0, 0, 0) if nothing was ever sampled.
    fn observed(&self) -> (u64, u64, u64) {
        let min = self.min.load(Ordering::SeqCst);
        (
            self.last.load(Ordering::SeqCst),
            if min == u64::MAX { 0 } else { min },
            self.max.load(Ordering::SeqCst),
        )
    }
}

/// Spawn one looping VU (fixed and ramping profiles). The VU repeats the step
/// list until the run deadline, the global `stop` flag, or — for ramping
/// scale-down — its own `vu_stop` flag, all checked between steps so the
/// in-flight step always finishes (graceful scale-down).
fn spawn_vu(
    vu_id: u32,
    shared: &VuShared,
    deadline: Instant,
    vu_stop: Option<Arc<AtomicBool>>,
) -> crate::rt::JoinHandle<()> {
    let mut ctx = shared.base_context(vu_id);
    let steps = Arc::clone(&shared.steps);
    let metrics = Arc::clone(&shared.metrics);
    let iter_count = Arc::clone(&shared.iter_count);
    let stop = Arc::clone(&shared.stop);
    let active_vus = shared.active_vus.clone();
    let quiet = shared.quiet;
    let tx = shared.tx.clone();
    let http_debug_errors = shared.http_debug_errors;
    let lifecycle_sink = shared.lifecycle.clone();

    super::vu_pool::spawn_on_shard(ctx.http_client_shard, async move {
        if let Some(active) = &active_vus {
            active.fetch_add(1, Ordering::SeqCst);
        }
        let vu_stopped = || vu_stop.as_ref().is_some_and(|f| f.load(Ordering::Relaxed));
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) && !vu_stopped() {
            iter_count.fetch_add(1, Ordering::Relaxed);
            ctx.iteration_seq += 1;
            let mut lifecycle = lifecycle_sink.batch(vu_id);
            lifecycle_event!(
                &mut lifecycle,
                LifecycleEvent::iteration(vu_id, ctx.iteration_seq),
            );
            for step in steps.iter() {
                execute_step(
                    step,
                    &mut ctx,
                    &tx,
                    &metrics,
                    quiet,
                    vu_id,
                    http_debug_errors,
                    &mut lifecycle,
                )
                .await;
                if Instant::now() >= deadline || stop.load(Ordering::Relaxed) || vu_stopped() {
                    break;
                }
            }
            lifecycle_sink.emit_batch(lifecycle);
            // A Live Connection never outlives its iteration: whatever a
            // scenario left open is dropped here (abrupt TCP drop, no
            // Close handshake — `std/ws-close@v1` is the graceful path).
            // Exception: `std/db-connect@v1` with `scope: vu` survives this
            // drain; the final `drain_vu` below drops it when the VU exits.
            ctx.resources.drain();
        }
        // VU exit: drop `scope: vu` DB connections (and anything else still
        // parked — the per-iteration drain normally left nothing).
        ctx.resources.drain_vu();
        // Drop `pool: dedicated` HTTP clients — the VU's standing
        // keep-alive connections close here, not at iteration end.
        crate::step::http::drain_dedicated_vu_clients(vu_id as u64);
        if let Some(active) = &active_vus {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    })
}

/// Spawn one arrival-rate worker: wait for a permit, run exactly one
/// iteration, wait again. The receiver lock is held only while waiting for a
/// permit, never during an iteration. Workers exit when the dispatcher closes
/// the permit channel at the end of the schedule (or on the global stop).
/// `in_flight` counts permits handed out but not yet finished (queued or
/// running); the worker releases its slot when the iteration ends.
fn spawn_arrival_worker(
    vu_id: u32,
    shared: &VuShared,
    permits: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Instant>>>,
    in_flight: Arc<AtomicU32>,
    deadline: Instant,
) -> crate::rt::JoinHandle<()> {
    let mut ctx = shared.base_context(vu_id);
    let steps = Arc::clone(&shared.steps);
    let metrics = Arc::clone(&shared.metrics);
    let iter_count = Arc::clone(&shared.iter_count);
    let stop = Arc::clone(&shared.stop);
    let active_vus = shared.active_vus.clone();
    let quiet = shared.quiet;
    let tx = shared.tx.clone();
    let http_debug_errors = shared.http_debug_errors;
    let lifecycle_sink = shared.lifecycle.clone();

    super::vu_pool::spawn_on_shard(ctx.http_client_shard, async move {
        if let Some(active) = &active_vus {
            active.fetch_add(1, Ordering::SeqCst);
        }
        loop {
            let Some(scheduled_at) = ({
                let mut rx = permits.lock().await;
                rx.recv().await
            }) else {
                break; // dispatcher finished — channel closed
            };
            if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                in_flight.fetch_sub(1, Ordering::AcqRel);
                break;
            }
            // Coordinated-omission tracking: the dispatcher knew when this
            // iteration was supposed to start; record how late it actually
            // did. `http_req_duration` deliberately stays pure server time —
            // under saturation the queue wait is where the missing latency
            // hides.
            metrics.record_hist_sample(
                crate::metrics::engine::ARRIVAL_QUEUE_WAIT_METRIC,
                Instant::now()
                    .saturating_duration_since(scheduled_at)
                    .as_secs_f64()
                    * 1000.0,
            );
            iter_count.fetch_add(1, Ordering::Relaxed);
            ctx.iteration_seq += 1;
            let mut lifecycle = lifecycle_sink.batch(vu_id);
            lifecycle_event!(
                &mut lifecycle,
                LifecycleEvent::iteration(vu_id, ctx.iteration_seq),
            );
            for step in steps.iter() {
                execute_step(
                    step,
                    &mut ctx,
                    &tx,
                    &metrics,
                    quiet,
                    vu_id,
                    http_debug_errors,
                    &mut lifecycle,
                )
                .await;
                if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            lifecycle_sink.emit_batch(lifecycle);
            // CO-corrected iteration latency: queue wait + body, measured
            // against the scheduled start — the honest end-to-end latency
            // of an arrival-profile iteration.
            metrics.record_hist_sample(
                crate::metrics::engine::ARRIVAL_ITERATION_METRIC,
                scheduled_at.elapsed().as_secs_f64() * 1000.0,
            );
            ctx.resources.drain();
            in_flight.fetch_sub(1, Ordering::AcqRel);
        }
        // Worker exit (arrival workers are VUs): drop `scope: vu` DB
        // connections parked past the per-iteration drains.
        ctx.resources.drain_vu();
        crate::step::http::drain_dedicated_vu_clients(vu_id as u64);
        if let Some(active) = &active_vus {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    })
}

/// Drive a ramping-VU schedule: every ~100ms recompute the piecewise-linear
/// target, spawn VUs to reach it (ids from a continuing counter, never
/// reused), or flag the newest VUs to exit at their next step boundary.
/// Returns the observed (last, min, max) active-VU counts for the summary.
async fn supervise_ramping(
    shared: &VuShared,
    segments: &[Segment<u32>],
    started: Instant,
    tx: &mpsc::Sender<LogLine>,
) -> (u64, u64, u64) {
    /// One managed VU; `stopping` once its exit flag is set (it may still be
    /// finishing an in-flight step).
    struct Slot {
        stop: Arc<AtomicBool>,
        stopping: bool,
        handle: crate::rt::JoinHandle<()>,
    }

    let total_secs = segments.last().map(|s| s.end_secs).unwrap_or(0.0);
    let deadline = started + Duration::from_secs_f64(total_secs);
    let sampler = VuSampler::new(
        shared
            .active_vus
            .clone()
            .expect("staged runs have a live-VU gauge"),
    );

    emit(
        tx,
        LogSource::System,
        &format!(
            "Starting ramping VUs: {} stages over {}s",
            segments.len(),
            total_secs as u64
        ),
        &shared.secrets,
    )
    .await;

    let mut slots: Vec<Slot> = Vec::new();
    let mut next_vu_id = 1u32;
    let mut ticker = crate::rt::time::interval(Duration::from_millis(100));
    loop {
        ticker.tick().await;
        // Check before sampling: a tick that fires at/after the deadline
        // would otherwise record the gauge while VUs are already exiting —
        // on a single-threaded host (wasm) they have all exited by then and
        // `last` read 0. `last` is the concurrency the run ended with.
        if Instant::now() >= deadline || shared.stop.load(Ordering::Relaxed) {
            break;
        }
        sampler.sample();
        slots.retain(|s| !s.handle.is_finished());
        let target = lerp_segments(segments, started.elapsed().as_secs_f64())
            .round()
            .clamp(0.0, u32::MAX as f64) as u32;
        let running = slots.iter().filter(|s| !s.stopping).count();
        // Scale up: fresh VU tasks.
        for _ in running..target as usize {
            let vu_stop = Arc::new(AtomicBool::new(false));
            let handle = spawn_vu(next_vu_id, shared, deadline, Some(Arc::clone(&vu_stop)));
            next_vu_id += 1;
            slots.push(Slot {
                stop: vu_stop,
                stopping: false,
                handle,
            });
        }
        // Scale down: flag the newest VUs; they exit at their next
        // between-steps check, like the global `stop` flag.
        if running > target as usize {
            let mut excess = running - target as usize;
            for slot in slots.iter_mut().rev() {
                if excess == 0 {
                    break;
                }
                if !slot.stopping {
                    slot.stop.store(true, Ordering::Relaxed);
                    slot.stopping = true;
                    excess -= 1;
                }
            }
        }
    }
    for slot in slots {
        let _ = slot.handle.await;
    }
    sampler.observed()
}

/// Pacer for `arrival.co_correct`: a dedicated OS thread walks the dispatch
/// schedule and emits each start instant on time. tokio timers have ~1ms
/// granularity, and the earlier fix — spinning on `yield_now` for the last
/// millisecond — held start precision but burned a core (CPU 5x zrk's at
/// 10k req/s). Here the thread sleeps with `nanosleep` until shortly before
/// each instant (on Linux with a 1µs timer slack, so the kernel does not
/// batch the wake-up 50µs late) and spins only the final [`PACER_SPIN`].
/// Instants already due go out back to back. The channel closes when the
/// schedule ends, the deadline passes, or the run is stopped.
fn spawn_pacer(
    segments: Vec<Segment<f64>>,
    started: Instant,
    deadline: Instant,
    stop: Arc<AtomicBool>,
) -> mpsc::UnboundedReceiver<Instant> {
    let (tx, rx) = mpsc::unbounded_channel();
    let spawned = std::thread::Builder::new()
        .name("perfscale-pacer".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            // SAFETY: PR_SET_TIMERSLACK only adjusts this thread's timer
            // slack; no pointers involved.
            unsafe {
                libc::prctl(libc::PR_SET_TIMERSLACK, 1000 as libc::c_ulong, 0, 0, 0);
            }
            let mut cursor = DispatchCursor::new();
            while let Some(offset) = cursor.next(&segments) {
                let at = started + Duration::from_secs_f64(offset);
                if at >= deadline {
                    break;
                }
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = Instant::now();
                    if now >= at {
                        break;
                    }
                    let remaining = at - now;
                    if remaining > PACER_SPIN {
                        // Cap the sleep so a stop is noticed promptly.
                        std::thread::sleep((remaining - PACER_SPIN).min(Duration::from_millis(50)));
                    } else {
                        std::hint::spin_loop();
                    }
                }
                if tx.send(at).is_err() {
                    return; // dispatcher gone
                }
            }
        });
    if spawned.is_err() {
        // Thread limit hit: an empty, closed schedule ends the run with
        // nothing dispatched rather than panicking.
        drop(rx);
        let (_, rx) = mpsc::unbounded_channel();
        return rx;
    }
    rx
}

/// Final stretch before a dispatch instant the pacer busy-waits instead of
/// sleeping — enough to absorb `nanosleep` wake-up latency.
const PACER_SPIN: Duration = Duration::from_micros(20);

/// Drive an arrival-rate schedule: the dispatch cursor yields absolute start
/// instants (inverting the rate integral); each becomes a permit for a worker
/// pool that starts at `pre_allocated_vus` and grows lazily to `max_vus`. A
/// permit nobody can take (pool saturated at `max_vus`) is dropped — counted
/// in the `dropped_iterations` metric and logged at most once per 5s.
async fn supervise_arrival(
    shared: &VuShared,
    segments: &[Segment<f64>],
    max_vus: u32,
    pre_allocated_vus: u32,
    co_correct: bool,
    started: Instant,
    tx: &mpsc::Sender<LogLine>,
) -> (u64, u64, u64) {
    let total_secs = segments.last().map(|s| s.end_secs).unwrap_or(0.0);
    let deadline = started + Duration::from_secs_f64(total_secs);
    let sampler = VuSampler::new(
        shared
            .active_vus
            .clone()
            .expect("arrival runs have a live-VU gauge"),
    );

    emit(
        tx,
        LogSource::System,
        &format!(
            "Starting arrival-rate load: {} stages over {}s (max {max_vus} VUs)",
            segments.len(),
            total_secs as u64
        ),
        &shared.secrets,
    )
    .await;

    // The grow-or-drop signal is `in_flight` (permits queued or running), not
    // channel fullness: the dispatcher wakes on a ~1ms timer and emits the
    // permits due since its last wake back-to-back, faster than idle workers
    // get scheduled to take them. A 1-deep channel read that burst as "every
    // VU busy" and dropped permits with most of the pool idle. Now a permit
    // is accepted while `in_flight <= pool`: one per worker plus a single
    // waiting permit once the pool is saturated (the old 1-deep slot, so
    // queue wait still surfaces saturation). Each permit carries its scheduled
    // start instant, so the worker can measure the scheduled→actual delay
    // (coordinated omission, see the engine family). The channel itself is
    // unbounded: `in_flight` is the admission gate in drop mode, and with
    // `co_correct` the backlog is meant to grow — a stall then reads as
    // queue wait instead of dropped iterations.
    let (permit_tx, permit_rx) = mpsc::unbounded_channel::<Instant>();
    let permit_rx = Arc::new(tokio::sync::Mutex::new(permit_rx));
    let in_flight = Arc::new(AtomicU32::new(0));
    let mut workers = Vec::new();
    let mut next_vu_id = 1u32;
    for _ in 0..pre_allocated_vus.clamp(1, max_vus) {
        workers.push(spawn_arrival_worker(
            next_vu_id,
            shared,
            Arc::clone(&permit_rx),
            Arc::clone(&in_flight),
            deadline,
        ));
        next_vu_id += 1;
    }

    let mut dropped = 0u64;
    let mut last_drop_warn: Option<Instant> = None;
    let mut cursor = DispatchCursor::new();
    // `co_correct` paces on a dedicated OS thread (sub-ms precision without
    // burning a core); the default mode keeps the tokio-timer loop below.
    let mut pacer = co_correct.then(|| {
        spawn_pacer(
            segments.to_vec(),
            started,
            deadline,
            Arc::clone(&shared.stop),
        )
    });
    'dispatch: loop {
        let at = if let Some(rx) = pacer.as_mut() {
            match rx.recv().await {
                Some(at) => at,
                None => break,
            }
        } else {
            let Some(offset) = cursor.next(segments) else {
                break;
            };
            // Sleep until the dispatch instant, waking regularly to notice a
            // stop.
            let at = started + Duration::from_secs_f64(offset);
            while Instant::now() < at {
                if shared.stop.load(Ordering::Relaxed) {
                    break 'dispatch;
                }
                let remaining = at - Instant::now();
                crate::rt::time::sleep(remaining.min(Duration::from_millis(50))).await;
            }
            at
        };
        if Instant::now() >= deadline || shared.stop.load(Ordering::Relaxed) {
            break;
        }
        sampler.sample();
        // Every worker already holds (or has queued) a permit → grow the
        // pool; at `max_vus` one more permit may wait, the rest drop.
        let mut accepted = false;
        if (in_flight.load(Ordering::Acquire) as usize) >= workers.len() {
            // Reap finished workers only on the contention path (O(pool) per
            // permit is real cost at high arrival rates; the pool size only
            // matters here, when we must decide between grow and drop).
            workers.retain(|h| !h.is_finished());
            if workers.len() < max_vus as usize {
                workers.push(spawn_arrival_worker(
                    next_vu_id,
                    shared,
                    Arc::clone(&permit_rx),
                    Arc::clone(&in_flight),
                    deadline,
                ));
                next_vu_id += 1;
            }
        }
        if co_correct || (in_flight.load(Ordering::Acquire) as usize) <= workers.len() {
            in_flight.fetch_add(1, Ordering::AcqRel);
            if permit_tx.send(at).is_ok() {
                accepted = true;
            } else {
                in_flight.fetch_sub(1, Ordering::AcqRel);
            }
        }
        if !accepted {
            dropped += 1;
            let due = last_drop_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
            if due {
                last_drop_warn = Some(Instant::now());
                emit(
                    tx,
                    LogSource::Stderr,
                    &format!(
                        "dropped iteration: all {max_vus} VUs busy — raise arrival.max_vus or lower the rate (this warning repeats at most once per 5s)"
                    ),
                    &shared.secrets,
                )
                .await;
            }
        }
    }
    // No post-loop sample: by now the pool may be draining (see the ramp
    // loop) — `last` stays the final in-schedule observation.
    // Closing the channel lets workers drain the queued permit and exit.
    drop(permit_tx);
    for w in workers {
        let _ = w.await;
    }
    // Permits still queued when the workers stopped (deadline/stop) were
    // never served: each worker releases only the permit it took, so what is
    // left in `in_flight` is exactly the unserved backlog.
    dropped += u64::from(in_flight.load(Ordering::Acquire));
    // Always emit the counter — even at 0 — so `std/thresholds@v1` gates like
    // `dropped_iterations: ["count==0"]` resolve on clean runs instead of
    // erroring on an unknown metric (same convention as `db_errors`).
    let mut obj = Map::new();
    obj.insert("dropped_iterations".to_string(), Value::from(dropped));
    shared.metrics.add_counters(&obj);
    sampler.observed()
}

// ---------------------------------------------------------------------------
// Mid-run threshold abort monitor (`abort_on_fail`)
// ---------------------------------------------------------------------------

/// How often the abort monitor re-evaluates its gates against the live
/// metrics. Cheap: one merged snapshot + a pure
/// [`crate::step::thresholds::evaluate`] per gate per tick, and it runs only
/// when a config actually declares `abort_on_fail: true`.
const ABORT_MONITOR_INTERVAL: Duration = Duration::from_millis(250);

/// k6-style `abortOnFail`: poll the shared metrics while the VUs run; the
/// first violated `severity: fail` gate flips the run's `stop` flag, which
/// stops every load schedule between steps (the same graceful path a Ctrl-C
/// takes) — `after:` teardown and the final reporters/summary then run as
/// usual, and the `after` thresholds step remains the single recorded gate
/// result (the monitor evaluates purely, never recording).
///
/// A gate whose metrics have not been emitted yet evaluates to a config
/// error (`unknown metric`); the monitor skips that tick instead of
/// aborting — the final `after:` evaluation is authoritative. A run that
/// finishes on schedule (or via Ctrl-C) without a violation produces no
/// abort line: `stop` already set short-circuits before any evaluation.
fn spawn_abort_monitor(
    gates: Vec<super::thresholds::AbortGate>,
    metrics: Arc<ShardedMetrics>,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<LogLine>,
    secrets: SecretRegistry,
) -> crate::rt::JoinHandle<()> {
    crate::rt::spawn(async move {
        let mut ticker = crate::rt::time::interval(ABORT_MONITOR_INTERVAL);
        ticker.tick().await; // consume the immediate first tick
        loop {
            ticker.tick().await;
            if stop.load(Ordering::Relaxed) {
                return; // duration over / Ctrl-C — never an abort
            }
            let snapshot = metrics.merged().metric_snapshot();
            for gate in &gates {
                let Ok(summary) = super::thresholds::evaluate(&gate.params, &snapshot) else {
                    continue;
                };
                if summary.status == "fail" {
                    // Exactly one clear abort line: a Ctrl-C racing in, or a
                    // second gate, must not print it twice.
                    if !stop.swap(true, Ordering::SeqCst) {
                        emit(
                            &tx,
                            LogSource::Stderr,
                            &format!(
                                "abort_on_fail: threshold gate '{}' violated — stopping load early (after: teardown and the summary still run): {}",
                                gate.name, summary.message
                            ),
                            &secrets,
                        )
                        .await;
                    }
                    return;
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Interrupt handling (SIGINT/SIGTERM)
// ---------------------------------------------------------------------------

/// wasm32: a wasm host delivers no signals — the run ends by duration (or
/// the host dropping the instance).
#[cfg(target_arch = "wasm32")]
fn spawn_interrupt_handler(
    _stop: Arc<AtomicBool>,
    _tx: mpsc::Sender<LogLine>,
    _secrets: SecretRegistry,
) -> crate::rt::JoinHandle<()> {
    crate::rt::spawn(async {})
}

/// Install the two-stage interrupt handler for a native run.
///
/// The first SIGINT/SIGTERM flips `stop`: the VU loop notices between steps
/// and the run proceeds through the usual teardown (`after` steps, process
/// shutdown, summary). A second signal exits the process immediately —
/// teardown itself may be wedged, and the operator clearly wants out.
///
/// Returns the handler task; the caller aborts it when the run ends so a
/// long-lived embedding process (agent mode) stops intercepting signals once
/// perfscale is done.
#[cfg(not(target_arch = "wasm32"))]
fn spawn_interrupt_handler(
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<LogLine>,
    secrets: SecretRegistry,
) -> crate::rt::JoinHandle<()> {
    crate::rt::spawn(async move {
        // SIGTERM only exists on unix; elsewhere Ctrl-C (SIGINT) is all we get.
        #[cfg(unix)]
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

        loop {
            #[cfg(unix)]
            {
                tokio::select! {
                    r = tokio::signal::ctrl_c() => {
                        if r.is_err() {
                            return;
                        }
                    }
                    r = async {
                        match sigterm.as_mut() {
                            Some(s) => s.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if r.is_none() {
                            return;
                        }
                    }
                }
            }
            #[cfg(all(not(unix), not(target_arch = "wasm32")))]
            {
                if tokio::signal::ctrl_c().await.is_err() {
                    return;
                }
            }

            if stop.swap(true, Ordering::SeqCst) {
                // Second interrupt: hard exit (128 + SIGINT).
                std::process::exit(130);
            }
            emit(
                &tx,
                LogSource::System,
                "Interrupt received — stopping load, running teardown (interrupt again to force-quit)",
                &secrets,
            )
            .await;
        }
    })
}

// ---------------------------------------------------------------------------
// One-time setup (`before`)
// ---------------------------------------------------------------------------

/// Run the `before` steps once in a shared context and return a `config`
/// object mapping each step's `outputs` name to its output value.
///
/// `vars` (the static `variables`) is seeded so setup steps can interpolate
/// `${{ vars.* }}`; each setup step also sees earlier setup outputs under their
/// own `outputs` name. Setup runs regardless of `quiet` but respects it for log
/// suppression. The first failing step short-circuits with an `Err` naming it.
///
/// `config` carries the filesystem policy (`allow_file_actions`, `fs_root`)
/// and the process policy (`allow_process_actions`, shared `registry`) into
/// setup steps — they run the same actions as test steps, so the same gates
/// apply. `secrets` is the run's shared masking registry, seeded into the
/// setup context and applied to every emitted line.
#[allow(clippy::too_many_arguments)]
async fn run_before(
    before: &[Step],
    vars: &Value,
    inputs: &Value,
    config: &RunConfig,
    registry: &Arc<ProcessRegistry>,
    secrets: &SecretRegistry,
    libraries: &Option<Arc<crate::library::LibrarySet>>,
    library_metrics: &Option<Arc<crate::library::LibraryMetrics>>,
    settings_json: &Arc<str>,
    quiet: bool,
    tx: &mpsc::Sender<LogLine>,
    lifecycle: &LifecycleSink,
) -> Result<Value, String> {
    if before.is_empty() {
        return Ok(Value::Null);
    }

    emit(
        tx,
        LogSource::System,
        &format!(
            "Running {} setup step{} (before)",
            before.len(),
            if before.len() == 1 { "" } else { "s" }
        ),
        secrets,
    )
    .await;

    let mut ctx = Context::new();
    ctx.allow_file_actions = config.allow_file_actions;
    ctx.allow_process_actions = config.allow_process_actions;
    ctx.max_response_body_bytes = config.max_response_body_bytes;
    ctx.keep_response_body = config.keep_response_body;
    ctx.fs_root = config.fs_root.clone();
    ctx.libraries = libraries.clone();
    ctx.library_metrics = library_metrics.clone();
    ctx.run_seed = config.seed;
    ctx.settings_json = settings_json.clone();
    ctx.webrtc = config.webrtc.clone();
    ctx.processes = Some(Arc::clone(registry));
    ctx.log_tx = Some(tx.clone());
    ctx.secrets = secrets.clone();
    ctx.quiet = quiet;
    if !vars.is_null() {
        ctx.set("vars", vars.clone());
    }
    if !inputs.is_null() {
        ctx.set("inputs", inputs.clone());
    }

    let mut config = Map::new();
    for step in before {
        let action = &step.action;
        let step_name = step.name.as_deref().unwrap_or(action.as_str());
        let params = step_params(step);
        lifecycle_event!(
            lifecycle,
            LifecycleEvent::action(
                "onStep",
                "before",
                step_name,
                action,
                None,
                ActionDetail::None,
            ),
        );

        let output = execute_action(action, &params, &ctx, step_name).await;

        for (tag, text) in &output.logs {
            if quiet && !matches!(tag, LogTag::Err | LogTag::User) {
                continue;
            }
            if matches!(tag, LogTag::Out | LogTag::User) {
                lifecycle_event!(
                    lifecycle,
                    LifecycleEvent::action(
                        "onStdout",
                        "before",
                        step_name,
                        action,
                        None,
                        ActionDetail::Text(secrets.mask(text).into_owned()),
                    ),
                );
            }
            emit(tx, LogSource::from(*tag), text, secrets).await;
        }

        if !output.success {
            lifecycle_event!(
                lifecycle,
                LifecycleEvent::action(
                    "onError",
                    "before",
                    step_name,
                    action,
                    None,
                    ActionDetail::Error(output.value),
                ),
            );
            return Err(format!("setup step '{step_name}' failed"));
        }

        ctx.set("__last__", output.value.clone());
        if let Some(name) = &step.outputs {
            ctx.set(name, output.value.clone());
            config.insert(name.clone(), output.value);
            // A process step becomes killable by its outputs name too.
            registry.alias(step_name, name);
        }
    }

    Ok(Value::Object(config))
}

// ---------------------------------------------------------------------------
// One-time teardown (`after`)
// ---------------------------------------------------------------------------

/// Run-scoped shared state handed to `after:` steps: the managed-process
/// registry (a typical teardown step kills what `before` started), the
/// run's metrics (what `std/thresholds@v1` gates evaluate over), and the
/// run's secret registry (masking for teardown log lines).
struct AfterShared {
    registry: Arc<ProcessRegistry>,
    metrics: Arc<ShardedMetrics>,
    secrets: SecretRegistry,
    libraries: Option<Arc<crate::library::LibrarySet>>,
    library_metrics: Option<Arc<crate::library::LibraryMetrics>>,
    settings_json: Arc<str>,
}

/// Run the `after` steps once, best-effort: a failing step is logged but does
/// not abort the remaining ones — teardown exists for cleanup, and partial
/// cleanup beats none.
///
/// The context sees the same `config` seed (from `run_before`) and `vars` as
/// test steps did, plus the shared process registry — the typical `after`
/// step is a `std/kill_process@v1` for a server that `before` started.
///
/// The run's shared [`Metrics`] handle is seeded into the context so
/// `std/thresholds@v1` gates can evaluate over everything the run collected
/// (empty when setup failed before any VU ran).
#[allow(clippy::too_many_arguments)]
async fn run_after(
    after: &[Step],
    config_seed: &Value,
    vars: &Value,
    inputs: &Value,
    config: &RunConfig,
    shared: &AfterShared,
    quiet: bool,
    tx: &mpsc::Sender<LogLine>,
    lifecycle: &LifecycleSink,
) {
    if after.is_empty() {
        return;
    }

    emit(
        tx,
        LogSource::System,
        &format!(
            "Running {} teardown step{} (after)",
            after.len(),
            if after.len() == 1 { "" } else { "s" }
        ),
        &shared.secrets,
    )
    .await;

    let mut ctx = Context::new();
    ctx.allow_file_actions = config.allow_file_actions;
    ctx.allow_process_actions = config.allow_process_actions;
    ctx.max_response_body_bytes = config.max_response_body_bytes;
    ctx.keep_response_body = config.keep_response_body;
    ctx.fs_root = config.fs_root.clone();
    ctx.libraries = shared.libraries.clone();
    ctx.library_metrics = shared.library_metrics.clone();
    ctx.run_seed = config.seed;
    ctx.settings_json = shared.settings_json.clone();
    ctx.webrtc = config.webrtc.clone();
    ctx.processes = Some(Arc::clone(&shared.registry));
    ctx.log_tx = Some(tx.clone());
    ctx.run_metrics = Some(Arc::clone(&shared.metrics));
    ctx.secrets = shared.secrets.clone();
    ctx.quiet = quiet;
    if !vars.is_null() {
        ctx.set("vars", vars.clone());
    }
    if !inputs.is_null() {
        ctx.set("inputs", inputs.clone());
    }
    if !config_seed.is_null() {
        ctx.set("config", config_seed.clone());
    }

    for step in after {
        let action = &step.action;
        let step_name = step.name.as_deref().unwrap_or(action.as_str());
        let params = step_params(step);
        lifecycle_event!(
            lifecycle,
            LifecycleEvent::action(
                "onStep",
                "after",
                step_name,
                action,
                None,
                ActionDetail::None,
            ),
        );

        let output = execute_action(action, &params, &ctx, step_name).await;

        for (tag, text) in &output.logs {
            if quiet && !matches!(tag, LogTag::Err | LogTag::User) {
                continue;
            }
            if matches!(tag, LogTag::Out | LogTag::User) {
                lifecycle_event!(
                    lifecycle,
                    LifecycleEvent::action(
                        "onStdout",
                        "after",
                        step_name,
                        action,
                        None,
                        ActionDetail::Text(shared.secrets.mask(text).into_owned()),
                    ),
                );
            }
            emit(tx, LogSource::from(*tag), text, &shared.secrets).await;
        }

        if !output.success {
            lifecycle_event!(
                lifecycle,
                LifecycleEvent::action(
                    "onError",
                    "after",
                    step_name,
                    action,
                    None,
                    ActionDetail::Error(output.value.clone()),
                ),
            );
            emit(
                tx,
                LogSource::Stderr,
                &format!("teardown step '{step_name}' failed (continuing)"),
                &shared.secrets,
            )
            .await;
        }

        ctx.set("__last__", output.value.clone());
        if let Some(name) = &step.outputs {
            ctx.set(name, output.value.clone());
            shared.registry.alias(step_name, name);
        }
    }
}

// ---------------------------------------------------------------------------
// Per-step execution
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn execute_step(
    step: &Step,
    ctx: &mut Context,
    tx: &mpsc::Sender<LogLine>,
    metrics: &Arc<ShardedMetrics>,
    quiet: bool,
    vu_id: u32,
    http_debug_errors: bool,
    lifecycle: &mut LifecycleBatch,
) {
    let action = &step.action;
    let step_name = step.name.as_deref().unwrap_or(action.as_str());
    // The step's own labels stamp every metric series this step emits
    // (issue #12) — already interpolated once before the run; borrowed, the
    // VU loop never clones the map.
    let empty_labels = std::collections::BTreeMap::new();
    let step_labels = step.labels.as_ref().unwrap_or(&empty_labels);
    if let Some(condition) = &step.condition {
        match super::condition::evaluate(condition, ctx) {
            Ok(true) => {}
            // Skipped: no output, no metrics, `__last__` untouched.
            Ok(false) => return,
            Err(e) => {
                metrics.record_step(step_name, 0.0, true);
                let mut dropped = 0u64;
                emit_lossy(
                    tx,
                    LogSource::from(LogTag::Err),
                    &format!("{step_name}: condition failed: {e}"),
                    &ctx.secrets,
                    &mut dropped,
                );
                return;
            }
        }
    }
    let params = step_params(step);
    ctx.step_key = step as *const Step as usize;
    ctx.step_static = ctx.run_epoch != 0
        && step.severity.is_none()
        && step.message.is_none()
        && step.with.as_ref().is_none_or(|w| !has_dollar_brace(w));
    ctx.lean_output = !ctx.test_reads_last
        && !ctx.keep_response_body
        && step.outputs.is_none()
        && checks_read_only_lean_fields(step.check.as_ref())
        && !http_debug_errors;

    let step_start = Instant::now();
    lifecycle_event!(
        lifecycle,
        LifecycleEvent::action(
            "onStep",
            "step",
            step_name,
            action,
            Some((vu_id, ctx.iteration_seq)),
            ActionDetail::None,
        ),
    );
    let output = execute_action(action, &params, ctx, step_name).await;
    if !output.success {
        lifecycle_event!(
            lifecycle,
            LifecycleEvent::action(
                "onError",
                "step",
                step_name,
                action,
                Some((vu_id, ctx.iteration_seq)),
                ActionDetail::Error(output.value["error"].clone()),
            ),
        );
    }
    // Per-step aggregates for the `report@v1` `steps` section (issue #9):
    // wall duration of the action call plus the failure flag. Kept out of
    // the k6-compatible summary lines — report-only data.
    metrics.record_step(
        step_name,
        step_start.elapsed().as_secs_f64() * 1000.0,
        !output.success,
    );

    // Collect HTTP timing and any custom counters the action exposed under the
    // reserved `metrics` key of its output value.
    if output.http_sample.is_some() || output.value.get("metrics").is_some() {
        // Kind validation (RFC 010): a registered metric emitted with the
        // wrong JSON shape (scalar vs array) warns in the run log — the value
        // still folds as today, so a buggy step degrades its own metric
        // instead of failing the run. Unknown names pass through silently.
        let mut warnings = Vec::new();
        // Every write lands on this worker thread's home shard — no run-wide
        // lock; the custom-metrics fold below takes it once for the step.
        if let Some(ref sample) = output.http_sample {
            metrics.record_labeled(sample, step_labels);
        }
        if let Some(obj) = output.value.get("metrics").and_then(|v| v.as_object()) {
            for (name, v) in obj {
                if let Some(w) = crate::metrics::kind_mismatch_warning(name, v.is_array()) {
                    warnings.push(w);
                }
            }
            // Failure sampling: one 0/1 sample per invocation for every
            // family-duration metric the invocation emitted, so
            // `std/thresholds@v1` can compute `rate` = failed/total
            // invocations. `db_query_duration` → `db_query_failed`,
            // `ws_msg_rtt` → `ws_msg_failed`, matching the HTTP family's
            // native `http_req_failed`. The derived `<family>_failed` name is
            // static per metric — memoized on the context instead of a fresh
            // format! String per step.
            for (name, v) in obj {
                if v.is_array() && !ctx.rate_names.contains_key(name) {
                    let family = name
                        .strip_suffix("_duration")
                        .or_else(|| name.strip_suffix("_rtt"))
                        .unwrap_or(name);
                    ctx.rate_names
                        .insert(name.clone(), format!("{family}_failed"));
                }
            }
            // One shard lock for the whole fold (counters, histograms, and
            // the derived rate samples) — previously one lock per write verb.
            let failed = !output.success;
            let rates: Vec<&str> = obj
                .iter()
                .filter(|(_, v)| v.is_array())
                .map(|(name, _)| ctx.rate_names[name].as_str())
                .collect();
            metrics.add_counters_and_rates_labeled(obj, failed, &rates, step_labels);
        }
        for warning in warnings {
            emit(tx, LogSource::Stderr, &warning, &ctx.secrets).await;
        }
    }

    // Stream log lines (quiet drops everything except errors). Per-request
    // lines are lossy: a backed-up log channel must not stall the VU; drops
    // are counted and folded into `engine_log_lines_dropped` below.
    let mut dropped_logs = 0u64;
    for (tag, text) in &output.logs {
        if quiet && !matches!(tag, LogTag::Err | LogTag::User) {
            continue;
        }
        if matches!(tag, LogTag::Out | LogTag::User) {
            lifecycle_event!(
                lifecycle,
                LifecycleEvent::action(
                    "onStdout",
                    "step",
                    step_name,
                    action,
                    Some((vu_id, ctx.iteration_seq)),
                    ActionDetail::Text(ctx.secrets.mask(text).into_owned()),
                ),
            );
        }
        emit_lossy(
            tx,
            LogSource::from(*tag),
            text,
            &ctx.secrets,
            &mut dropped_logs,
        );
    }
    // `http_debug: error` diagnostics (k6 #6618-style): a failed action
    // yields one masked JSON line with the VU/iteration, the interpolated
    // request params (payload included) and the response output (body
    // included). Successful invocations never touch this path — nothing is
    // buffered for retroactive output.
    if http_debug_errors && !output.success {
        let diag = serde_json::json!({
            "vu": vu_id,
            "iteration": ctx.iteration_seq,
            "step": step_name,
            "action": action,
            "request": ctx.interpolate_value(&params),
            "response": output.value,
        });
        emit(
            tx,
            LogSource::Stderr,
            &format!("http_debug: {diag}"),
            &ctx.secrets,
        )
        .await;
    }
    // an Arc, shared by the `outputs:` name and `__last__` — the per-step
    // double deep-clone of the response body is gone.
    let output_value = Arc::new(output.value);
    if let Some(ref name) = step.outputs {
        ctx.set_shared(name, Arc::clone(&output_value));
        // A process step becomes killable by its outputs name too.
        if let Some(reg) = &ctx.processes {
            reg.alias(step_name, name);
        }
    }
    // Always store as __last__ for inline checks
    ctx.set_shared("__last__", output_value);

    // Inline checks (step.check field) — same lossy treatment: these are
    // per-iteration lines too.
    if let Some(checks) = &step.check {
        let check_out = execute_action("std/check@v1", checks, ctx, step_name).await;
        if !check_out.success {
            lifecycle_event!(
                lifecycle,
                LifecycleEvent::action(
                    "onError",
                    "check",
                    step_name,
                    "std/check@v1",
                    Some((vu_id, ctx.iteration_seq)),
                    ActionDetail::Error(check_out.value),
                ),
            );
        }
        for (tag, text) in &check_out.logs {
            if quiet && !matches!(tag, LogTag::Err | LogTag::User) {
                continue;
            }
            if matches!(tag, LogTag::Out | LogTag::User) {
                lifecycle_event!(
                    lifecycle,
                    LifecycleEvent::action(
                        "onStdout",
                        "check",
                        step_name,
                        "std/check@v1",
                        Some((vu_id, ctx.iteration_seq)),
                        ActionDetail::Text(ctx.secrets.mask(text).into_owned()),
                    ),
                );
            }
            emit_lossy(
                tx,
                LogSource::from(*tag),
                text,
                &ctx.secrets,
                &mut dropped_logs,
            );
        }
        // `http_debug: error`: failed checks get the same diagnostic treatment
        // as failed actions — the failing check details plus the response the
        // check ran against (`__last__`, body included).
        if http_debug_errors && !check_out.success {
            let failed: Vec<&str> = check_out
                .logs
                .iter()
                .filter(|(tag, _)| *tag == LogTag::Err)
                .map(|(_, text)| text.as_str())
                .collect();
            let diag = serde_json::json!({
                "vu": vu_id,
                "iteration": ctx.iteration_seq,
                "step": step_name,
                "action": "std/check@v1",
                "checks": ctx.interpolate_value(checks),
                "failed_checks": failed,
                "response": ctx.vars.get("__last__").map(|v| (**v).clone()),
            });
            emit(
                tx,
                LogSource::Stderr,
                &format!("http_debug: {diag}"),
                &ctx.secrets,
            )
            .await;
        }
    }
    if dropped_logs > 0 {
        metrics.add_counters(
            serde_json::json!({ crate::metrics::engine::LOG_LINES_DROPPED_METRIC: dropped_logs })
                .as_object()
                .unwrap(),
        );
    }
}

// ---------------------------------------------------------------------------
// Helper
// ---------------------------------------------------------------------------

/// The params handed to an action: the step's `with` object, with the
/// step-level `severity`/`message` fields (used by `std/thresholds@v1`)
/// merged in so actions read one flat parameter set. Borrows unless a merge
/// is actually needed, keeping the per-iteration hot path allocation-free.
/// Any `${` in a string of `v` — interpolation (`${{ }}`) or a generator
/// token (`${uuid}`), either of which makes a step's request vary.
fn has_dollar_brace(v: &Value) -> bool {
    match v {
        Value::String(s) => memchr::memmem::find(s.as_bytes(), b"${").is_some(),
        Value::Object(m) => m.values().any(has_dollar_brace),
        Value::Array(a) => a.iter().any(has_dollar_brace),
        _ => false,
    }
}

/// Whether a step's inline `check:` reads only what the lean output keeps
/// (`status`, `duration_ms`) — then the response body and headers are
/// discarded like k6's `discardResponseBodies`, without the user opting in.
/// `on:` addresses another variable, never this step's body.
fn checks_read_only_lean_fields(check: Option<&Value>) -> bool {
    match check {
        None => true,
        Some(Value::Object(m)) => m
            .keys()
            .all(|k| matches!(k.as_str(), "status" | "duration_ms_lt" | "on")),
        Some(_) => false,
    }
}

/// Whether any step can read another step's full output through
/// `__last__`: an explicit `__last__` reference anywhere in the step
/// definitions (params, conditions, checks), or a standalone `std/check`
/// step (it inspects `__last__` by default). Conservative: a false positive
/// only costs the lean-output optimisation.
fn steps_read_last(steps: &[Step]) -> bool {
    steps.iter().any(|s| {
        matches!(s.action.as_str(), "std/check@v1" | "check")
            || serde_json::to_string(s).is_ok_and(|j| j.contains("__last__"))
    })
}

fn step_params(step: &Step) -> std::borrow::Cow<'_, Value> {
    if step.severity.is_none() && step.message.is_none() {
        return match &step.with {
            Some(w) => std::borrow::Cow::Borrowed(w),
            None => std::borrow::Cow::Owned(Value::Object(Map::new())),
        };
    }
    let mut obj = step
        .with
        .as_ref()
        .and_then(|w| w.as_object())
        .cloned()
        .unwrap_or_default();
    if let Some(severity) = &step.severity {
        obj.insert("severity".to_string(), Value::String(severity.clone()));
    }
    if let Some(message) = &step.message {
        obj.insert("message".to_string(), Value::String(message.clone()));
    }
    std::borrow::Cow::Owned(Value::Object(obj))
}

/// Send one line to the run log. Every line funnels through here, and here
/// it is masked against the run's [`SecretRegistry`] first — the single
/// choke point that keeps resolved `${{ env.NAME }}` values out of the log,
/// no matter which step printed them.
async fn emit(tx: &mpsc::Sender<LogLine>, source: LogSource, text: &str, secrets: &SecretRegistry) {
    let _ = tx
        .send(LogLine {
            source,
            text: secrets.mask(text).into_owned(),
        })
        .await;
}

/// Send one *per-step* log line without ever blocking the VU. The bounded
/// log channel is the run's stdout backpressure point: a slow consumer (a
/// CI pipe) must not stretch iterations, and it does not — a full channel
/// drops the line and counts it (the caller folds the count into
/// `engine_log_lines_dropped`). Masking stays identical to [`emit`].
///
/// Only per-request volume goes through here; engine-level lines — the
/// summary, errors, lifecycle — keep [`emit`]'s guaranteed delivery.
fn emit_lossy(
    tx: &mpsc::Sender<LogLine>,
    source: LogSource,
    text: &str,
    secrets: &SecretRegistry,
    dropped: &mut u64,
) {
    let line = LogLine {
        source,
        text: secrets.mask(text).into_owned(),
    };
    if tx.try_send(line).is_err() {
        *dropped += 1;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::step::actions::HttpSample;

    fn sleep_step(ms: u64) -> Step {
        Step {
            name: None,
            action: "std/sleep@v1".into(),
            with: Some(json!({ "ms": ms })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }
    }

    /// Run `run_steps` in the background and drain its channel concurrently.
    ///
    /// The channel is bounded (512), and a busy loop can easily emit more
    /// lines than that within a 1s test run — draining only *after* awaiting
    /// `run_steps` to completion would deadlock (producer blocks on a full
    /// channel with nobody consuming). `runner::execute` avoids this the same
    /// way: spawn the producer, consume from the caller.
    async fn run_and_collect(steps: Vec<Step>, config: RunConfig, quiet: bool) -> Vec<LogLine> {
        let (tx, mut rx) = mpsc::channel(512);
        let handle = crate::rt::spawn(run_steps(steps, config, quiet, tx));

        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        handle.await.unwrap();
        lines
    }

    /// emit_lossy never blocks: a full channel drops and counts the line;
    /// emit (guaranteed delivery — summary, engine errors) waits for room.
    #[tokio::test]
    async fn emit_lossy_drops_when_full_emit_waits_for_room() {
        let (tx, mut rx) = mpsc::channel(1);
        let secrets = SecretRegistry::new();
        emit(&tx, LogSource::Stdout, "first", &secrets).await;

        let mut dropped = 0u64;
        emit_lossy(&tx, LogSource::Stdout, "noise", &secrets, &mut dropped);
        assert_eq!(dropped, 1, "full channel drops without blocking");

        // Guaranteed delivery: emit waits for the drain to make room.
        let drain = crate::rt::spawn(async move { rx.recv().await });
        emit(&tx, LogSource::Stdout, "second", &secrets).await;
        assert_eq!(drain.await.unwrap().unwrap().text, "first");
    }

    /// The bounded log channel must not stretch VU iterations: with a slow
    /// consumer, per-step lines drop (counted into
    /// `engine_log_lines_dropped` in the summary), the end-of-run warning
    /// fires, and the summary itself — guaranteed delivery — arrives whole.
    #[tokio::test]
    async fn log_channel_backpressure_drops_per_step_lines_but_not_summary() {
        // One step, one log line per iteration — the delivered+dropped
        // accounting below is exact.
        let (tx, mut rx) = mpsc::channel(512);
        let steps = vec![Step {
            name: None,
            action: "std/log@v1".into(),
            with: Some(json!({ "message": "noise" })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let config = RunConfig {
            vus: 4,
            duration: "300ms".into(),
            ..Default::default()
        };
        let handle = crate::rt::spawn(run_native(
            steps,
            Vec::new(),
            Vec::new(),
            config,
            Map::new(),
            Map::new(),
            Vec::new(),
            false,
            tx,
            None,
        ));
        // Slow consumer: 2ms per line — the 512-deep channel stays full
        // through the VU phase, exactly the CI-pipe shape from the audit.
        let drain = crate::rt::spawn(async move {
            let mut lines = Vec::new();
            while let Some(line) = rx.recv().await {
                lines.push(line);
                crate::rt::time::sleep(Duration::from_millis(2)).await;
            }
            lines
        });
        handle.await.unwrap();
        let lines = drain.await.unwrap();
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();

        assert!(
            texts.iter().any(|l| l.starts_with("iterations")),
            "summary arrived despite the backpressure: {texts:?}"
        );
        let dropped_line = texts
            .iter()
            .find(|l| l.starts_with("engine_log_lines_dropped"))
            .unwrap_or_else(|| panic!("dropped counter in summary: {texts:?}"));
        let dropped: u64 = dropped_line
            .split(':')
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(dropped > 0, "the flood must have dropped lines");
        assert!(
            texts.iter().any(|l| l.contains("log channel overflow")),
            "end-of-run warning: {texts:?}"
        );
        // Exact accounting: every iteration emits one noise line, and each
        // was either delivered or dropped.
        let iters: u64 = texts
            .iter()
            .find(|l| l.starts_with("iterations"))
            .and_then(|l| l.split(':').nth(1)?.split_whitespace().next()?.parse().ok())
            .unwrap();
        let noise = texts.iter().filter(|l| **l == "noise").count() as u64;
        assert_eq!(
            noise + dropped,
            iters,
            "delivered ({noise}) + dropped ({dropped}) must equal iterations ({iters})"
        );
    }

    /// The histogram must stay within its promised ≤1% quantile error and
    /// keep sub-millisecond resolution — the properties that let it replace
    /// exact per-request storage.
    #[test]
    fn metrics_histogram_quantiles_within_one_percent() {
        let mut m = Metrics::default();
        for i in 1..=10_000u64 {
            m.record(&HttpSample {
                duration_ms: i as f64 / 10.0, // 0.1ms .. 1000ms, uniform
                status: 200,
                failed: false,
            });
        }

        let lines = m.summary_lines(10.0, 10_000, 1);
        let dur = lines
            .iter()
            .find(|l| l.starts_with("http_req_duration"))
            .unwrap();

        let get = |key: &str| -> f64 {
            let start = dur.find(key).unwrap() + key.len();
            dur[start..].split("ms").next().unwrap().parse().unwrap()
        };

        let within =
            |actual: f64, expected: f64| (actual - expected).abs() <= expected * 0.011 + 0.01;
        assert!(within(get("p(50)="), 500.0), "p50: {dur}");
        assert!(within(get("p(90)="), 900.0), "p90: {dur}");
        assert!(within(get("p(99)="), 990.0), "p99: {dur}");
        assert!(within(get("avg="), 500.05), "avg: {dur}");
        assert!(within(get("max="), 1000.0), "max: {dur}");
        // Sub-millisecond floor survives (0.1ms recorded as 100µs).
        assert!(get("min=") <= 0.11, "min: {dur}");
    }

    /// The `std/pubsub@v1` counters and the e2e-latency histogram fold into
    /// the summary like every other custom metric.
    #[test]
    fn metrics_pubsub_counters_appear_in_summary() {
        let mut m = Metrics::default();
        m.add_counters(
            json!({
                "pubsub_msgs_published": 2.0,
                "pubsub_msgs_received": 1.0,
                "pubsub_e2e_ms": [1.2],
            })
            .as_object()
            .unwrap(),
        );

        let lines = m.summary_lines(1.0, 1, 1);
        assert!(lines
            .iter()
            .any(|l| l.starts_with("pubsub_msgs_published: 2")));
        assert!(lines
            .iter()
            .any(|l| l.starts_with("pubsub_msgs_received: 1")));
        let e2e = lines
            .iter()
            .find(|l| l.starts_with("pubsub_e2e_ms"))
            .expect("e2e histogram line present");
        assert!(e2e.contains("count=1"), "{e2e}");
    }

    /// Custom action counters accumulate and surface as `<name>: total rate/s`
    /// summary lines the downstream parser understands.
    #[test]
    fn metrics_custom_counters_appear_in_summary() {
        let mut m = Metrics::default();
        let obj = json!({ "fix_messages_sent": 3.0, "fix_messages_received": 2.0 });
        m.add_counters(obj.as_object().unwrap());
        m.add_counters(obj.as_object().unwrap()); // accumulate a second step

        let lines = m.summary_lines(2.0, 4, 1);
        let sent = lines
            .iter()
            .find(|l| l.starts_with("fix_messages_sent"))
            .expect("counter line present");
        // 3+3 = 6 total, 6/2s = 3.00/s
        assert!(sent.contains("6") && sent.contains("3.00/s"), "{sent}");
        assert!(lines.iter().any(|l| l.starts_with("fix_messages_received")));
    }

    /// Array values under the `metrics` key are histogram samples (ms):
    /// aggregated across steps and summarised in the `avg/p(..)` shape.
    #[test]
    fn metrics_custom_histograms_appear_in_summary() {
        let mut m = Metrics::default();
        m.add_counters(json!({ "ws_msg_rtt": [10.0, 20.0] }).as_object().unwrap());
        m.add_counters(json!({ "ws_msg_rtt": [30.0, 40.0] }).as_object().unwrap());

        let lines = m.summary_lines(2.0, 4, 1);
        let rtt = lines
            .iter()
            .find(|l| l.starts_with("ws_msg_rtt"))
            .expect("histogram line present");

        // The HDR histogram promises ≤1% quantile error — assert within it.
        let get = |key: &str| -> f64 {
            let start = rtt.find(key).unwrap() + key.len();
            rtt[start..].split("ms").next().unwrap().parse().unwrap()
        };
        let within = |actual: f64, expected: f64| (actual - expected).abs() <= expected * 0.011;
        assert!(within(get("avg="), 25.0), "{rtt}");
        assert!(within(get("min="), 10.0), "{rtt}");
        assert!(within(get("max="), 40.0), "{rtt}");
        assert!(rtt.contains("count=4"), "{rtt}");
        // A histogram is not double-counted as a counter.
        assert!(!rtt.contains("/s"), "{rtt}");
    }

    /// One `metrics` object can mix counters and histogram samples.
    #[test]
    fn metrics_mixed_counters_and_histograms() {
        let mut m = Metrics::default();
        let obj = json!({ "ws_msgs_sent": 5.0, "ws_msg_rtt": [12.5] });
        m.add_counters(obj.as_object().unwrap());

        let lines = m.summary_lines(1.0, 1, 1);
        assert!(lines.iter().any(|l| l.starts_with("ws_msgs_sent: 5")));
        assert!(lines
            .iter()
            .any(|l| l.starts_with("ws_msg_rtt") && l.contains("count=1")));
    }

    #[test]
    fn metrics_stats_line_reports_window_rate_and_percentiles() {
        let mut m = Metrics::default();
        for _ in 0..10 {
            m.record(&HttpSample {
                duration_ms: 2.0,
                status: 200,
                failed: false,
            });
        }
        // 10 requests in a 5s window → 2.00 rps
        let line = m.stats_line(1_720_000_000_000, 10, 5.0, 42);
        assert!(line.starts_with("[stats] ts=1720000000000 "), "{line}");
        assert!(line.contains("rps=2.00"), "{line}");
        assert!(line.contains("p50="), "{line}");
        assert!(line.contains("p99="), "{line}");
        assert!(line.contains("reqs=10"), "{line}");
        assert!(line.contains("iters=42"), "{line}");
    }

    #[test]
    fn metrics_stats_line_without_requests_omits_http_fields() {
        let m = Metrics::default();
        let line = m.stats_line(1, 0, 5.0, 3);
        assert!(!line.contains("rps="), "{line}");
        assert!(!line.contains("reqs="), "{line}");
        assert!(!line.contains("p50="), "{line}");
        assert!(!line.contains("llm_reqs="), "{line}");
    }

    /// Pure-LLM runs record no `HttpSample`s, so HTTP fields are omitted —
    /// the line must still surface the LLM signal via `llm_reqs`/`llm_tok_s`.
    #[test]
    fn metrics_stats_line_reports_llm_fields_without_http_requests() {
        let mut m = Metrics::default();
        m.add_counters(
            json!({ "llm_tokens_per_sec": [32.0], "llm_completion_tokens": 128.0 })
                .as_object()
                .unwrap(),
        );
        m.add_counters(json!({ "llm_tokens_per_sec": [32.0] }).as_object().unwrap());

        let line = m.stats_line(1_720_000_000_000, 0, 5.0, 2);
        assert!(!line.contains("rps="), "{line}");
        assert!(!line.contains(" reqs="), "{line}");
        assert!(line.contains("llm_reqs=2"), "{line}");
        let tok_s: f64 = line
            .split_whitespace()
            .find_map(|f| f.strip_prefix("llm_tok_s="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0);
        // HDR stores at 2 significant figures — compare with slack.
        assert!((tok_s - 32.0).abs() < 1.0, "{line}");
    }

    /// Mixed runs keep the HTTP percentiles AND carry the LLM fields.
    #[test]
    fn metrics_stats_line_reports_llm_fields_alongside_http() {
        let mut m = Metrics::default();
        m.record(&HttpSample {
            duration_ms: 2.0,
            status: 200,
            failed: false,
        });
        m.add_counters(json!({ "llm_tokens_per_sec": [25.5] }).as_object().unwrap());

        let line = m.stats_line(1, 1, 5.0, 1);
        assert!(line.contains("reqs=1"), "{line}");
        assert!(line.contains("p50="), "{line}");
        assert!(line.contains("llm_reqs=1"), "{line}");
        let tok_s: f64 = line
            .split_whitespace()
            .find_map(|f| f.strip_prefix("llm_tok_s="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0);
        assert!((tok_s - 25.5).abs() < 1.0, "{line}");
    }

    /// Out-of-range values must clamp, not panic or vanish.
    #[test]
    fn metrics_histogram_clamps_extreme_durations() {
        let mut m = Metrics::default();
        for ms in [0.0, 10_000_000.0] {
            m.record(&HttpSample {
                duration_ms: ms,
                status: 200,
                failed: false,
            });
        }
        let lines = m.summary_lines(1.0, 2, 1);
        let dur = lines.iter().find(|l| l.starts_with("http_reqs")).unwrap();
        assert!(dur.contains("2 "), "both samples counted: {dur}");
    }

    #[tokio::test]
    async fn run_steps_sleep_only_emits_start_and_done_markers() {
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(vec![sleep_step(10)], config, false).await;

        assert!(lines.first().unwrap().text.starts_with("Starting 1 VU"));
        assert!(lines.last().unwrap().text.starts_with("Done"));
        assert!(lines.iter().any(|l| l.text.starts_with("vus")));
        assert!(lines.iter().any(|l| l.text.starts_with("iterations")));
    }

    #[tokio::test]
    async fn run_steps_drains_dedicated_http_clients_at_vu_exit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ok"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let steps = vec![Step {
            name: Some("hit".into()),
            action: "std/http@v1".into(),
            with: Some(json!({
                "url": format!("{}/ok", server.uri()),
                "pool": "dedicated",
            })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let config = RunConfig {
            vus: 4,
            duration: "200ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, false).await;
        assert!(
            lines.iter().any(|l| l.text.starts_with("http_reqs")),
            "run produced HTTP metrics"
        );
        // Fixed runs number VUs 1..=vus; every one of their dedicated
        // clients must be gone after VU exit (other tests may hold unrelated
        // entries in the process-global registry, so check per VU id).
        for vu in 1..=4u64 {
            assert!(
                !crate::step::http::dedicated_registry_has_vu(vu),
                "vu {vu}'s dedicated client was drained at VU exit"
            );
        }
    }

    #[tokio::test]
    async fn run_steps_records_http_metrics() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ok"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let steps = vec![
            Step {
                name: Some("hit".into()),
                action: "std/http@v1".into(),
                with: Some(json!({ "url": format!("{}/ok", server.uri()) })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            // Throttle the loop so a 250ms run makes a handful of requests, not
            // thousands — the suite runs many tests in parallel.
            sleep_step(50),
        ];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, false).await;

        // The exact error rate is deliberately not asserted: under full-suite
        // load a single loopback request can spuriously fail. What matters is
        // that HTTP timing was recorded and summarised.
        assert!(lines
            .iter()
            .any(|l| l.text.starts_with("http_req_duration")));
        assert!(lines.iter().any(|l| l.text.starts_with("http_req_failed")));
        assert!(lines.iter().any(|l| l.text.starts_with("http_reqs")));
    }

    #[tokio::test]
    async fn run_steps_inline_check_failure_streams_as_stderr() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/fail"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let steps = vec![Step {
            name: Some("hit".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": format!("{}/fail", server.uri()) })),
            check: Some(json!({ "status": 200 })),
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, false).await;

        let check_line = lines
            .iter()
            .find(|l| l.text.contains("[check]"))
            .expect("check log line present");
        assert_eq!(check_line.source, LogSource::Stderr);
        assert!(check_line.text.contains("FAIL"));
    }

    #[tokio::test]
    async fn run_steps_quiet_drops_request_lines_but_keeps_summary() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ok"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let steps = vec![
            Step {
                name: Some("hit".into()),
                action: "std/http@v1".into(),
                with: Some(json!({ "url": format!("{}/ok", server.uri()) })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            sleep_step(50),
        ];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, true).await;

        assert!(
            !lines.iter().any(|l| l.text.contains("→ 200")),
            "per-request lines must be suppressed under quiet"
        );
        assert!(
            !lines.iter().any(|l| l.text.contains("sleep 50ms")),
            "sleep markers must be suppressed under quiet"
        );
        assert!(lines
            .iter()
            .any(|l| l.text.starts_with("http_req_duration")));
        assert!(lines.iter().any(|l| l.text.starts_with("http_reqs")));
    }

    #[tokio::test]
    async fn run_steps_quiet_still_reports_check_failures() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/fail"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let steps = vec![Step {
            name: Some("hit".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": format!("{}/fail", server.uri()) })),
            check: Some(json!({ "status": 200 })),
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, true).await;

        let check_line = lines
            .iter()
            .find(|l| l.text.contains("[check]"))
            .expect("failing check must survive quiet mode");
        assert_eq!(check_line.source, LogSource::Stderr);
        assert!(check_line.text.contains("FAIL"));
    }

    #[tokio::test]
    async fn run_steps_quiet_keeps_std_log_output() {
        let step = |action: &str, with: Value| Step {
            name: None,
            action: action.into(),
            with: Some(with),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        };
        let steps = vec![
            step("std/sleep@v1", json!({ "ms": 10 })),
            step("std/log@v1", json!({ "message": "user said this" })),
        ];
        let config = RunConfig {
            vus: 1,
            duration: "100ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, true).await;
        let log = lines
            .iter()
            .find(|l| l.text == "user said this")
            .expect("std/log@v1 output must survive quiet mode");
        assert_eq!(log.source, LogSource::Stdout);
        assert!(
            !lines.iter().any(|l| l.text.contains("sleep")),
            "sleep markers stay suppressed: {lines:?}"
        );
    }

    #[tokio::test]
    async fn run_steps_multiple_vus_reports_correct_count() {
        let config = RunConfig {
            vus: 3,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(vec![sleep_step(5)], config, false).await;
        assert!(lines
            .iter()
            .any(|l| l.text == "vus....................: 3 min=1 max=3"));
    }

    #[tokio::test]
    async fn run_steps_propagates_outputs_between_steps() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/data"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let steps = vec![
            Step {
                name: Some("fetch".into()),
                action: "std/http@v1".into(),
                with: Some(json!({ "url": format!("{}/data", server.uri()) })),
                check: None,
                outputs: Some("resp".into()),
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("report".into()),
                action: "std/log@v1".into(),
                with: Some(json!({ "message": "status was ${{ resp.status }}" })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
        ];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, false).await;
        assert!(lines.iter().any(|l| l.text == "status was 200"));
    }

    /// A status-only check discards the body by default; `keep_response_body`
    /// keeps the full response for debugging.
    #[tokio::test]
    async fn keep_response_body_overrides_the_lean_output() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/data"))
            .respond_with(ResponseTemplate::new(200).set_body_string("payload"))
            .mount(&server)
            .await;
        let step = Step {
            name: Some("fetch".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": format!("{}/data", server.uri()) })),
            check: Some(json!({ "status": 200 })),
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        };
        let metrics = Arc::new(ShardedMetrics::default());
        for (keep, body) in [(false, None), (true, Some("payload"))] {
            let (tx, _rx) = mpsc::channel(64);
            let mut ctx = Context::new();
            // As the runner sets it for a test where nothing reads `__last__`.
            ctx.test_reads_last = false;
            ctx.keep_response_body = keep;
            let mut lifecycle = LifecycleSink::disabled().batch(1);
            execute_step(
                &step,
                &mut ctx,
                &tx,
                &metrics,
                true,
                1,
                false,
                &mut lifecycle,
            )
            .await;
            let last = &ctx.vars["__last__"];
            assert_eq!(last["status"], 200);
            assert_eq!(last["body"].as_str(), body, "keep_response_body={keep}");
        }
    }

    #[test]
    fn status_and_duration_checks_keep_lean_output() {
        assert!(checks_read_only_lean_fields(None));
        assert!(checks_read_only_lean_fields(Some(
            &json!({ "status": 200 })
        )));
        assert!(checks_read_only_lean_fields(Some(
            &json!({ "status": 200, "duration_ms_lt": 50, "on": "other" })
        )));
        // Anything that reads the body (or messages) needs the full output.
        assert!(!checks_read_only_lean_fields(Some(
            &json!({ "status": 200, "body_contains": "ok" })
        )));
        assert!(!checks_read_only_lean_fields(Some(
            &json!({ "message_contains": "x" })
        )));
        assert!(!checks_read_only_lean_fields(Some(&json!("status"))));
    }

    #[tokio::test]
    async fn run_steps_zero_vus_is_clamped_to_one() {
        let config = RunConfig {
            vus: 0,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(vec![sleep_step(5)], config, false).await;
        assert!(lines.iter().any(|l| l.text.starts_with("Starting 1 VU")));
    }

    /// Issue #2: a sub-second `duration` must be honored end-to-end — the run
    /// finishes in well under the old 1s floor and the log shows ms.
    #[tokio::test]
    async fn run_steps_honors_subsecond_duration() {
        let config = RunConfig {
            vus: 1,
            duration: "100ms".into(),
            ..Default::default()
        };
        let start = Instant::now();
        let lines = run_and_collect(vec![sleep_step(5)], config, false).await;

        assert!(
            start.elapsed() < Duration::from_secs(1),
            "a 100ms run must not hit the old 1s floor"
        );
        assert!(
            lines.iter().any(|l| l.text.contains("(100ms)")),
            "sub-second runs print the duration in ms"
        );
        assert!(lines.last().unwrap().text.starts_with("Done"));
    }

    // -----------------------------------------------------------------
    // GPU metrics collection (gpu.enabled)
    // -----------------------------------------------------------------

    struct FakeGpuCollector;

    impl crate::gpu::GpuCollector for FakeGpuCollector {
        fn name(&self) -> &'static str {
            "runner-fake"
        }

        fn sample<'a>(&'a self) -> crate::gpu::GpuSampleFuture<'a> {
            Box::pin(async {
                Ok(vec![crate::gpu::GpuSample {
                    ts_ms: 0,
                    index: 0,
                    utilization_pct: Some(73.0),
                    memory_used_mib: Some(8192.0),
                    memory_total_mib: Some(24576.0),
                    temperature_c: Some(58.0),
                    power_w: Some(210.5),
                    extra: std::collections::BTreeMap::new(),
                }])
            })
        }
    }

    struct BrokenGpuCollector;

    impl crate::gpu::GpuCollector for BrokenGpuCollector {
        fn name(&self) -> &'static str {
            "runner-broken"
        }

        fn sample<'a>(&'a self) -> crate::gpu::GpuSampleFuture<'a> {
            Box::pin(async { Err("no such gpu".to_string()) })
        }
    }

    fn gpu_config(source: &str) -> RunConfig {
        RunConfig {
            vus: 1,
            duration: "800ms".into(),
            gpu: Some(Box::new(crate::gpu::GpuConfig {
                enabled: true,
                interval_ms: 100,
                source: source.into(),
                ..crate::gpu::GpuConfig::default()
            })),
            ..Default::default()
        }
    }

    /// The pro seam: a collector registered via `register_gpu_collector` is
    /// selected by `gpu.source`, and its samples land in the run summary —
    /// human-readable device lines plus the machine-readable `gpu: {...}`.
    #[tokio::test]
    #[serial_test::serial]
    async fn run_with_fake_gpu_collector_lands_samples_in_summary() {
        crate::gpu::register_gpu_collector(Arc::new(FakeGpuCollector));
        let lines = run_and_collect(vec![sleep_step(50)], gpu_config("runner-fake"), false).await;

        let json_line = lines
            .iter()
            .find(|l| l.text.starts_with("gpu: {"))
            .expect("machine-readable gpu line emitted");
        let g: crate::gpu::GpuSummary =
            serde_json::from_str(json_line.text.strip_prefix("gpu: ").unwrap()).unwrap();
        assert_eq!(g.source, "runner-fake");
        assert_eq!(g.interval_ms, 100);
        assert_eq!(g.devices.len(), 1);
        let d = &g.devices[0];
        assert!(d.samples.len() >= 5, "800ms run at 100ms: {:?}", d.samples);
        assert!(d.samples.iter().all(|s| s.ts_ms > 0), "timestamps stamped");
        assert_eq!(d.avg_utilization_pct, Some(73.0));
        assert_eq!(d.max_memory_used_mib, Some(8192.0));
        assert_eq!(d.max_temperature_c, Some(58.0));
        assert_eq!(d.max_power_w, Some(210.5));

        assert!(
            lines
                .iter()
                .any(|l| l.text.starts_with("gpu0: util avg=73.0%")),
            "console block: {lines:?}"
        );
        // And the whole output round-trips through the summary parser.
        let text = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = crate::summary::parse_gpu_summary(&text).expect("gpu summary parses back");
        assert_eq!(parsed.devices[0].max_utilization_pct, Some(73.0));
    }

    /// GPU collection is best-effort: a collector that fails on its first
    /// tick logs ONE warning and the run completes without a gpu section.
    #[tokio::test]
    #[serial_test::serial]
    async fn run_with_broken_gpu_collector_warns_once_and_succeeds() {
        crate::gpu::register_gpu_collector(Arc::new(BrokenGpuCollector));
        let lines = run_and_collect(vec![sleep_step(50)], gpu_config("runner-broken"), false).await;

        let warnings = lines
            .iter()
            .filter(|l| l.text.contains("gpu metrics unavailable"))
            .count();
        assert_eq!(warnings, 1, "exactly one warning: {lines:?}");
        assert!(
            !lines.iter().any(|l| l.text.starts_with("gpu: {")),
            "no gpu section: {lines:?}"
        );
        assert!(lines.iter().any(|l| l.text.starts_with("Done —")));
    }

    /// Same guarantee against the real default source on a GPU-less host
    /// (CI, laptops): `gpu.enabled: true` must not fail the run.
    #[tokio::test]
    async fn run_with_nvidia_smi_on_gpu_less_machine_warns_and_succeeds() {
        let has_nvidia_smi = std::process::Command::new("nvidia-smi")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if has_nvidia_smi {
            eprintln!("skipping: this machine has nvidia-smi");
            return;
        }
        let lines = run_and_collect(vec![sleep_step(50)], gpu_config("nvidia-smi"), false).await;
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("gpu metrics unavailable")),
            "warning: {lines:?}"
        );
        assert!(!lines.iter().any(|l| l.text.starts_with("gpu: {")));
        assert!(lines.iter().any(|l| l.text.starts_with("Done —")));
    }

    // -----------------------------------------------------------------
    // Load profiles: stages (ramping VUs) and arrival-rate
    // -----------------------------------------------------------------

    use crate::step::{ArrivalConfig, RateStage, VuStage};

    fn staged(stages: &[(&str, u32)]) -> RunConfig {
        RunConfig {
            stages: stages
                .iter()
                .map(|(d, t)| VuStage {
                    duration: d.to_string(),
                    target: *t,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn arrival(max_vus: u32, stages: &[(&str, f64)]) -> RunConfig {
        RunConfig {
            arrival: Some(Box::new(ArrivalConfig {
                max_vus,
                co_correct: false,
                pre_allocated_vus: None,
                stages: stages
                    .iter()
                    .map(|(d, r)| RateStage {
                        duration: d.to_string(),
                        rate: *r,
                    })
                    .collect(),
            })),
            ..Default::default()
        }
    }

    /// Parse the iteration count out of the `iterations...: N rate/s` line.
    fn iteration_count(lines: &[LogLine]) -> u64 {
        lines
            .iter()
            .find(|l| l.text.starts_with("iterations"))
            .and_then(|l| {
                l.text
                    .split(':')
                    .nth(1)?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap_or_else(|| panic!("iterations summary line missing: {lines:?}"))
    }

    /// Ramp 0→2 over 300ms, hold 2 for 300ms, ramp down to 0 over 300ms: the
    /// run takes the summed ~0.9s, produces iterations, and the summary
    /// reports the *observed* concurrency (min 0 at the ramp start, max 2 at
    /// the top).
    #[tokio::test]
    async fn ramping_stages_scale_vus_up_and_down() {
        let config = staged(&[("300ms", 2), ("300ms", 2), ("300ms", 0)]);
        let t0 = Instant::now();
        let lines = run_and_collect(vec![sleep_step(5)], config, false).await;
        let elapsed = t0.elapsed();

        assert!(
            elapsed >= Duration::from_millis(800) && elapsed < Duration::from_secs(3),
            "three 300ms stages ≈ 0.9s wall clock, took {elapsed:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.text.starts_with("Starting ramping VUs")),
            "{lines:?}"
        );
        assert!(iteration_count(&lines) > 0, "{lines:?}");
        let vus_line = lines
            .iter()
            .find(|l| l.text.starts_with("vus"))
            .expect("vus summary line");
        assert!(
            vus_line.text.contains("min=0") && vus_line.text.contains("max=2"),
            "observed min/max, got: {}",
            vus_line.text
        );
    }

    /// A run that ends on a hold reports the held concurrency as `last` —
    /// not 0. Single-threaded runtime on purpose: it is the wasm host's
    /// scheduling, where every VU had exited before the post-deadline tick
    /// sampled the gauge.
    #[tokio::test(flavor = "current_thread")]
    async fn ramping_stages_report_held_vus_as_last() {
        let config = staged(&[("200ms", 3), ("400ms", 3)]);
        let lines = run_and_collect(vec![sleep_step(5)], config, false).await;
        let vus_line = lines
            .iter()
            .find(|l| l.text.starts_with("vus"))
            .expect("vus summary line");
        assert!(
            vus_line.text.contains(": 3 ") && vus_line.text.contains("max=3"),
            "last observed must be the held 3 VUs, got: {}",
            vus_line.text
        );
    }

    /// Open model: the dispatcher holds the arrival rate — 25 it/s ramping up
    /// over 200ms (∫ = 2.5 → 2 iterations) then holding for 400ms (10
    /// iterations). Same integral as 5 it/s over 1s+2s, five times faster.
    #[tokio::test]
    async fn arrival_rate_holds_the_target_rate() {
        let config = arrival(5, &[("200ms", 25.0), ("400ms", 25.0)]);
        let lines = run_and_collect(vec![sleep_step(1)], config, false).await;
        assert!(
            lines
                .iter()
                .any(|l| l.text.starts_with("Starting arrival-rate load")),
            "{lines:?}"
        );
        let iters = iteration_count(&lines);
        assert!(
            (9..=15).contains(&iters),
            "expected ≈12 iterations (rate integral ± timing slack), got {iters}"
        );
        // Nobody was ever saturated → nothing dropped; the counter is still
        // emitted at 0 so `count==0` threshold gates resolve on clean runs.
        let line = lines
            .iter()
            .find(|l| l.text.starts_with("dropped_iterations"))
            .unwrap_or_else(|| panic!("dropped_iterations always in summary: {lines:?}"));
        assert!(
            line.text
                .split(':')
                .nth(1)
                .unwrap()
                .trim_start()
                .starts_with('0'),
            "expected 0 drops: {line:?}"
        );
    }

    /// A `count==0` gate on `dropped_iterations` passes on a clean arrival
    /// run: the counter must exist even when nothing was dropped.
    #[tokio::test]
    async fn arrival_dropped_iterations_gate_passes_when_nothing_dropped() {
        let config = arrival(4, &[("300ms", 4.0)]);
        let after = vec![thresholds_step(
            json!({ "dropped_iterations": ["count==0"] }),
            None,
            None,
        )];
        let (_lines, outcome) =
            run_native_full(vec![sleep_step(1)], Vec::new(), after, Map::new(), config).await;

        let t = outcome.thresholds.as_ref().expect("gate outcome present");
        // `pass` (not a config-error `fail`) proves the counter existed in
        // the snapshot at 0 — an unknown metric would hard-fail the gate.
        assert_eq!(t.status, "pass", "{}", t.message);
        assert!(!outcome.thresholds_failed());
    }

    /// One worker, 500ms iterations, 10 it/s wanted: most permits cannot be
    /// served and land in `dropped_iterations` (plus a throttled warning).
    #[tokio::test]
    async fn arrival_beyond_max_vus_drops_and_counts_iterations() {
        let config = arrival(1, &[("400ms", 10.0), ("400ms", 10.0)]);
        let lines = run_and_collect(vec![sleep_step(500)], config, false).await;
        let line = lines
            .iter()
            .find(|l| l.text.starts_with("dropped_iterations"))
            .unwrap_or_else(|| panic!("dropped_iterations in summary: {lines:?}"));
        let count: u64 = line
            .text
            .split(':')
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(count > 0, "{line:?}");
        assert!(
            lines.iter().any(|l| l.text.contains("dropped iteration")),
            "throttled drop warning: {lines:?}"
        );
    }

    /// Lean output is only legal when nothing reads `__last__`: a reference
    /// anywhere (here a later step's URL) or a standalone `std/check` step
    /// keeps full outputs.
    #[test]
    fn steps_read_last_detects_readers() {
        let step = |v: serde_json::Value| -> Step { serde_json::from_value(v).unwrap() };
        let plain = step(json!({"use": "std/http@v1", "with": {"url": "http://x/a"}}));
        let reader =
            step(json!({"use": "std/http@v1", "with": {"url": "http://x/${{ __last__.body }}"}}));
        let check = step(json!({"use": "std/check@v1", "with": {"status": 200}}));
        assert!(!steps_read_last(std::slice::from_ref(&plain)));
        assert!(steps_read_last(&[plain.clone(), reader]));
        assert!(steps_read_last(&[plain, check]));
    }

    /// `co_correct: true` (zrk semantics): a saturated pool queues permits
    /// instead of dropping them, so the stall surfaces as queue wait measured
    /// from the scheduled start — no throttled drop warning mid-run, and only
    /// the backlog left at the deadline lands in `dropped_iterations`.
    #[tokio::test]
    async fn arrival_co_correct_queues_instead_of_dropping() {
        let mut config = arrival(1, &[("1ms", 20.0), ("800ms", 20.0)]);
        config.arrival.as_mut().unwrap().co_correct = true;
        let lines = run_and_collect(vec![sleep_step(100)], config, false).await;
        assert!(
            !lines.iter().any(|l| l.text.contains("dropped iteration:")),
            "co_correct never drops mid-run: {lines:?}"
        );
        let wait = lines
            .iter()
            .find(|l| l.text.starts_with("engine_arrival_queue_wait_ms"))
            .unwrap_or_else(|| panic!("queue wait in summary: {lines:?}"));
        let max_ms: f64 = wait
            .text
            .split("max=")
            .nth(1)
            .and_then(|v| {
                v.trim_end_matches(|c: char| !c.is_ascii_digit())
                    .split("ms")
                    .next()
            })
            .unwrap()
            .parse()
            .unwrap();
        assert!(max_ms >= 300.0, "backlog must read as queue wait: {wait:?}");
        let dropped = lines
            .iter()
            .find(|l| l.text.starts_with("dropped_iterations"))
            .unwrap_or_else(|| panic!("dropped_iterations in summary: {lines:?}"));
        assert!(
            !dropped.text.contains(": 0 "),
            "unserved backlog at the deadline is counted: {dropped:?}"
        );
    }

    /// Regression: the dispatcher wakes on a ~1ms timer and emits the permits
    /// due since its last wake back-to-back. With a 1-deep permit channel the
    /// second permit of each burst read as "every VU busy" and was dropped
    /// while most of the pool sat idle (10k it/s served ~700/s). 2000 it/s
    /// against 16 workers doing ~1ms iterations is well under capacity, so
    /// almost nothing may drop.
    #[tokio::test]
    async fn arrival_bursts_under_capacity_are_not_dropped() {
        let config = arrival(16, &[("1ms", 2000.0), ("400ms", 2000.0)]);
        let lines = run_and_collect(vec![sleep_step(1)], config, false).await;
        let line = lines
            .iter()
            .find(|l| l.text.starts_with("dropped_iterations"))
            .unwrap_or_else(|| panic!("dropped_iterations in summary: {lines:?}"));
        let dropped: u64 = line
            .text
            .split(':')
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let iters = iteration_count(&lines);
        assert!(
            iters >= 600,
            "expected ≈800 served iterations, got {iters} ({dropped} dropped)"
        );
        assert!(
            dropped * 20 <= iters,
            "under-capacity run dropped {dropped} of {} permits",
            iters + dropped
        );
    }

    /// Coordinated-omission tracking: every served arrival permit records
    /// its scheduled→actual delay and the full from-scheduled iteration
    /// latency — one sample per iteration in each histogram.
    #[tokio::test]
    async fn arrival_records_queue_wait_and_iteration_latency() {
        let config = arrival(4, &[("300ms", 20.0)]);
        let lines = run_and_collect(vec![sleep_step(10)], config, false).await;
        let iters = iteration_count(&lines);
        for name in [
            "engine_arrival_queue_wait_ms",
            "engine_arrival_iteration_ms",
        ] {
            let line = lines
                .iter()
                .find(|l| l.text.starts_with(name))
                .unwrap_or_else(|| panic!("{name} in summary: {lines:?}"));
            assert!(
                line.text.contains(&format!("count={iters}")),
                "one {name} sample per iteration ({iters}): {line:?}"
            );
        }
    }

    /// Under saturation the queue wait shows the delay the server-side
    /// latency cannot: two workers on 200ms steps at 30 it/s — permits wait
    /// roughly one iteration each while the request path itself is instant.
    #[tokio::test]
    async fn arrival_queue_wait_grows_under_saturation() {
        let config = arrival(2, &[("500ms", 30.0)]);
        let lines = run_and_collect(vec![sleep_step(200)], config, false).await;
        let line = lines
            .iter()
            .find(|l| l.text.starts_with("engine_arrival_queue_wait_ms"))
            .unwrap_or_else(|| panic!("queue wait in summary: {lines:?}"));
        // avg=XX.XXms — with 15 wanted iterations over 500ms and a ~200ms
        // service time on 2 workers, the mean wait is on the order of the
        // step duration, not the sub-millisecond pickup of an idle pool.
        let avg: f64 = line
            .text
            .split_whitespace()
            .find_map(|t| t.strip_prefix("avg=")?.strip_suffix("ms"))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("avg in {line:?}"));
        assert!(
            avg > 20.0,
            "saturation must show up as queue wait: {line:?}"
        );
        // The iteration latency is at least the step duration plus the wait.
        let iter_line = lines
            .iter()
            .find(|l| l.text.starts_with("engine_arrival_iteration_ms"))
            .unwrap();
        let min: f64 = iter_line
            .text
            .split_whitespace()
            .find_map(|t| t.strip_prefix("min=")?.strip_suffix("ms"))
            .and_then(|v| v.parse().ok())
            .unwrap();
        assert!(
            min >= 200.0,
            "iteration latency includes the body: {iter_line:?}"
        );
    }

    /// Broken load profiles fail fast with a clear error, before any VU runs.
    #[tokio::test]
    async fn stages_and_arrival_together_is_a_clean_error() {
        let mut config = staged(&[("1s", 2)]);
        config.arrival = arrival(2, &[("1s", 1.0)]).arrival;
        let lines = run_and_collect(vec![sleep_step(1)], config, false).await;
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("invalid load configuration")
                    && l.text.contains("mutually exclusive")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.text.starts_with("Starting")),
            "no VUs must start: {lines:?}"
        );
    }

    #[tokio::test]
    async fn arrival_without_max_vus_is_a_clean_error() {
        let lines = run_and_collect(vec![sleep_step(1)], arrival(0, &[("1s", 5.0)]), false).await;
        assert!(
            lines.iter().any(
                |l| l.text.contains("invalid load configuration") && l.text.contains("max_vus")
            ),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn stage_with_zero_or_garbage_duration_is_a_clean_error() {
        for bad in ["0s", "soon"] {
            let lines = run_and_collect(vec![sleep_step(1)], staged(&[(bad, 2)]), false).await;
            assert!(
                lines
                    .iter()
                    .any(|l| l.text.contains("invalid load configuration")
                        && l.text.contains("stages[0]")),
                "duration '{bad}': {lines:?}"
            );
        }
    }

    /// End-to-end WebSocket flow through the VU loop: a Live Connection is
    /// usable across steps, custom ws metrics fold into the summary, and the
    /// iteration-end drain lets every iteration reconnect cleanly.
    #[tokio::test]
    async fn run_steps_websocket_live_connection_and_metrics() {
        use futures_util::{SinkExt as _, StreamExt as _};

        // Minimal echo server (accept loop → per-connection echo).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        crate::rt::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                crate::rt::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    while let Some(Ok(msg)) = ws.next().await {
                        match msg {
                            tokio_tungstenite::tungstenite::Message::Text(t) => {
                                let echo = tokio_tungstenite::tungstenite::Message::Text(t);
                                if ws.send(echo).await.is_err() {
                                    break;
                                }
                            }
                            tokio_tungstenite::tungstenite::Message::Close(_) => break,
                            _ => {}
                        }
                    }
                });
            }
        });

        let steps = vec![
            Step {
                name: Some("open".into()),
                action: "std/ws-connect@v1".into(),
                with: Some(json!({ "url": url })),
                check: None,
                outputs: Some("feed".into()),
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("sub".into()),
                action: "std/ws-send@v1".into(),
                with: Some(json!({ "id": "${{ feed.id }}", "send": "sub-${seq}" })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("wait".into()),
                action: "std/ws-recv@v1".into(),
                with: Some(json!({ "id": "${{ feed.id }}", "until_contains": "sub-1" })),
                check: Some(json!({ "message_contains": "sub-1" })),
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            // No explicit close — the iteration-end drain must handle it.
            sleep_step(50),
        ];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, false).await;

        assert!(
            !lines
                .iter()
                .any(|l| l.text.contains("[check]") && l.text.contains("FAIL")),
            "no failing checks expected: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.text.starts_with("ws_msgs_sent")),
            "custom counter in summary: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.text.starts_with("ws_msg_rtt") && l.text.contains("count=")),
            "RTT histogram in summary: {lines:?}"
        );
        // The handshake feeds the shared latency histogram.
        assert!(lines
            .iter()
            .any(|l| l.text.starts_with("http_req_duration")));
    }

    /// End-to-end gRPC flow through the VU loop: a Live Channel + stream are
    /// usable across steps (schema via reflection), and the custom grpc
    /// metrics fold into the summary lines.
    #[tokio::test]
    async fn run_steps_grpc_live_channel_and_metrics() {
        let port = crate::testsupport::start_echo_server().await;
        let url = format!("grpc://127.0.0.1:{port}");

        let steps = vec![
            Step {
                name: Some("connect".into()),
                action: "std/grpc-connect@v1".into(),
                with: Some(json!({ "url": url, "reflection": true })),
                check: None,
                outputs: Some("conn".into()),
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("unary".into()),
                action: "std/grpc-call@v1".into(),
                with: Some(json!({
                    "id": "${{ conn.id }}",
                    "method": "perfscale.test.v1.Echo/Unary",
                    "payload": { "message": "ping-${seq}" },
                })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("open".into()),
                action: "std/grpc-stream-open@v1".into(),
                with: Some(json!({
                    "id": "${{ conn.id }}",
                    "method": "perfscale.test.v1.Echo/Bidi",
                })),
                check: None,
                outputs: Some("stream".into()),
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("send".into()),
                action: "std/grpc-stream-send@v1".into(),
                with: Some(json!({
                    "id": "${{ stream.id }}",
                    "payload": { "message": "evt-${seq}" },
                    "repeat": 5,
                })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("recv".into()),
                action: "std/grpc-stream-recv@v1".into(),
                with: Some(json!({
                    "id": "${{ stream.id }}",
                    "until_contains": "evt-5",
                    "timeout": 5000,
                })),
                check: Some(json!({ "messages_count_gte": 5 })),
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            Step {
                name: Some("close".into()),
                action: "std/grpc-stream-close@v1".into(),
                with: Some(json!({ "id": "${{ stream.id }}" })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
        ];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(steps, config, false).await;

        assert!(
            !lines
                .iter()
                .any(|l| l.text.contains("[check]") && l.text.contains("FAIL")),
            "no failing checks expected: {lines:?}"
        );
        for metric in [
            "grpc_req_duration",
            "grpc_msgs_sent",
            "grpc_msgs_received",
            "grpc_req_failed",
        ] {
            assert!(
                lines.iter().any(|l| l.text.starts_with(metric)),
                "{metric} in summary: {lines:?}"
            );
        }
        assert!(
            lines
                .iter()
                .any(|l| l.text.starts_with("grpc_msg_rtt") && l.text.contains("count=")),
            "RTT histogram in summary: {lines:?}"
        );
    }

    // -----------------------------------------------------------------
    // run_native — before / variables
    // -----------------------------------------------------------------

    fn log_step(name: &str, message: &str, outputs: Option<&str>) -> Step {
        Step {
            name: Some(name.into()),
            action: "std/log@v1".into(),
            with: Some(json!({ "message": message })),
            check: None,
            outputs: outputs.map(str::to_owned),
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }
    }

    /// `${{ inputs.* }}` (issue #11): the resolved values the CLI put on the
    /// run config are exposed as the `inputs` namespace in every context.
    #[tokio::test]
    async fn inputs_namespace_interpolates_in_steps() {
        let mut config = quick_run();
        config.input_values.insert("users".into(), json!(10));
        let steps = vec![log_step("i", "users=${{ inputs.users }}", None)];
        let lines = run_native_and_collect(steps, Vec::new(), Vec::new(), Map::new(), config).await;
        assert!(
            lines.iter().any(|l| l.text.contains("users=10")),
            "{lines:?}"
        );
    }

    /// Config extensions (issue #10): an extension key no loaded library
    /// claims is a run-start configuration error, not a silent pass.
    #[tokio::test]
    async fn unclaimed_config_extension_fails_the_run_at_start() {
        let mut config = quick_run();
        config
            .config_extensions
            .insert("itertions".into(), json!(5));
        let (_lines, outcome) = run_native_full(
            vec![sleep_step(10)],
            Vec::new(),
            Vec::new(),
            Map::new(),
            config,
        )
        .await;
        let err = outcome.config_error.expect("config error present");
        assert!(err.contains("unknown config key 'itertions'"), "{err}");
    }

    /// The validated extension blocks land in the run settings' `extensions`
    /// object — the guest's delivery channel.
    #[test]
    fn settings_json_carries_validated_extensions() {
        let mut config = RunConfig::default();
        config.config_extensions.insert(
            "configlib".into(),
            json!({ "endpoint": "https://api.test" }),
        );
        let s = super::build_library_settings(&config, &Value::Null, &SecretRegistry::new());
        let parsed: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(
            parsed["extensions"]["configlib"]["endpoint"],
            json!("https://api.test")
        );
    }

    async fn run_native_and_collect(
        steps: Vec<Step>,
        before: Vec<Step>,
        after: Vec<Step>,
        variables: Map<String, Value>,
        config: RunConfig,
    ) -> Vec<LogLine> {
        run_native_full(steps, before, after, variables, config)
            .await
            .0
    }

    /// Like [`run_native_and_collect`] but also returns the run outcome
    /// (thresholds gate results).
    async fn run_native_full(
        steps: Vec<Step>,
        before: Vec<Step>,
        after: Vec<Step>,
        variables: Map<String, Value>,
        config: RunConfig,
    ) -> (Vec<LogLine>, NativeRunOutcome) {
        let (tx, mut rx) = mpsc::channel(512);
        let handle = crate::rt::spawn(run_native(
            steps,
            before,
            after,
            config,
            variables,
            Map::new(),
            Vec::new(),
            false,
            tx,
            None,
        ));
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        let outcome = handle.await.unwrap();
        (lines, outcome)
    }

    /// Like [`run_native_full`] but with `shared_variables` declarations.
    async fn run_native_with_shared(
        steps: Vec<Step>,
        shared_variables: Map<String, Value>,
        config: RunConfig,
    ) -> (Vec<LogLine>, NativeRunOutcome) {
        let (tx, mut rx) = mpsc::channel(512);
        let handle = crate::rt::spawn(run_native(
            steps,
            Vec::new(),
            Vec::new(),
            config,
            Map::new(),
            shared_variables,
            Vec::new(),
            false,
            tx,
            None,
        ));
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        let outcome = handle.await.unwrap();
        (lines, outcome)
    }

    /// A shared-variable step referencing an undeclared name aborts the run
    /// before any VU starts, as a configuration error.
    #[tokio::test]
    async fn shared_variable_undeclared_name_fails_before_start() {
        let steps = vec![Step {
            name: Some("take order".into()),
            action: "std/get_shared_variable@v1".into(),
            with: Some(json!({ "name": "pending_orders" })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let (lines, outcome) = run_native_with_shared(steps, Map::new(), config).await;
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("invalid shared variable configuration")
                    && l.text
                        .contains("undeclared shared variable 'pending_orders'")),
            "{lines:?}"
        );
        assert!(outcome.config_error.is_some());
        assert!(
            !lines.iter().any(|l| l.text.starts_with("Starting")),
            "no VUs must start: {lines:?}"
        );
    }

    /// An op incompatible with the declared type (increment on a list) is
    /// likewise a pre-start configuration error.
    #[tokio::test]
    async fn shared_variable_op_type_mismatch_fails_before_start() {
        let steps = vec![Step {
            name: None,
            action: "std/set_shared_variable@v1".into(),
            with: Some(json!({ "name": "queue", "op": "increment", "value": 1 })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };
        let decls: Map<String, Value> = json!({ "queue": [] }).as_object().unwrap().clone();
        let (lines, outcome) = run_native_with_shared(steps, decls, config).await;
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("invalid shared variable configuration")
                    && l.text.contains("requires a number")),
            "{lines:?}"
        );
        assert!(outcome.config_error.is_some());
    }

    /// Declared shared variables run fine: the counter is seeded and shared
    /// across VUs of the run.
    #[tokio::test]
    async fn shared_variable_run_increments_a_seeded_counter() {
        let steps = vec![Step {
            name: Some("count".into()),
            action: "std/set_shared_variable@v1".into(),
            with: Some(
                json!({ "name": "shared_variable_run_increments_a_seeded_counter.n", "op": "increment", "value": 1 }),
            ),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let config = RunConfig {
            vus: 2,
            duration: "250ms".into(),
            ..Default::default()
        };
        let decls: Map<String, Value> =
            json!({ "shared_variable_run_increments_a_seeded_counter.n": 0 })
                .as_object()
                .unwrap()
                .clone();
        let (lines, outcome) = run_native_with_shared(steps, decls, config).await;
        assert!(outcome.config_error.is_none(), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("SHARED_VAR memory") && l.text.contains("increment")),
            "{lines:?}"
        );
    }

    /// A `before` step's `outputs` is exposed to test steps under `config.<name>`.
    #[tokio::test]
    async fn before_output_flows_into_test_steps_as_config() {
        // file-write is a convenient action whose output has known fields, but
        // a std/http against a mock is closer to the real story. Use file-read
        // to seed a value, then reference it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.txt");
        std::fs::write(&path, "example.com").unwrap();

        let before = vec![Step {
            name: Some("load host".into()),
            action: "std/file-read@v1".into(),
            with: Some(json!({ "path": path.to_str().unwrap() })),
            check: None,
            outputs: Some("cfg".into()),
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        // Test step logs the config value interpolated from the before output.
        let steps = vec![log_step("show", "host=${{ config.cfg.content }}", None)];

        let lines = run_native_and_collect(
            steps,
            before,
            Vec::new(),
            Map::new(),
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                // The `before` step reads a file — opt in explicitly (file
                // actions are fail-closed by default).
                allow_file_actions: true,
                ..Default::default()
            },
        )
        .await;

        assert!(
            lines.iter().any(|l| l.text == "host=example.com"),
            "config.cfg.content must interpolate into the test step: {lines:?}"
        );
    }

    /// Static `variables` are exposed to test steps under `vars.*`.
    #[tokio::test]
    async fn variables_flow_into_test_steps_as_vars() {
        let mut vars = Map::new();
        vars.insert("region".into(), json!("eu-west"));
        let steps = vec![log_step("show", "region=${{ vars.region }}", None)];

        let lines = run_native_and_collect(
            steps,
            Vec::new(),
            Vec::new(),
            vars,
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                ..Default::default()
            },
        )
        .await;
        assert!(lines.iter().any(|l| l.text == "region=eu-west"));
    }

    /// A `before` step can read `${{ vars.* }}`, and later `before` steps see
    /// earlier setup outputs under their own name.
    #[tokio::test]
    async fn before_steps_see_vars_and_prior_outputs() {
        let mut vars = Map::new();
        vars.insert("greeting".into(), json!("hello"));
        // Setup emits a marker referencing vars; we assert the setup log line.
        let before = vec![log_step("greet", "setup ${{ vars.greeting }}", Some("g"))];
        let steps = vec![sleep_step(1)];

        let lines = run_native_and_collect(
            steps,
            before,
            Vec::new(),
            vars,
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                ..Default::default()
            },
        )
        .await;
        assert!(lines.iter().any(|l| l.text == "setup hello"));
        assert!(lines.iter().any(|l| l.text.contains("setup step")));
    }

    /// A failing `before` step aborts the run before any VU starts.
    #[tokio::test]
    async fn failing_before_step_aborts_before_vus() {
        // std/http to an unlistenable port fails → setup fails.
        let before = vec![Step {
            name: Some("bad setup".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": "http://127.0.0.1:0/", "timeout": 1000 })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let steps = vec![log_step("should-not-run", "MUST NOT APPEAR", None)];

        let lines = run_native_and_collect(
            steps,
            before,
            Vec::new(),
            Map::new(),
            RunConfig {
                vus: 5,
                duration: "250ms".into(),
                ..Default::default()
            },
        )
        .await;

        assert!(
            lines.iter().any(|l| l.text.contains("Setup failed")),
            "expected a setup-failure line: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.text == "MUST NOT APPEAR"),
            "test steps must not run after setup failure"
        );
        assert!(
            !lines.iter().any(|l| l.text.starts_with("Starting")),
            "no VUs must be spawned after setup failure"
        );
    }

    /// `run_steps` is `run_native` with no setup — no setup banner, VUs run.
    #[tokio::test]
    async fn run_steps_is_run_native_without_setup() {
        let lines = run_and_collect(
            vec![sleep_step(1)],
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                ..Default::default()
            },
            false,
        )
        .await;
        assert!(!lines.iter().any(|l| l.text.contains("setup step")));
        assert!(lines.iter().any(|l| l.text.starts_with("Starting 1 VU")));
    }

    // -----------------------------------------------------------------
    // run_native — after / process cleanup
    // -----------------------------------------------------------------

    /// `after` steps run after the load, see `config.*` and `vars.*`, and a
    /// failing teardown step is logged but does not abort the rest
    /// (best-effort, unlike fail-fast `before`).
    #[tokio::test]
    async fn after_steps_run_after_load_with_config_and_vars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.txt");
        std::fs::write(&path, "example.com").unwrap();

        let before = vec![Step {
            name: Some("load host".into()),
            action: "std/file-read@v1".into(),
            with: Some(json!({ "path": path.to_str().unwrap() })),
            check: None,
            outputs: Some("cfg".into()),
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let mut vars = Map::new();
        vars.insert("region".into(), json!("eu"));
        let after = vec![
            log_step(
                "teardown",
                "after host=${{ config.cfg.content }} region=${{ vars.region }}",
                None,
            ),
            // A failing teardown step must not abort the remaining ones.
            Step {
                name: Some("boom".into()),
                action: "std/http@v1".into(),
                with: Some(json!({ "url": "http://127.0.0.1:0/", "timeout": 500 })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            log_step("teardown-2", "AFTER STILL RUNS", None),
        ];
        let steps = vec![sleep_step(1)];

        let lines = run_native_and_collect(
            steps,
            before,
            after,
            vars,
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                // The `before` step reads a file — opt in explicitly.
                allow_file_actions: true,
                ..Default::default()
            },
        )
        .await;

        assert!(
            lines
                .iter()
                .any(|l| l.text == "after host=example.com region=eu"),
            "after sees config and vars: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("teardown step 'boom' failed (continuing)")),
            "failing teardown is logged: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.text == "AFTER STILL RUNS"),
            "teardown continues after a failure: {lines:?}"
        );
        // Order: teardown happens after the VUs ran, before the final marker.
        let pos = |needle: &str| lines.iter().position(|l| l.text.contains(needle));
        let started = pos("Starting 1 VU").unwrap();
        let teardown = pos("after host=example.com").unwrap();
        let done = pos("Done —").unwrap();
        assert!(started < teardown && teardown < done);
    }

    /// `after` runs even when `before` fails — the failing setup may already
    /// have started something the teardown exists to clean up.
    #[tokio::test]
    async fn after_runs_even_when_before_fails() {
        let before = vec![Step {
            name: Some("bad setup".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": "http://127.0.0.1:0/", "timeout": 500 })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let after = vec![log_step("teardown", "AFTER ON SETUP FAILURE", None)];

        let lines = run_native_and_collect(
            vec![sleep_step(1)],
            before,
            after,
            Map::new(),
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                ..Default::default()
            },
        )
        .await;

        assert!(lines.iter().any(|l| l.text.contains("Setup failed")));
        assert!(lines.iter().any(|l| l.text == "AFTER ON SETUP FAILURE"));
        assert!(lines.iter().any(|l| l.text == "Done — setup error"));
        // Still no VUs — teardown must not resurrect the run.
        assert!(!lines.iter().any(|l| l.text.starts_with("Starting")));
    }

    /// Extract the pid a `sh -c 'echo pid=$$; ...'` child echoes into the run
    /// log (lines arrive with the `{step}: ` prefix).
    #[cfg(unix)]
    fn echoed_pid(lines: &[LogLine], prefix: &str) -> i32 {
        lines
            .iter()
            .find_map(|l| {
                l.text
                    .strip_prefix(prefix)
                    .and_then(|p| p.trim().parse().ok())
            })
            .unwrap_or_else(|| panic!("child echoed its pid with prefix '{prefix}': {lines:?}"))
    }

    /// `kill(pid, 0)` liveness probe — ESRCH (or an error other than EPERM)
    /// means the process is really gone, not a zombie.
    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        unsafe {
            if libc::kill(pid, 0) == 0 {
                true
            } else {
                std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            }
        }
    }

    /// A process started in `before` is stopped automatically at the end of
    /// the run even without an explicit `kill_process` step.
    #[cfg(unix)]
    #[tokio::test]
    async fn child_process_is_auto_killed_after_the_run() {
        let before = vec![Step {
            name: Some("keeper".into()),
            action: "std/child_process@v1".into(),
            with: Some(json!({
                "command": "sh",
                "args": ["-c", "echo pid=$$; sleep 300"],
            })),
            check: None,
            outputs: Some("keeper".into()),
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let steps = vec![sleep_step(1)];

        let lines = run_native_and_collect(
            steps,
            before,
            Vec::new(),
            Map::new(),
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                allow_process_actions: true,
                ..Default::default()
            },
        )
        .await;

        let pid = echoed_pid(&lines, "keeper: pid=");
        assert!(!pid_alive(pid), "pid {pid} survived the run");
        assert!(lines.iter().any(|l| l.text.starts_with("Done —")));
    }

    /// The typical process lifecycle: `before` starts a server, `after` stops
    /// it by its `outputs` name (the runner aliases the registry entry).
    #[cfg(unix)]
    #[tokio::test]
    async fn after_can_kill_a_process_by_its_outputs_name() {
        let before = vec![Step {
            name: Some("start server".into()),
            action: "std/child_process@v1".into(),
            with: Some(json!({
                "command": "sh",
                "args": ["-c", "echo pid=$$; sleep 300"],
            })),
            check: None,
            outputs: Some("keeper".into()),
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let after = vec![Step {
            name: Some("stop server".into()),
            action: "std/kill_process@v1".into(),
            with: Some(json!({ "name": "keeper" })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let steps = vec![sleep_step(1)];

        let lines = run_native_and_collect(
            steps,
            before,
            after,
            Map::new(),
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                allow_process_actions: true,
                ..Default::default()
            },
        )
        .await;

        let pid = echoed_pid(&lines, "start server: pid=");
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("sent TERM to 'keeper'")),
            "kill log line: {lines:?}"
        );
        assert!(!pid_alive(pid), "pid {pid} survived the run");
    }

    /// The run-level gate reaches `before` steps: without
    /// `allow_process_actions` a `child_process` setup step fails (and thus
    /// aborts the run before any VU).
    #[cfg(unix)]
    #[tokio::test]
    async fn child_process_in_before_requires_the_gate() {
        let before = vec![Step {
            name: Some("keeper".into()),
            action: "std/child_process@v1".into(),
            with: Some(json!({
                "command": "sh",
                "args": ["-c", "sleep 300"],
            })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];

        let lines = run_native_and_collect(
            vec![sleep_step(1)],
            before,
            Vec::new(),
            Map::new(),
            RunConfig {
                vus: 1,
                duration: "250ms".into(),
                ..Default::default()
            },
        )
        .await;

        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("allow_process_actions")),
            "gate error: {lines:?}"
        );
        assert!(lines.iter().any(|l| l.text.contains("Setup failed")));
        assert!(!lines.iter().any(|l| l.text.starts_with("Starting")));
    }

    // -----------------------------------------------------------------
    // run_native — std/thresholds@v1 gates (SQLite end to end)
    // -----------------------------------------------------------------

    /// Rate metrics are 0/1 invocation outcomes, NOT histogram samples (the
    /// HDR clamp would turn every 0 into a 1): they accumulate as
    /// total/failed pairs and print in k6's `http_req_failed` shape.
    #[test]
    fn metrics_rate_lines_and_counter_shadowing() {
        let mut m = Metrics::default();
        for failed in [false, false, false, true] {
            m.record_rate("db_query_failed", failed);
        }
        // A counter sharing the name is shadowed by the rate line.
        m.add_counters(json!({ "grpc_req_failed": 1.0 }).as_object().unwrap());
        m.record_rate("grpc_req_failed", true);

        let lines = m.summary_lines(2.0, 4, 1);
        assert!(
            lines.iter().any(|l| l == "db_query_failed: 25.00%"),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l == "grpc_req_failed: 100.00%"),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("grpc_req_failed: 1 ")),
            "shadowed counter line must be skipped: {lines:?}"
        );
    }

    /// The thresholds snapshot sees every metric kind: sample aggregates from
    /// the same histograms the summary prints, counters, and rate metrics.
    #[test]
    fn metric_snapshot_covers_samples_counters_and_rates() {
        let mut m = Metrics::default();
        m.record(&HttpSample {
            duration_ms: 10.0,
            status: 500,
            failed: true,
        });
        m.record(&HttpSample {
            duration_ms: 30.0,
            status: 200,
            failed: false,
        });
        m.add_counters(
            json!({ "db_query_duration": [12.0, 24.0], "db_errors": 2.0 })
                .as_object()
                .unwrap(),
        );
        m.record_rate("db_query_failed", false);
        m.record_rate("db_query_failed", true);

        let snap = m.metric_snapshot();
        let http = &snap["http_req_duration"];
        assert_eq!(http.kind, crate::step::thresholds::MetricKind::Sample);
        assert_eq!(http.count, 2.0);
        assert!((http.avg - 20.0).abs() < 0.5, "{http:?}");
        assert_eq!(snap["http_req_failed"].rate, 0.5);
        assert_eq!(snap["db_query_duration"].count, 2.0);
        assert_eq!(snap["db_errors"].count, 2.0);
        let rate = &snap["db_query_failed"];
        assert_eq!(rate.rate, 0.5);
        assert_eq!(rate.count, 2.0);
    }

    /// Per-invocation failure samples: the runner derives `db_query_failed`
    /// from `db_query_duration` emissions, 1 on failure / 0 on success.
    #[test]
    fn failed_samples_track_invocation_outcomes() {
        let mut m = Metrics::default();
        // 3 successes, 1 failure — the rate must equal failed/total
        // invocations, not anything sample-weighted.
        for failed in [false, false, false, true] {
            m.record_rate("db_query_failed", failed);
        }
        let snap = m.metric_snapshot();
        assert_eq!(snap["db_query_failed"].rate, 0.25);
        assert_eq!(snap["db_query_failed"].count, 4.0);
    }

    /// A `std/db-*` scenario on in-memory SQLite: connect + query per
    /// iteration. `query` is the SQL every iteration runs.
    fn sqlite_db_steps(query: &str) -> Vec<Step> {
        let step = |action: &str, with: Value, outputs: Option<&str>| Step {
            name: None,
            action: action.into(),
            with: Some(with),
            check: None,
            outputs: outputs.map(str::to_owned),
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        };
        vec![
            step(
                "std/db-connect@v1",
                json!({ "driver": "sqlite", "dsn": "sqlite::memory:" }),
                Some("conn"),
            ),
            step(
                "std/db-query@v1",
                json!({ "id": "${{ conn.id }}", "query": query }),
                None,
            ),
            // Throttle the loop so a 250ms run makes dozens, not thousands, of
            // queries — the suite runs many tests in parallel.
            sleep_step(20),
        ]
    }

    fn thresholds_step(with: Value, severity: Option<&str>, message: Option<&str>) -> Step {
        Step {
            name: Some("slo gate".into()),
            action: "std/thresholds@v1".into(),
            with: Some(with),
            check: None,
            outputs: None,
            severity: severity.map(str::to_owned),
            message: message.map(str::to_owned),
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }
    }

    /// Short fixed run for gate tests: enough iterations for rate/sample
    /// metrics, well under the old 1s floor.
    fn quick_run() -> RunConfig {
        RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        }
    }

    /// RFC 005 metrics: a run whose steps make `${alias.fn(...)}` calls ends
    /// with a machine-readable `libraries: {...}` summary line; a run without
    /// libraries emits none (byte-identical output to before).
    #[tokio::test]
    async fn library_calls_land_in_the_run_summary_line() {
        let libraries = vec![crate::library::LibraryRef {
            use_: "@std/random@v1".into(),
            sha256: None,
            r#as: None,
            capabilities: Some(Vec::new()),
            with: None,
            secret: None,
            allow: None,
            deny: None,
            log: None,
        }];
        let mut steps = sqlite_db_steps("SELECT ?");
        // `${…}` tokens expand in db bind params only (the SQL text is never
        // expanded) — the token lives in `params`.
        steps[1].with = Some(json!({
            "id": "${{ conn.id }}",
            "query": "SELECT ?",
            "params": ["${random.int(1,100)}"],
        }));
        let (tx, mut rx) = mpsc::channel(512);
        let handle = crate::rt::spawn(run_native(
            steps,
            Vec::new(),
            Vec::new(),
            quick_run(),
            Map::new(),
            Map::new(),
            libraries,
            false,
            tx,
            None,
        ));
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        handle.await.unwrap();

        let text: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
        let line = text
            .iter()
            .find(|t| t.starts_with("libraries: "))
            .expect("libraries summary line emitted");
        let parsed = crate::summary::parse_libraries_summary(line).expect("line parses");
        let random = &parsed["random"];
        assert!(random.calls > 0, "{random:?}");
        assert_eq!(random.errors, 0, "{random:?}");
        assert!(random.max_ms >= random.p95_ms && random.p95_ms >= random.p50_ms);
    }

    #[tokio::test]
    async fn run_without_libraries_emits_no_libraries_line() {
        let (lines, _) = run_native_full(
            sqlite_db_steps("SELECT 1"),
            Vec::new(),
            Vec::new(),
            Map::new(),
            quick_run(),
        )
        .await;
        assert!(
            !lines.iter().any(|l| l.text.starts_with("libraries:")),
            "no libraries declared → no libraries summary line"
        );
    }

    /// Passing gate: all queries succeed, every threshold met, the run
    /// summary gains a `thresholds: {"status":"pass",…}` line.
    #[tokio::test]
    async fn thresholds_passing_gate_on_sqlite() {
        let after = vec![thresholds_step(
            json!({
                "db_query_duration": ["p95<5000", "max<5000"],
                "db_query_failed": ["rate<0.05"],
                "db_errors": ["count==0"],
            }),
            None,
            None,
        )];
        let (lines, outcome) = run_native_full(
            sqlite_db_steps("SELECT 1"),
            Vec::new(),
            after,
            Map::new(),
            quick_run(),
        )
        .await;

        let t = outcome.thresholds.as_ref().expect("gate outcome present");
        assert_eq!(t.status, "pass", "{}", t.message);
        assert!(!outcome.thresholds_failed());
        assert!(t.violations.is_empty());

        // The failure-rate metric the runner derived is in the text summary…
        assert!(
            lines.iter().any(|l| l.text == "db_query_failed: 0.00%"),
            "{lines:?}"
        );
        // …and the machine-readable gate result follows the metric summary.
        let tline = lines
            .iter()
            .find(|l| l.text.starts_with("thresholds: "))
            .expect("thresholds summary line");
        let parsed = crate::summary::parse_thresholds(&tline.text).unwrap();
        assert_eq!(parsed.status, "pass");
        assert!(lines.iter().any(|l| l.text.contains("thresholds PASS")));
    }

    /// Failing gate: every query errors, so `rate<0.05` and `count==0` are
    /// violated — the outcome fails and the summary JSON carries status,
    /// message (with the custom suffix) and structured violations.
    #[tokio::test]
    async fn thresholds_failing_gate_fails_the_run() {
        let after = vec![thresholds_step(
            json!({
                "db_query_failed": ["rate<0.05"],
                "db_errors": ["count==0"],
            }),
            None, // default severity: fail
            Some("checkout SLO"),
        )];
        let (lines, outcome) = run_native_full(
            sqlite_db_steps("SELECT * FROM missing_table"),
            Vec::new(),
            after,
            Map::new(),
            quick_run(),
        )
        .await;

        let t = outcome.thresholds.as_ref().expect("gate outcome present");
        assert_eq!(t.status, "fail");
        assert!(outcome.thresholds_failed());
        assert_eq!(t.violations.len(), 2, "{:?}", t.violations);
        // rate over the derived db_query_failed samples is exactly
        // failed/total invocations — every invocation failed → 1.0.
        let rate_violation = t
            .violations
            .iter()
            .find(|v| v.metric == "db_query_failed")
            .unwrap();
        assert_eq!(rate_violation.expr, "rate<0.05");
        assert_eq!(rate_violation.actual, 1.0);
        assert!(
            t.message.contains("db_query_failed rate=1 ≥ 0.05"),
            "{}",
            t.message
        );
        assert!(t.message.contains("checkout SLO"), "{}", t.message);

        let tline = lines
            .iter()
            .find(|l| l.text.starts_with("thresholds: "))
            .expect("thresholds summary line");
        let parsed = crate::summary::parse_thresholds(&tline.text).unwrap();
        assert_eq!(parsed.status, "fail");
        assert_eq!(parsed.violations.len(), 2);
        assert!(
            lines.iter().any(|l| l.text == "db_query_failed: 100.00%"),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.text.contains("thresholds FAIL")),
            "{lines:?}"
        );
    }

    /// Warn gate: violations are reported but the run does not fail (exit
    /// zero semantics for CI advisories).
    #[tokio::test]
    async fn thresholds_warn_gate_does_not_fail_the_run() {
        let after = vec![thresholds_step(
            json!({ "db_errors": ["count==0"] }),
            Some("warn"),
            None,
        )];
        let (_lines, outcome) = run_native_full(
            sqlite_db_steps("SELECT * FROM missing_table"),
            Vec::new(),
            after,
            Map::new(),
            quick_run(),
        )
        .await;

        let t = outcome.thresholds.as_ref().expect("gate outcome present");
        assert_eq!(t.status, "warn");
        assert!(!outcome.thresholds_failed(), "warn must exit zero");
    }

    /// A gate on a metric the run never emitted is a hard config error — it
    /// fails the run rather than silently passing.
    #[tokio::test]
    async fn thresholds_unknown_metric_fails_the_run() {
        let after = vec![thresholds_step(
            json!({ "no_such_metric": ["p95<1"] }),
            None,
            None,
        )];
        let (lines, outcome) = run_native_full(
            sqlite_db_steps("SELECT 1"),
            Vec::new(),
            after,
            Map::new(),
            quick_run(),
        )
        .await;

        let t = outcome.thresholds.as_ref().expect("gate outcome present");
        assert_eq!(t.status, "fail");
        assert!(outcome.thresholds_failed());
        assert!(
            t.message.contains("unknown metric 'no_such_metric'"),
            "{}",
            t.message
        );
        // The error lists the metrics that ARE present.
        assert!(t.message.contains("db_query_duration"), "{}", t.message);
        assert!(
            lines.iter().any(|l| l.text.contains("unknown metric")),
            "{lines:?}"
        );
    }

    /// The `severity`/`message` step-level fields reach the action (merged
    /// into its params by the runner), and `message` is interpolated.
    #[tokio::test]
    async fn thresholds_step_level_severity_and_interpolated_message() {
        let mut vars = Map::new();
        vars.insert("gate_name".into(), json!("nightly SLO"));
        let after = vec![thresholds_step(
            json!({ "db_errors": ["count==0"] }),
            Some("info"),
            Some("${{ vars.gate_name }}"),
        )];
        let (_lines, outcome) = run_native_full(
            sqlite_db_steps("SELECT * FROM missing_table"),
            Vec::new(),
            after,
            vars,
            quick_run(),
        )
        .await;

        let t = outcome.thresholds.as_ref().expect("gate outcome present");
        assert_eq!(t.status, "info");
        assert!(!outcome.thresholds_failed());
        assert!(t.message.contains("nightly SLO"), "{}", t.message);
    }

    // -----------------------------------------------------------------
    // abort_on_fail / http_debug — k6-style mid-run abort + failure
    // diagnostics (k6 #6618)
    // -----------------------------------------------------------------

    fn abort_gate_step(with: Value, http_debug: Option<&str>) -> Step {
        let mut step = thresholds_step(with, None, None);
        step.abort_on_fail = true;
        step.http_debug = http_debug.map(str::to_owned);
        step
    }

    /// A violated `abort_on_fail` gate stops a long run early — wall clock
    /// far under the configured 30s — while `after:` teardown and the final
    /// thresholds result still run, exactly once (the monitor evaluates
    /// purely and never records).
    #[tokio::test]
    async fn abort_on_fail_stops_a_long_run_early() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let steps = vec![Step {
            name: Some("hit".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": server.uri(), "timeout": 2000 })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let after = vec![
            abort_gate_step(json!({ "http_req_failed": ["rate<0.5"] }), None),
            log_step("teardown", "AFTER RAN", None),
        ];
        let config = RunConfig {
            vus: 1,
            duration: "30s".into(),
            ..Default::default()
        };
        let t0 = Instant::now();
        let (lines, outcome) = run_native_full(steps, Vec::new(), after, Map::new(), config).await;
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_secs(15),
            "the gate must abort long before the 30s duration: {elapsed:?}"
        );
        let abort: Vec<&LogLine> = lines
            .iter()
            .filter(|l| l.text.contains("abort_on_fail"))
            .collect();
        assert_eq!(abort.len(), 1, "exactly one abort line: {lines:?}");
        assert!(abort[0].text.contains("stopping load early"), "{abort:?}");
        assert!(abort[0].text.contains("'slo gate'"), "{abort:?}");
        assert!(
            lines.iter().any(|l| l.text == "AFTER RAN"),
            "after: teardown still runs: {lines:?}"
        );
        let t = outcome.thresholds.expect("final gate result recorded");
        assert_eq!(t.status, "fail");
        assert_eq!(
            t.violations.len(),
            1,
            "the after: step is the single recorded gate result"
        );
    }

    /// A gate that never trips: the run lasts the full duration and the log
    /// carries no abort line — the monitor stays silent on normal finishes.
    #[tokio::test]
    async fn untripped_abort_gate_finishes_normally_without_abort_line() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let steps = vec![Step {
            name: Some("hit".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": server.uri() })),
            check: None,
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let after = vec![abort_gate_step(
            json!({ "http_req_failed": ["rate<0.5"] }),
            Some("error"),
        )];
        let config = RunConfig {
            vus: 1,
            duration: "400ms".into(),
            ..Default::default()
        };
        let t0 = Instant::now();
        let (lines, outcome) = run_native_full(steps, Vec::new(), after, Map::new(), config).await;
        let elapsed = t0.elapsed();

        assert!(
            elapsed >= Duration::from_millis(350),
            "no violation → the run lasts its full duration: {elapsed:?}"
        );
        assert!(
            !lines.iter().any(|l| l.text.contains("abort_on_fail")),
            "no abort line on a normal finish: {lines:?}"
        );
        // http_debug: error armed, but nothing failed → no diagnostics.
        assert!(
            !lines.iter().any(|l| l.text.starts_with("http_debug: ")),
            "successful exchanges emit no diagnostic JSON: {lines:?}"
        );
        let t = outcome.thresholds.expect("gate result recorded");
        assert_eq!(t.status, "pass", "{}", t.message);
    }

    /// `http_debug: error`: failed actions and failed checks each emit one
    /// masked diagnostic JSON line (VU id, iteration, interpolated request
    /// params incl. payload, response output incl. body); successful
    /// exchanges emit nothing.
    #[tokio::test]
    async fn http_debug_error_logs_failed_actions_and_checks_only() {
        unsafe {
            std::env::set_var("PERFSCALE_TEST_HTTP_DEBUG_SECRET", "topsecret-token");
        }
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ok"))
            .respond_with(ResponseTemplate::new(200).set_body_string("fine"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/boom"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server exploded"))
            .mount(&server)
            .await;

        let mk = |name: &str, with: Value, check: Value| Step {
            name: Some(name.into()),
            action: "std/http@v1".into(),
            with: Some(with),
            check: Some(check),
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        };
        let steps = vec![
            mk(
                "ok",
                json!({ "url": format!("{}/ok", server.uri()) }),
                json!({ "status": 200 }),
            ),
            mk(
                "boom",
                json!({
                    "method": "POST",
                    "url": format!("{}/boom", server.uri()),
                    "body": {
                        "token": "t-${{ __iter__ }}",
                        "api_key": "${{ env.PERFSCALE_TEST_HTTP_DEBUG_SECRET }}",
                    },
                }),
                json!({ "status": 201 }),
            ),
        ];
        // Half the requests fail; the 0.4 bound trips well clear of the
        // abort-time fluctuation around 0.5.
        let after = vec![abort_gate_step(
            json!({ "http_req_failed": ["rate<0.4"] }),
            Some("error"),
        )];
        let config = RunConfig {
            vus: 1,
            duration: "30s".into(),
            ..Default::default()
        };
        let (lines, outcome) = run_native_full(steps, Vec::new(), after, Map::new(), config).await;
        assert!(outcome.thresholds_failed());

        let diag_lines: Vec<&str> = lines
            .iter()
            .filter_map(|l| l.text.strip_prefix("http_debug: "))
            .collect();
        assert!(!diag_lines.is_empty(), "diagnostics emitted: {lines:?}");
        // Every line is valid JSON and belongs to the failing step only.
        let diags: Vec<Value> = diag_lines
            .iter()
            .map(|s| serde_json::from_str(s).expect("diagnostic line is JSON"))
            .collect();
        assert!(
            diags.iter().all(|d| d["step"] == "boom"),
            "the passing step/checks emit nothing: {diags:?}"
        );

        // Failed action: request payload (interpolated) + response body.
        let action = diags
            .iter()
            .find(|d| d["action"] == "std/http@v1")
            .expect("failed-action diagnostic");
        assert_eq!(action["vu"], 1);
        assert!(action["iteration"].as_u64().unwrap() >= 1);
        assert_eq!(action["response"]["status"], 500);
        assert_eq!(action["response"]["body"], "server exploded");
        let token = action["request"]["body"]["token"]
            .as_str()
            .expect("interpolated request payload present");
        assert!(token.starts_with("t-"), "{token}");

        // Failed check: check details + the response the check ran against.
        let check = diags
            .iter()
            .find(|d| d["action"] == "std/check@v1")
            .expect("failed-check diagnostic");
        assert_eq!(check["vu"], 1);
        assert_eq!(check["checks"]["status"], 201);
        assert!(
            check["failed_checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("status==201")),
            "{check}"
        );
        assert_eq!(check["response"]["body"], "server exploded");

        // The secret-masked pipeline applies to diagnostics too: the resolved
        // `${{ env.* }}` value never appears in cleartext (the failed-action
        // line carries it masked in the request payload; the check line
        // simply never contains it).
        for line in &diag_lines {
            assert!(!line.contains("topsecret-token"), "masked: {line}");
        }
        assert!(
            diag_lines.iter().any(|l| l.contains("***")),
            "the request payload's secret is masked: {diag_lines:?}"
        );
    }

    /// Without `http_debug` on the gate, failures produce their usual error
    /// lines and nothing else — no diagnostic JSON.
    #[tokio::test]
    async fn abort_gate_without_http_debug_emits_no_diagnostics() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let steps = vec![Step {
            name: Some("hit".into()),
            action: "std/http@v1".into(),
            with: Some(json!({ "url": server.uri() })),
            check: Some(json!({ "status": 200 })),
            outputs: None,
            severity: None,
            message: None,
            abort_on_fail: false,
            http_debug: None,
            condition: None,
            labels: None,
        }];
        let after = vec![abort_gate_step(
            json!({ "http_req_failed": ["rate<0.5"] }),
            None,
        )];
        let config = RunConfig {
            vus: 1,
            duration: "30s".into(),
            ..Default::default()
        };
        let (lines, outcome) = run_native_full(steps, Vec::new(), after, Map::new(), config).await;
        assert!(outcome.thresholds_failed());
        assert!(
            !lines.iter().any(|l| l.text.starts_with("http_debug: ")),
            "no diagnostics without http_debug: {lines:?}"
        );
        // The usual error lines are still there.
        assert!(
            lines.iter().any(|l| l.text.contains("[check] hit")),
            "{lines:?}"
        );
    }

    /// Miscombined abort-gate fields are configuration errors, failing before
    /// any VU starts — the same rules `perfscale lint` reports.
    #[tokio::test]
    async fn abort_gate_misconfiguration_fails_before_the_run() {
        let cases: Vec<(Vec<Step>, Vec<Step>, &str)> = vec![
            // abort_on_fail on a non-thresholds after step
            (
                Vec::new(),
                vec![{
                    let mut s = log_step("hit", "x", None);
                    s.action = "std/http@v1".into();
                    s.with = Some(json!({ "url": "http://localhost/" }));
                    s.abort_on_fail = true;
                    s
                }],
                "only apply to `std/thresholds@v1`",
            ),
            // http_debug without abort_on_fail
            (
                Vec::new(),
                vec![{
                    let mut s =
                        thresholds_step(json!({ "http_req_failed": ["rate<0.5"] }), None, None);
                    s.http_debug = Some("error".into());
                    s
                }],
                "requires `abort_on_fail: true`",
            ),
            // unknown http_debug mode
            (
                Vec::new(),
                vec![{
                    let mut s = abort_gate_step(json!({ "http_req_failed": ["rate<0.5"] }), None);
                    s.http_debug = Some("verbose".into());
                    s
                }],
                "unknown http_debug 'verbose'",
            ),
            // abort gate in the test's step list instead of after:
            (
                vec![abort_gate_step(
                    json!({ "http_req_failed": ["rate<0.5"] }),
                    None,
                )],
                Vec::new(),
                "only valid on `std/thresholds@v1` steps in the `after:` block",
            ),
            // abort_on_fail with an advisory severity
            (
                Vec::new(),
                vec![{
                    let mut s = abort_gate_step(json!({ "http_req_failed": ["rate<0.5"] }), None);
                    s.severity = Some("warn".into());
                    s
                }],
                "requires `severity: fail`",
            ),
        ];
        for (mut steps, after, needle) in cases {
            steps.push(sleep_step(10));
            let (lines, outcome) =
                run_native_full(steps, Vec::new(), after, Map::new(), quick_run()).await;
            let err = outcome
                .config_error
                .unwrap_or_else(|| panic!("config error expected for '{needle}'"));
            assert!(err.contains(needle), "'{needle}' not in: {err}");
            assert!(
                !lines.iter().any(|l| l.text.starts_with("Starting")),
                "no VUs must start for '{needle}': {lines:?}"
            );
        }
    }

    // -----------------------------------------------------------------
    // During-run metrics streaming (metrics_tx + report.during_run)
    // -----------------------------------------------------------------

    /// Run `run_native` with a snapshot channel attached, collecting log
    /// lines first, then the buffered snapshots (few per run — the 512-slot
    /// buffer holds them all, and the pump's sender is dropped when the VU
    /// phase ends, so the channel is closed by the time `run_native` returns).
    async fn run_native_streaming(
        steps: Vec<Step>,
        config: RunConfig,
    ) -> (Vec<LogLine>, Vec<crate::report::MetricSnapshot>) {
        let (tx, mut rx) = mpsc::channel(512);
        let (mtx, mut mrx) = mpsc::channel(512);
        let handle = crate::rt::spawn(run_native(
            steps,
            Vec::new(),
            Vec::new(),
            config,
            Map::new(),
            Map::new(),
            Vec::new(),
            true, // quiet — the request firehose is irrelevant here
            tx,
            Some(mtx),
        ));
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        handle.await.unwrap();
        let mut snaps = Vec::new();
        while let Ok(s) = mrx.try_recv() {
            snaps.push(s);
        }
        (lines, snaps)
    }

    #[tokio::test]
    async fn run_native_streams_cumulative_snapshots_when_during_run() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let steps = vec![
            Step {
                name: Some("hit".into()),
                action: "std/http@v1".into(),
                with: Some(json!({ "url": server.uri() })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            },
            sleep_step(50),
        ];
        let config = RunConfig {
            vus: 1,
            duration: "800ms".into(),
            report: Some(crate::report::ReportRunConfig {
                during_run: true,
                interval_ms: 200,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_lines, snaps) = run_native_streaming(steps, config).await;

        assert!(
            snaps.len() >= 2,
            "expected ≥2 snapshots over an 800ms run, got {}",
            snaps.len()
        );
        // Timestamps strictly increase; counts are cumulative.
        assert!(
            snaps.windows(2).all(|w| w[1].ts_ms > w[0].ts_ms),
            "snapshot timestamps must be monotonic"
        );
        let counts: Vec<f64> = snaps
            .iter()
            .filter_map(|s| s.metrics.get("http_req_duration"))
            .map(|a| a.count)
            .collect();
        assert!(
            counts.windows(2).all(|w| w[1] >= w[0]),
            "cumulative counts never shrink: {counts:?}"
        );
        assert!(
            counts.last().copied().unwrap_or(0.0) > 0.0,
            "requests recorded during the run"
        );
        // The failure-rate family rides along in the same snapshot.
        assert!(snaps
            .last()
            .unwrap()
            .metrics
            .contains_key("http_req_failed"));
    }

    /// Issue #12: snapshots carry run identity, run/step labels, HDR bucket
    /// counts, and the channel ends with a terminal cumulative snapshot.
    #[tokio::test]
    async fn run_native_streams_labeled_series_with_buckets_and_a_terminal_snapshot() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let steps = vec![
            Step {
                name: Some("hit".into()),
                action: "std/http@v1".into(),
                with: Some(json!({ "url": server.uri() })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                labels: Some(
                    [("channel".to_string(), "book".to_string())]
                        .into_iter()
                        .collect(),
                ),
                condition: None,
            },
            sleep_step(50),
        ];
        let mut run_labels = Map::new();
        run_labels.insert("testid".into(), Value::String("smoke-1".into()));
        let config = RunConfig {
            vus: 1,
            duration: "800ms".into(),
            report: Some(crate::report::ReportRunConfig {
                during_run: true,
                interval_ms: 200,
                labels: run_labels,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_lines, snaps) = run_native_streaming(steps, config).await;

        assert!(snaps.len() >= 2, "snapshots streamed: {}", snaps.len());
        let last = snaps.last().unwrap();
        // Terminal marker + run identity on the final cumulative snapshot.
        assert!(last.terminal, "the last snapshot is the terminal one");
        assert!(snaps[..snaps.len() - 1].iter().all(|s| !s.terminal));
        assert!(!last.run_id.is_empty(), "engine-generated run id");
        assert!(last.started_ms > 0);
        assert_eq!(last.labels["testid"], Value::String("smoke-1".into()));
        // Non-terminal snapshots carry the identity too.
        assert!(snaps.iter().all(|s| s.run_id == last.run_id));

        // Label-aware series: the step's label rides its metrics.
        let lat = last
            .series
            .iter()
            .find(|s| s.name == "http_req_duration")
            .expect("labeled duration series present");
        assert_eq!(lat.labels.get("channel").map(String::as_str), Some("book"));
        // HDR bucket counts sum to the series' sample count.
        let bucket_total: u64 = lat.buckets.iter().map(|b| b.count).sum();
        assert_eq!(bucket_total as f64, lat.agg.count, "buckets == HDR count");
        assert!(bucket_total > 0);
        // The failure-rate series rides along, labeled the same way.
        let failed = last
            .series
            .iter()
            .find(|s| s.name == "http_req_failed")
            .expect("labeled rate series");
        assert_eq!(
            failed.labels.get("channel").map(String::as_str),
            Some("book")
        );
    }

    /// A trusted embedder pins the run id (perfscaled workers of one logical
    /// run share it); standalone runs keep a generated UUID.
    #[tokio::test]
    async fn run_id_override_rides_every_snapshot() {
        let config = RunConfig {
            vus: 1,
            duration: "300ms".into(),
            run_id_override: Some("run-from-controlplane".into()),
            report: Some(crate::report::ReportRunConfig {
                during_run: true,
                interval_ms: 100,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_lines, snaps) = run_native_streaming(vec![sleep_step(20)], config).await;
        assert!(!snaps.is_empty());
        assert!(
            snaps.iter().all(|s| s.run_id == "run-from-controlplane"),
            "override on every snapshot"
        );
        let default_config = RunConfig {
            vus: 1,
            duration: "300ms".into(),
            report: Some(crate::report::ReportRunConfig {
                during_run: true,
                interval_ms: 100,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_lines, snaps) = run_native_streaming(vec![sleep_step(20)], default_config).await;
        assert!(
            snaps.iter().all(|s| s.run_id != "run-from-controlplane"),
            "standalone runs generate their own id"
        );
    }

    /// Reserved engine labels (`run_id`, `worker`) are fail-fast at every
    /// level — run labels and step labels.
    #[tokio::test]
    async fn reserved_labels_fail_the_run_before_it_starts() {
        let mut run_labels = Map::new();
        run_labels.insert("worker".into(), Value::String("3".into()));
        let config = RunConfig {
            vus: 1,
            duration: "200ms".into(),
            report: Some(crate::report::ReportRunConfig {
                labels: run_labels,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_lines, outcome) = run_native_full(
            vec![sleep_step(10)],
            Vec::new(),
            Vec::new(),
            Map::new(),
            config,
        )
        .await;
        let err = outcome.config_error.expect("reserved run label fails fast");
        assert!(err.contains("reserved"), "{err}");

        let mut step = sleep_step(10);
        step.labels = Some(
            [("run_id".to_string(), "mine".to_string())]
                .into_iter()
                .collect(),
        );
        let (_lines, outcome) =
            run_native_full(vec![step], Vec::new(), Vec::new(), Map::new(), quick_run()).await;
        let err = outcome
            .config_error
            .expect("reserved step label fails fast");
        assert!(err.contains("reserved"), "{err}");
    }

    #[tokio::test]
    async fn run_native_without_during_run_keeps_the_channel_silent() {
        for report in [None, Some(crate::report::ReportRunConfig::default())] {
            let config = RunConfig {
                vus: 1,
                duration: "250ms".into(),
                report,
                ..Default::default()
            };
            let (_lines, snaps) = run_native_streaming(vec![sleep_step(100)], config).await;
            assert!(
                snaps.is_empty(),
                "no report block / during_run off → zero overhead path"
            );
        }
    }

    /// With `gpu.enabled` AND `report.during_run`, every snapshot carries
    /// the GPU gauge samples taken since the previous one — a cursor over
    /// the session's live buffer, so the union of per-snapshot deltas is
    /// the whole (streamed) timeline with no duplicates.
    #[tokio::test]
    #[serial_test::serial]
    async fn run_native_streams_gpu_samples_when_gpu_and_during_run() {
        crate::gpu::register_gpu_collector(Arc::new(FakeGpuCollector));
        let config = RunConfig {
            report: Some(crate::report::ReportRunConfig {
                during_run: true,
                interval_ms: 500,
                ..Default::default()
            }),
            duration: "1.5s".into(),
            ..gpu_config("runner-fake") // 100ms GPU sampling
        };
        let (_lines, snaps) = run_native_streaming(vec![sleep_step(50)], config).await;

        assert!(
            snaps.len() >= 2,
            "snapshots over a 1.5s run: {}",
            snaps.len()
        );
        let streamed: Vec<&crate::gpu::GpuSample> =
            snaps.iter().flat_map(|s| s.gpu.iter()).collect();
        assert!(
            streamed.len() >= 10,
            "1.5s at 100ms sampling ≈ 15 (last partial window is lost at run end): {}",
            streamed.len()
        );
        assert!(
            streamed.iter().all(|s| s.utilization_pct == Some(73.0)),
            "fake collector's samples stream through"
        );
        // Point-in-time gauges: each keeps the collector's ts, at or below
        // its snapshot's tick ts.
        assert!(snaps
            .iter()
            .all(|s| s.gpu.iter().all(|g| (g.ts_ms as i64) <= s.ts_ms)));
        // The cursor semantics: every sample streams exactly once.
        let mut tss: Vec<u64> = streamed.iter().map(|s| s.ts_ms).collect();
        let total = tss.len();
        tss.sort_unstable();
        tss.dedup();
        assert_eq!(tss.len(), total, "each GPU sample streams exactly once");

        // And the end-of-run gpu summary still lands, unchanged.
        // (Both consume the same buffer; streaming never drains it.)
    }

    /// Without `gpu.enabled` the snapshot's `gpu` field stays empty — no
    /// GPU overhead and no wire payload when there is nothing to sample.
    #[tokio::test]
    async fn run_native_without_gpu_streams_empty_gpu_deltas() {
        let config = RunConfig {
            vus: 1,
            duration: "500ms".into(),
            report: Some(crate::report::ReportRunConfig {
                during_run: true,
                interval_ms: 200,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_lines, snaps) = run_native_streaming(vec![sleep_step(100)], config).await;
        assert!(!snaps.is_empty());
        assert!(snaps.iter().all(|s| s.gpu.is_empty()));
    }

    /// Liveness for silent-step runs: a run whose steps record no metric
    /// samples at all (a sleep-only loop — same shape as a pure-LLM run
    /// before its first completion) still streams from the first interval,
    /// because every snapshot carries the iterations/VU progress gauges and
    /// therefore flattens to a non-empty sample batch.
    #[tokio::test]
    async fn run_native_streams_progress_gauges_without_recorded_samples() {
        let config = RunConfig {
            vus: 2,
            duration: "700ms".into(),
            report: Some(crate::report::ReportRunConfig {
                during_run: true,
                interval_ms: 200,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_lines, snaps) = run_native_streaming(vec![sleep_step(150)], config).await;

        assert!(
            snaps.len() >= 2,
            "expected ≥2 snapshots over a 700ms run, got {}",
            snaps.len()
        );
        // No step ever recorded a sample: the metrics map is empty on every
        // snapshot, yet each one still flattens to the two gauge samples —
        // the very first interval included.
        for snap in &snaps {
            assert!(
                snap.metrics.is_empty(),
                "sleep-only run records no samples: {:?}",
                snap.metrics.keys().collect::<Vec<_>>()
            );
            assert_eq!(snap.vus, 2, "fixed profile reports the configured VUs");
            let samples = crate::report::snapshot_to_samples(snap, &serde_json::Map::new());
            assert_eq!(
                samples.len(),
                2,
                "gauges alone keep the batch non-empty: {samples:?}"
            );
            assert!(samples
                .iter()
                .any(|s| s.metric == "perfscale_iterations_completed"));
            assert!(samples.iter().any(|s| s.metric == "perfscale_vus"));
        }
        // Iterations are cumulative and the run did make progress.
        let iters: Vec<u64> = snaps.iter().map(|s| s.iterations_completed).collect();
        assert!(
            iters.windows(2).all(|w| w[1] >= w[0]),
            "cumulative iterations never shrink: {iters:?}"
        );
        assert!(*iters.last().unwrap() > 0, "iterations happened: {iters:?}");
    }

    // --- frozen run settings handed to libraries (RFC 005 phase 3.5) ------

    #[test]
    fn library_settings_fixed_profile_shape() {
        let config = RunConfig {
            vus: 10,
            duration: "5m".into(),
            seed: Some(42),
            ..Default::default()
        };
        let s = super::build_library_settings(
            &config,
            &json!({ "region": "eu-central" }),
            &SecretRegistry::new(),
        );
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["vus"], 10);
        assert_eq!(v["duration_ms"], 300_000);
        assert_eq!(v["seed"], 42);
        assert!(v["stages"].is_null(), "fixed profile carries no stages");
        assert!(v["arrival"].is_null());
        assert_eq!(v["variables"]["region"], "eu-central");
    }

    #[test]
    fn library_settings_staged_profile_nulls_the_fixed_fields() {
        let config = RunConfig {
            stages: vec![
                crate::step::VuStage {
                    duration: "30s".into(),
                    target: 5,
                },
                crate::step::VuStage {
                    duration: "1m".into(),
                    target: 0,
                },
            ],
            ..Default::default()
        };
        let s = super::build_library_settings(&config, &json!({}), &SecretRegistry::new());
        let v: Value = serde_json::from_str(&s).unwrap();
        assert!(v["vus"].is_null());
        assert!(v["duration_ms"].is_null());
        assert!(v["seed"].is_null(), "no seed configured");
        assert_eq!(
            v["stages"],
            json!([
                { "duration_ms": 30_000, "target": 5 },
                { "duration_ms": 60_000, "target": 0 },
            ])
        );
        assert!(v["arrival"].is_null());
        assert_eq!(v["variables"], json!({}));
    }

    #[test]
    fn library_settings_arrival_profile_shape() {
        let config = RunConfig {
            arrival: Some(Box::new(crate::step::ArrivalConfig {
                max_vus: 20,
                co_correct: false,
                pre_allocated_vus: Some(2),
                stages: vec![crate::step::RateStage {
                    duration: "90s".into(),
                    rate: 10.0,
                }],
            })),
            ..Default::default()
        };
        let s = super::build_library_settings(&config, &Value::Null, &SecretRegistry::new());
        let v: Value = serde_json::from_str(&s).unwrap();
        assert!(v["vus"].is_null());
        assert!(v["stages"].is_null());
        assert_eq!(v["arrival"]["max_vus"], 20);
        assert_eq!(v["arrival"]["pre_allocated_vus"], 2);
        assert_eq!(
            v["arrival"]["stages"],
            json!([{ "duration_ms": 90_000, "rate": 10.0 }])
        );
    }

    #[test]
    fn library_settings_resolve_env_variables_into_the_secret_registry() {
        // Libraries receive the resolved value, so the run log must mask it
        // — resolving through Context interpolation records it.
        unsafe {
            std::env::set_var("PERFSCALE_TEST_LIB_SETTINGS_ENV", "s3cr3t-t0ken");
        }
        let secrets = SecretRegistry::new();
        let s = super::build_library_settings(
            &RunConfig::default(),
            &json!({
                "api_key": "${{ env.PERFSCALE_TEST_LIB_SETTINGS_ENV }}",
                "plain": "visible",
            }),
            &secrets,
        );
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["variables"]["api_key"], "s3cr3t-t0ken");
        assert_eq!(v["variables"]["plain"], "visible");
        assert_eq!(secrets.mask("key=s3cr3t-t0ken"), "key=***");
        assert_eq!(secrets.mask("plain=visible"), "plain=visible");
    }

    // -----------------------------------------------------------------
    // Golden output: byte-exact [stats] lines and summary blocks.
    //
    // External consumers parse these with fixed keys (controlplane
    // `parse_stats_lines`, `crate::summary`) — the strings below are the
    // contract. If a refactor changes them, the change is breaking whether
    // or not it was intentional.
    // -----------------------------------------------------------------

    /// Deterministic HTTP-run store: 4 samples (one failed), 2 VUs, 8
    /// iterations over 2s wall clock.
    fn golden_http_metrics() -> Metrics {
        let mut m = Metrics::default();
        for (i, ms) in [10.0_f64, 20.0, 30.0, 40.0].iter().enumerate() {
            m.record(&HttpSample {
                duration_ms: *ms,
                status: 200,
                failed: i == 3,
            });
        }
        m
    }

    /// Deterministic LLM-run store: two `std/llm@v1` invocations folded the
    /// way `execute_step` folds the reserved `metrics` key (histogram arrays
    /// plus the derived per-invocation failure rates).
    fn golden_llm_metrics() -> Metrics {
        let mut m = Metrics::default();
        for _ in 0..2 {
            let obj = json!({
                "llm_ttft_ms": [120.0],
                "llm_tokens_per_sec": [45.0],
                "llm_prompt_tokens": 12.0,
                "llm_completion_tokens": 96.0,
                "llm_chunks": 34.0,
            });
            let obj = obj.as_object().unwrap();
            m.add_counters(obj);
            for (name, v) in obj {
                if v.is_array() {
                    let family = name
                        .strip_suffix("_duration")
                        .or_else(|| name.strip_suffix("_rtt"))
                        .unwrap_or(name);
                    m.record_rate(&format!("{family}_failed"), false);
                }
            }
        }
        m
    }

    #[test]
    fn golden_summary_http_run() {
        let lines = golden_http_metrics().summary_lines(2.0, 8, 2);
        assert_eq!(
            lines,
            vec![
                "vus....................: 2 min=1 max=2",
                "iterations..............: 8 4.00/s",
                "http_req_duration......: avg=25.03ms p(50)=20.09ms p(90)=40.19ms p(95)=40.19ms p(99)=40.19ms min=9.98ms max=40.19ms",
                "http_req_failed........: 25.00%",
                "http_reqs..............: 4 2.00/s",
            ]
        );
    }

    #[test]
    fn golden_summary_llm_run() {
        let lines = golden_llm_metrics().summary_lines(2.0, 2, 1);
        assert_eq!(
            lines,
            vec![
                "vus....................: 1 min=1 max=1",
                "iterations..............: 2 1.00/s",
                "llm_chunks: 68 34.00/s",
                "llm_completion_tokens: 192 96.00/s",
                "llm_prompt_tokens: 24 12.00/s",
                "llm_tokens_per_sec_failed: 0.00%",
                "llm_ttft_ms_failed: 0.00%",
                "llm_tokens_per_sec: avg=44.93tok/s p(50)=45.05tok/s p(90)=45.05tok/s p(95)=45.05tok/s p(99)=45.05tok/s min=44.80tok/s max=45.05tok/s count=2",
                "llm_ttft_ms: avg=120.06ms p(50)=120.32ms p(90)=120.32ms p(95)=120.32ms p(99)=120.32ms min=119.81ms max=120.32ms count=2",
                "llm....................: reqs=2 1.00/s failed=0 ttft_p50=120ms ttft_p95=120ms tok_s_avg=44.9 tok_s_p50=45.1 tokens_in=24 tokens_out=192",
            ]
        );
    }

    #[test]
    fn golden_stats_line_http_run() {
        let line = golden_http_metrics().stats_line(1_720_000_000_000, 4, 5.0, 8);
        assert_eq!(
            line,
            "[stats] ts=1720000000000 rps=0.80 err_pct=25.00 p50=20.09 p90=40.19 p95=40.19 p99=40.19 reqs=4 iters=8"
        );
    }

    #[test]
    fn golden_stats_line_llm_run() {
        let line = golden_llm_metrics().stats_line(1_720_000_000_000, 0, 5.0, 2);
        assert_eq!(
            line,
            "[stats] ts=1720000000000 iters=2 llm_reqs=2 llm_tok_s=44.9 llm_ttft_p95=120.3"
        );
    }

    #[test]
    fn golden_stats_line_mixed_http_llm_run() {
        let mut m = Metrics::default();
        m.record(&HttpSample {
            duration_ms: 2.0,
            status: 200,
            failed: false,
        });
        m.add_counters(json!({ "llm_tokens_per_sec": [25.5] }).as_object().unwrap());
        let line = m.stats_line(1, 1, 5.0, 1);
        assert_eq!(
            line,
            "[stats] ts=1 rps=0.20 err_pct=0.00 p50=2.01 p90=2.01 p95=2.01 p99=2.01 reqs=1 iters=1 llm_reqs=1 llm_tok_s=25.5"
        );
    }

    /// A run with `report.reporters` configured emits one machine-readable
    /// `report: {…}` line carrying the canonical report@v1 document; a run
    /// without reporters stays byte-identical to before (no line).
    #[tokio::test]
    async fn report_line_is_emitted_when_reporters_are_configured() {
        let reporter = crate::report::ReporterConfig {
            use_: "std/report/json@v1".into(),
            during_run: false,
            interval_ms: None,
            labels: Map::new(),
            max_series: None,
            max_samples: None,
            with: crate::report::ReporterWith {
                path: Some("out.json".into()),
                max_samples: Some(5),
                ..crate::report::ReporterWith::default()
            },
        };
        let config = RunConfig {
            vus: 1,
            duration: "200ms".into(),
            report: Some(crate::report::ReportRunConfig {
                reporters: vec![reporter],
                ..crate::report::ReportRunConfig::default()
            }),
            ..Default::default()
        };
        let lines = run_and_collect(vec![sleep_step(10)], config, false).await;

        let line = lines
            .iter()
            .find(|l| l.text.starts_with("report: "))
            .expect("report line present");
        let report: crate::report::v1::ReportV1 =
            serde_json::from_str(line.text.trim_start_matches("report: ")).unwrap();
        assert_eq!(report.schema_version, "report@v1");
        assert!(!report.run.run_id.is_empty());
        let step = report
            .steps
            .iter()
            .find(|s| s.name == "std/sleep@v1")
            .expect("per-step aggregate present");
        assert!(step.count > 0);
        let raw = step.samples.as_ref().expect("samples included");
        assert!(raw.values.len() <= 5);
        assert_eq!(raw.truncated, raw.recorded > raw.values.len() as u64);
        // Every registered family is listed; unrecorded ones say so.
        assert!(report
            .metrics
            .iter()
            .any(|f| f.name == "http_req_duration" && !f.recorded));
        assert!(report
            .metrics
            .iter()
            .any(|f| f.name == "perfscale_vus" && f.recorded));

        // No reporters → no line.
        let config = RunConfig {
            vus: 1,
            duration: "100ms".into(),
            ..Default::default()
        };
        let lines = run_and_collect(vec![sleep_step(5)], config, false).await;
        assert!(!lines.iter().any(|l| l.text.starts_with("report: ")));
    }

    /// A broken reporter block fails fast with a configuration error — the
    /// run never starts (no VU banner), and the outcome marks the config
    /// error so the CLI exits non-zero.
    #[tokio::test]
    async fn invalid_reporter_config_fails_fast() {
        let (tx, mut rx) = mpsc::channel(512);
        let config = RunConfig {
            vus: 1,
            duration: "200ms".into(),
            report: Some(crate::report::ReportRunConfig {
                reporters: vec![crate::report::ReporterConfig {
                    use_: "std/report/xml@v1".into(),
                    during_run: false,
                    interval_ms: None,
                    labels: Map::new(),
                    max_series: None,
                    max_samples: None,
                    with: crate::report::ReporterWith {
                        path: Some("out.xml".into()),
                        ..crate::report::ReporterWith::default()
                    },
                }],
                ..crate::report::ReportRunConfig::default()
            }),
            ..Default::default()
        };
        let handle = crate::rt::spawn(run_native(
            vec![sleep_step(10)],
            Vec::new(),
            Vec::new(),
            config,
            Map::new(),
            Map::new(),
            Vec::new(),
            false,
            tx,
            None,
        ));
        let mut texts = Vec::new();
        while let Some(line) = rx.recv().await {
            texts.push(line.text);
        }
        let outcome = handle.await.unwrap();
        assert!(outcome.config_error.is_some());
        assert!(
            texts
                .iter()
                .any(|t| t.contains("invalid report configuration")),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.starts_with("Starting 1 VU")),
            "{texts:?}"
        );
    }
}
