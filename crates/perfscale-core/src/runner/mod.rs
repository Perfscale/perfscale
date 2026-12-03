//! Execution engines: k6, locust, JMeter, and the native step engine —
//! unified behind a single [`LogLine`] stream so callers (CLI,
//! `perfscale serve`) don't need to care which engine produced the output.

// The external engines are subprocesses — native only.
#[cfg(not(target_arch = "wasm32"))]
pub mod jmeter;
#[cfg(not(target_arch = "wasm32"))]
pub mod k6;
#[cfg(not(target_arch = "wasm32"))]
pub mod locust;

#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::report::MetricSnapshot;
use crate::step::{RunConfig, Step, TestDef};

/// A single line of output from any runner.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LogLine {
    pub source: LogSource,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogSource {
    /// Standard output (progress, metrics summary).
    Stdout,
    /// Standard error (warnings, errors).
    Stderr,
    /// Internal messages (start/stop, spawn errors).
    System,
}

/// A running engine: its live output plus, once it finishes, the process
/// exit code.
///
/// `exit` resolves after `lines` closes. `Some(0)` means a clean exit; a
/// non-zero code by itself is NOT necessarily a crash — k6 exits non-zero on
/// failed thresholds and locust on failed requests, both of which are test
/// feedback. Combine the code with whether any metrics arrived to tell a
/// startup crash apart from a completed-but-failing run.
#[derive(Debug)]
pub struct RunOutput {
    pub lines: mpsc::Receiver<LogLine>,
    /// Engine process exit code. `None` if the process was killed by a
    /// signal; the native engine reports `Some(1)` when a `severity: fail`
    /// thresholds gate was violated or the load profile (`stages:`/`arrival:`)
    /// was invalid, `Some(0)` otherwise. The JMeter runner likewise reports
    /// `Some(1)` on a violated fail gate or a malformed results file, over
    /// jmeter's own code.
    pub exit: tokio::sync::oneshot::Receiver<Option<i32>>,
    /// OS process ID of the spawned engine binary, while it's running — lets
    /// callers sample its CPU/memory/IO usage. `None` for the native step
    /// engine, which runs in-process rather than as a subprocess.
    pub pid: Option<u32>,
}

/// What to run and with which engine, resolved from CLI flags.
pub enum ExecutionPlan {
    /// `perfscale run --k6 <file.js>`
    #[cfg(not(target_arch = "wasm32"))]
    K6Script(PathBuf),
    /// `perfscale run --locust <file.py>`
    #[cfg(not(target_arch = "wasm32"))]
    LocustScript {
        path: PathBuf,
        opts: locust::LocustOpts,
    },
    /// `perfscale run --jmeter <plan.jmx>` — the plan owns the load shape;
    /// `opts` carries `-J` properties, `after:` thresholds gates, and the
    /// report/streaming wiring the CLI resolved for the run.
    #[cfg(not(target_arch = "wasm32"))]
    JMeterScript {
        path: PathBuf,
        opts: jmeter::JMeterOpts,
    },
    /// `perfscale run -f <test.yaml> -c <config.yaml>`
    NativeSteps {
        test: TestDef,
        /// Boxed to keep `ExecutionPlan` compact (this variant dwarfs the
        /// script ones).
        config: Box<RunConfig>,
        /// One-time setup steps from the config file's `before:` block.
        before: Vec<Step>,
        /// One-time teardown steps from the config file's `after:` block.
        /// They run on every exit path — normal finish, failed `before`,
        /// interrupted run — best-effort.
        after: Vec<Step>,
        /// Static variables from the config file's `variables:` block, exposed
        /// to steps as `${{ vars.* }}`.
        variables: serde_json::Map<String, serde_json::Value>,
        /// Shared mutable variables from the config file's `shared_variables:`
        /// block (name → initial value), used by the shared-variable steps.
        shared_variables: serde_json::Map<String, serde_json::Value>,
        /// Value-generator libraries (RFC 005): the config file's and test
        /// file's `libraries:` declarations, concatenated.
        libraries: Vec<crate::library::LibraryRef>,
        /// Drop per-iteration success output at the source (`--quiet`);
        /// errors and the final metric summary still stream.
        quiet: bool,
        /// Optional during-run metrics stream: when the config's `report`
        /// block has `during_run: true` and this sender is present, the
        /// engine pumps out a cumulative [`MetricSnapshot`] every
        /// `report.interval_ms` for a [`crate::report::DuringRunShipper`].
        metrics_tx: Option<mpsc::Sender<MetricSnapshot>>,
    },
}

