//! perfscale's native step engine for WebAssembly hosts (WebContainers,
//! Node, browsers). This is perfscale-core itself — the same test/config
//! YAML, checks, thresholds, stages/arrival schedules, shared variables and
//! summary as `perfscale run -f test.yaml -c config.yaml`.
//!
//! What differs is the host seam (perfscale-core `rt`): HTTP goes through
//! `fetch`, timers through `setTimeout`, files through the
//! `globalThis.__perfscaleHost` bridge (the nodejs CLI shim wires it to
//! `node:fs`). Action families that need raw sockets or subprocesses
//! (tcp/udp, ws, grpc, db, pubsub, child_process) fail their step with
//! "not available in the wasm build".

use std::path::Path;

use js_sys::{Function, Reflect};
use perfscale_core::import::{self, ImportOptions};
use perfscale_core::report::ReporterConfig;
use perfscale_core::runner::{self, ExecutionPlan, LogLine, LogSource};
use perfscale_core::step::TestDef;
use perfscale_core::yaml::{self, ConfigFile};
use wasm_bindgen::prelude::*;

/// Run options, read off a plain JS object (every field optional):
/// `{ quiet: bool, allowRemoteImport: bool, inputs: {name: value},
///    onLine: (source: "stdout"|"stderr"|"system", text: string) => void }`.
struct Opts {
    quiet: bool,
    allow_remote_import: bool,
    inputs: Vec<(String, String)>,
    on_line: Option<Function>,
}

