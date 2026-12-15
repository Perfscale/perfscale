//! Registry connecting the native runner to the `perfscale-report` lifecycle runtime.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use super::lifecycle::Reporters;
use super::ReportRunConfig;

pub use super::lifecycle::LifecycleSink;

type StartRun = fn(&str, &ReportRunConfig, Value, Value) -> Result<LifecycleSink, String>;

static START_RUN: OnceLock<StartRun> = OnceLock::new();
static RUNS: OnceLock<Mutex<HashMap<String, Reporters>>> = OnceLock::new();

fn runs() -> &'static Mutex<HashMap<String, Reporters>> {
    RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_start_run(start: StartRun) {
    let _ = START_RUN.set(start);
}

pub fn start_run(
    run_id: &str,
    config: &ReportRunConfig,
    configuration: Value,
    scenario: Value,
) -> Result<LifecycleSink, String> {
    eprintln!("core lifecycle registry: start {run_id}");
    let Some(start) = START_RUN.get() else {
        if config
            .reporters
            .iter()
            .any(|reporter| super::wasm_reporter_module(&reporter.use_).is_some())
        {
            return Err("WASM lifecycle reporters require the perfscale-report runtime".into());
        }
        return Ok(LifecycleSink::disabled());
    };
    start(run_id, config, configuration, scenario)
}

pub fn register_run(run_id: &str, sink: &LifecycleSink) {
    runs()
        .lock()
        .unwrap()
        .insert(run_id.to_string(), sink.reporters().to_vec());
}

pub fn finish_run(
    run_id: &str,
    module: &str,
    report_json: &str,
    config_json: &str,
) -> Option<Result<String, String>> {
    let reporter = runs()
        .lock()
        .unwrap()
        .get_mut(run_id)
        .and_then(|reporters| {
            let index = reporters
                .iter()
                .position(|(candidate, _)| candidate == module)?;
            Some(reporters.remove(index).1)
        })?;
    let result = reporter.report(report_json, config_json);
    let dropped = reporter.dropped();
    if dropped > 0 {
        eprintln!("[report] lifecycle reporter dropped {dropped} events under backpressure");
    }
    if runs()
        .lock()
        .unwrap()
        .get(run_id)
        .is_some_and(Vec::is_empty)
    {
        runs().lock().unwrap().remove(run_id);
    }
    Some(result)
}