/// Run `plan` and return its live output stream plus final exit code.
pub async fn execute(plan: ExecutionPlan) -> Result<RunOutput, String> {
    match plan {
        #[cfg(not(target_arch = "wasm32"))]
        ExecutionPlan::K6Script(path) => {
            let script = crate::rt::fs::read_to_string(&path)
                .await
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            k6::run_streaming(script).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        ExecutionPlan::LocustScript { path, opts } => locust::run_streaming(path, opts).await,
        #[cfg(not(target_arch = "wasm32"))]
        ExecutionPlan::JMeterScript { path, opts } => jmeter::run_streaming_opts(path, opts).await,
        ExecutionPlan::NativeSteps {
            test,
            config,
            before,
            after,
            variables,
            shared_variables,
            libraries,
            quiet,
            metrics_tx,
        } => {
            let (tx, rx) = mpsc::channel(512);
            let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
            crate::rt::spawn(async move {
                let outcome = crate::step::runner::run_native(
                    test.steps,
                    before,
                    after,
                    *config,
                    variables,
                    shared_variables,
                    libraries,
                    quiet,
                    tx,
                    metrics_tx,
                )
                .await;
                // Like k6, a violated `severity: fail` thresholds gate exits
                // non-zero — test feedback, not a crash. A fatal load-profile
                // error (`stages:`/`arrival:`) also exits non-zero.
                let _ = exit_tx.send(Some(if outcome.failed() { 1 } else { 0 }));
            });
            Ok(RunOutput {
                lines: rx,
                exit: exit_rx,
                pid: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::step::{RunConfig, Step, TestDef};

    use super::*;

    #[test]
    fn log_line_serde_round_trip() {
        let line = LogLine {
            source: LogSource::Stderr,
            text: "boom".into(),
        };
        let json = serde_json::to_string(&line).unwrap();
        assert_eq!(json, r#"{"source":"stderr","text":"boom"}"#);
        let back: LogLine = serde_json::from_str(&json).unwrap();
        assert_eq!(back.source, LogSource::Stderr);
        assert_eq!(back.text, "boom");
    }

    #[test]
    fn log_source_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&LogSource::Stdout).unwrap(),
            "\"stdout\""
        );
        assert_eq!(
            serde_json::to_string(&LogSource::Stderr).unwrap(),
            "\"stderr\""
        );
        assert_eq!(
            serde_json::to_string(&LogSource::System).unwrap(),
            "\"system\""
        );
    }

    #[tokio::test]
    async fn execute_native_steps_runs_the_step_engine() {
        let test = TestDef {
            import: None,
            libraries: None,
            steps: vec![Step {
                name: None,
                action: "std/log@v1".into(),
                with: Some(serde_json::json!({ "message": "via dispatcher" })),
                check: None,
                outputs: None,
                severity: None,
                message: None,
                abort_on_fail: false,
                http_debug: None,
                condition: None,
                labels: None,
            }],
        };
        let config = RunConfig {
            vus: 1,
            duration: "250ms".into(),
            ..Default::default()
        };

        let RunOutput {
            mut lines, exit, ..
        } = execute(ExecutionPlan::NativeSteps {
            test,
            config: Box::new(config),
            before: Vec::new(),
            after: Vec::new(),
            variables: serde_json::Map::new(),
            shared_variables: serde_json::Map::new(),
            libraries: Vec::new(),
            quiet: false,
            metrics_tx: None,
        })
        .await
        .unwrap();
        let mut collected = Vec::new();
        while let Some(line) = lines.recv().await {
            collected.push(line.text);
        }
        assert!(collected.iter().any(|l| l == "via dispatcher"));
        assert_eq!(exit.await.unwrap(), Some(0), "native engine always exits 0");
    }

    #[tokio::test]
    async fn execute_k6_script_reads_file_and_runs() {
        if std::process::Command::new("k6")
            .arg("version")
            .output()
            .is_err()
        {
            eprintln!("skipping: k6 not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("script.js");
        crate::rt::fs::write(&script_path, "export default function() {}")
            .await
            .unwrap();

        let RunOutput {
            mut lines,
            exit,
            pid,
        } = execute(ExecutionPlan::K6Script(script_path)).await.unwrap();
        assert!(pid.is_some(), "k6 runner must report a pid");
        let mut saw_any_line = false;
        while lines.recv().await.is_some() {
            saw_any_line = true;
        }
        assert!(saw_any_line);
        assert_eq!(exit.await.unwrap(), Some(0));
    }

    #[tokio::test]
    async fn execute_k6_invalid_script_reports_nonzero_exit() {
        if std::process::Command::new("k6")
            .arg("version")
            .output()
            .is_err()
        {
            eprintln!("skipping: k6 not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("broken.js");
        crate::rt::fs::write(&script_path, "this is not javascript {{{")
            .await
            .unwrap();

        let RunOutput {
            mut lines, exit, ..
        } = execute(ExecutionPlan::K6Script(script_path)).await.unwrap();
        while lines.recv().await.is_some() {}
        let code = exit.await.unwrap();
        assert!(
            matches!(code, Some(c) if c != 0),
            "expected non-zero exit, got {code:?}"
        );
    }

    #[tokio::test]
    async fn execute_k6_script_missing_file_errors_before_spawning() {
        let missing = std::env::temp_dir().join("perfscale-does-not-exist.js");
        let err = execute(ExecutionPlan::K6Script(missing)).await.unwrap_err();
        assert!(err.contains("failed to read"));
    }

    // -----------------------------------------------------------------
    // Thresholds → exit code
    // -----------------------------------------------------------------

    fn sqlite_threshold_plan(gate: serde_json::Value, severity: Option<&str>) -> ExecutionPlan {
        let step = |action: &str, with: serde_json::Value| crate::step::Step {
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
        ExecutionPlan::NativeSteps {
            test: TestDef {
                import: None,
                libraries: None,
                steps: vec![
                    crate::step::Step {
                        outputs: Some("conn".into()),
                        ..step(
                            "std/db-connect@v1",
                            serde_json::json!({ "driver": "sqlite", "dsn": "sqlite::memory:" }),
                        )
                    },
                    step(
                        "std/db-query@v1",
                        serde_json::json!({ "id": "${{ conn.id }}", "query": "SELECT 1" }),
                    ),
                    step("std/sleep@v1", serde_json::json!({ "ms": 20 })),
                ],
            },
            config: Box::new(RunConfig {
                vus: 1,
                duration: "250ms".into(),
                ..Default::default()
            }),
            before: Vec::new(),
            after: vec![crate::step::Step {
                severity: severity.map(str::to_owned),
                ..step("std/thresholds@v1", gate)
            }],
            variables: serde_json::Map::new(),
            shared_variables: serde_json::Map::new(),
            libraries: Vec::new(),
            quiet: true,
            metrics_tx: None,
        }
    }

    async fn exit_code_of(plan: ExecutionPlan) -> Option<i32> {
        let RunOutput {
            mut lines, exit, ..
        } = execute(plan).await.unwrap();
        while lines.recv().await.is_some() {}
        exit.await.unwrap()
    }

    #[tokio::test]
    async fn execute_native_failing_thresholds_exit_nonzero() {
        // Every query succeeds, so db_errors==0 passes but p95<0 is
        // impossible → violated fail gate → exit 1 (like k6 thresholds).
        let code = exit_code_of(sqlite_threshold_plan(
            serde_json::json!({ "db_query_duration": ["p95<0"] }),
            None,
        ))
        .await;
        assert_eq!(code, Some(1));
    }

    #[tokio::test]
    async fn execute_native_warn_thresholds_exit_zero() {
        let code = exit_code_of(sqlite_threshold_plan(
            serde_json::json!({ "db_query_duration": ["p95<0"] }),
            Some("warn"),
        ))
        .await;
        assert_eq!(code, Some(0));
    }

    #[tokio::test]
    async fn execute_native_passing_thresholds_exit_zero() {
        let code = exit_code_of(sqlite_threshold_plan(
            serde_json::json!({ "db_errors": ["count==0"], "db_query_failed": ["rate<0.05"] }),
            None,
        ))
        .await;
        assert_eq!(code, Some(0));
    }
}