impl Opts {
    fn from_js(v: &JsValue) -> Self {
        let get = |k: &str| {
            Reflect::get(v, &JsValue::from_str(k))
                .ok()
                .filter(|x| !x.is_undefined() && !x.is_null())
        };
        let inputs = get("inputs")
            .map(|o| {
                js_sys::Object::entries(o.unchecked_ref())
                    .iter()
                    .filter_map(|pair| {
                        let pair: js_sys::Array = pair.unchecked_into();
                        let k = pair.get(0).as_string()?;
                        let val = pair.get(1);
                        let val = val.as_string().unwrap_or_else(|| {
                            js_sys::JSON::stringify(&val)
                                .ok()
                                .and_then(|s| s.as_string())
                                .unwrap_or_default()
                        });
                        Some((k, val))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Opts {
            quiet: get("quiet").and_then(|b| b.as_bool()).unwrap_or(false),
            allow_remote_import: get("allowRemoteImport")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            inputs,
            on_line: get("onLine").and_then(|f| f.dyn_into::<Function>().ok()),
        }
    }

    fn import_options(&self) -> ImportOptions {
        ImportOptions {
            allow_remote: self.allow_remote_import,
            ..ImportOptions::default()
        }
    }
}

/// Run a test from YAML strings. Relative `import:`s are rejected (there is
/// no directory to resolve them against) — use [`run_files`] for those.
/// Resolves to the run's exit code (0 ok, 1 = failed thresholds gate or
/// invalid load profile).
#[wasm_bindgen]
pub async fn run(test_yaml: String, config_yaml: String, opts: JsValue) -> Result<i32, JsValue> {
    let opts = Opts::from_js(&opts);
    let test = yaml::parse_test_file(&test_yaml).map_err(|e| err(&format!("invalid test: {e}")))?;
    let config =
        yaml::parse_config_file(&config_yaml).map_err(|e| err(&format!("invalid config: {e}")))?;
    execute(test, config, opts).await
}

/// Run a test from files read through the host fs bridge, resolving the
/// `import:` chain like `perfscale run -f <test> -c <config>`.
#[wasm_bindgen(js_name = runFiles)]
pub async fn run_files(
    test_path: String,
    config_path: String,
    opts: JsValue,
) -> Result<i32, JsValue> {
    let opts = Opts::from_js(&opts);
    let iopts = opts.import_options();
    let test = import::load_test_file(Path::new(&test_path), &iopts)
        .await
        .map_err(|e| err(&format!("invalid test file '{test_path}': {e}")))?;
    let config = import::load_config_file(Path::new(&config_path), &iopts)
        .await
        .map_err(|e| err(&format!("invalid config file '{config_path}': {e}")))?;
    execute(test, config, opts).await
}

/// Validate a test document without running it; resolves to the step count.
#[wasm_bindgen]
pub fn validate(test_yaml: String) -> Result<u32, JsValue> {
    let test = yaml::parse_test_file(&test_yaml).map_err(|e| err(&e))?;
    Ok(test.steps.len() as u32)
}

#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

fn err(msg: &str) -> JsValue {
    js_sys::Error::new(msg).into()
}

/// Fold the config file into the engine's plan the way the CLI does
/// (`perfscale-cli` `commands::run::resolve_plan`, native branch).
fn plan(test: TestDef, cfg: ConfigFile, opts: &Opts) -> Result<ExecutionPlan, String> {
    let mut run = cfg.run.clone();
    if let Some(report) = &cfg.report {
        run.report = Some(report.to_run_config());
    }
    run.webrtc = cfg.webrtc.clone();
    match &cfg.inputs {
        Some(decls) => {
            perfscale_core::inputs::validate_inputs(decls)
                .map_err(|m| format!("invalid inputs configuration: {m}"))?;
            run.input_values = perfscale_core::inputs::resolve_inputs(
                decls,
                &opts.inputs,
                &serde_json::Map::new(),
            )
            .map_err(|m| format!("invalid inputs: {m}"))?;
        }
        None if !opts.inputs.is_empty() => {
            return Err(format!(
                "unknown input '{}' — the config declares no `inputs:` block",
                opts.inputs[0].0
            ));
        }
        None => {}
    }
    run.config_extensions = cfg.extensions.clone();
    let mut libraries = cfg.libraries.clone().unwrap_or_default();
    libraries.extend(test.libraries.clone().unwrap_or_default());
    Ok(ExecutionPlan::NativeSteps {
        test,
        config: Box::new(run),
        before: cfg.before.clone(),
        after: cfg.after.clone(),
        variables: cfg.variables.clone(),
        shared_variables: cfg.shared_variables.clone(),
        libraries,
        quiet: opts.quiet,
        metrics_tx: None,
    })
}

async fn execute(test: TestDef, config: ConfigFile, opts: Opts) -> Result<i32, JsValue> {
    let reporters = config
        .report
        .as_ref()
        .map(|r| r.to_run_config().reporters)
        .unwrap_or_default();
    let plan = plan(test, config, &opts).map_err(|e| err(&e))?;
    perfscale_core::report::validate_reporters(&reporters).map_err(|e| err(&e))?;
    let mut out = runner::execute(plan).await.map_err(|e| err(&e))?;
    // The engine's machine-readable `report: {…}` line (report@v1) feeds the
    // reporters, like the CLI — never printed.
    let mut report_line: Option<String> = None;
    while let Some(line) = out.lines.recv().await {
        if matches!(line.source, LogSource::Stdout) && line.text.starts_with("report: {") {
            report_line = Some(line.text);
            continue;
        }
        emit(&opts, &line);
    }
    let code = out.exit.await.ok().flatten().unwrap_or(1);
    if let Some(line) = report_line {
        deliver_reports(&opts, &reporters, &line).await;
    }
    Ok(code)
}

/// Built-in reporters (`std/report/json|junit|html@v1`) — the CLI's
/// delivery (`perfscale-cli` `commands::run::deliver_reports`): `path:`
/// through the host fs bridge, `url:` as a POST through `fetch`. WASM
/// reporters need wasmtime and are not available here.
async fn deliver_reports(opts: &Opts, reporters: &[ReporterConfig], line: &str) {
    use perfscale_core::report::{reporter_kind, resolve_env_refs, v1::ReportV1, ReporterKind};
    let say = |text: String| {
        emit(
            opts,
            &LogLine {
                source: LogSource::Stderr,
                text,
            },
        )
    };
    let report: ReportV1 = match serde_json::from_str(line.trim_start_matches("report: ")) {
        Ok(r) => r,
        Err(e) => {
            return say(format!(
                "[report] could not parse the engine's report line: {e}"
            ))
        }
    };
    for r in reporters {
        let mut doc = report.clone();
        doc.truncate_samples(r.max_samples());
        let (body, content_type) = match reporter_kind(&r.use_) {
            Some(ReporterKind::Json) => (doc.to_json(), "application/json"),
            Some(ReporterKind::Junit) => (doc.to_junit_xml(), "application/xml"),
            Some(ReporterKind::Html) => (doc.to_html(), "text/html; charset=utf-8"),
            _ if perfscale_core::report::wasm_reporter_module(&r.use_).is_some() => {
                say(format!(
                    "[report] reporter {} is not available in the wasm build (wasm reporters need wasmtime)",
                    r.use_
                ));
                continue;
            }
            // Streaming reporters (serve/prometheus-rw/otel) never receive
            // the end-of-run document; unknown ids were rejected pre-run.
            _ => continue,
        };
        let result = if let Some(path) = &r.with.path {
            perfscale_core::rt::fs::write(path, body.as_bytes())
                .await
                .map(|_| format!("[report] {} report written to {path}", r.use_))
                .map_err(|e| e.to_string())
        } else if let Some(url) = &r.with.url {
            let mut req = reqwest::Client::new()
                .post(url)
                .header("content-type", content_type)
                .body(body);
            let mut bad = None;
            for (k, v) in &r.with.headers {
                match resolve_env_refs(v) {
                    Ok(v) => req = req.header(k, v),
                    Err(e) => bad = Some(e),
                }
            }
            match bad {
                Some(e) => Err(e),
                None => match req.send().await {
                    Ok(resp) if resp.status().is_success() => {
                        Ok(format!("[report] {} report pushed to {url}", r.use_))
                    }
                    Ok(resp) => Err(format!("{url} returned {}", resp.status())),
                    Err(e) => Err(format!("failed to reach {url}: {e}")),
                },
            }
        } else {
            continue;
        };
        say(result.unwrap_or_else(|e| format!("[report] reporter {} failed: {e}", r.use_)));
    }
}

fn emit(opts: &Opts, line: &LogLine) {
    let source = match line.source {
        LogSource::Stdout => "stdout",
        LogSource::Stderr => "stderr",
        LogSource::System => "system",
    };
    match &opts.on_line {
        Some(f) => {
            let _ = f.call2(
                &JsValue::NULL,
                &JsValue::from_str(source),
                &JsValue::from_str(&line.text),
            );
        }
        // Same routing as the CLI: stdout → stdout, the rest → stderr.
        None => match line.source {
            LogSource::Stdout => web_log(&line.text),
            LogSource::Stderr => web_error(&line.text),
            LogSource::System => web_error(&format!("[system] {}", line.text)),
        },
    }
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = log)]
    fn web_log(s: &str);
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn web_error(s: &str);
}
