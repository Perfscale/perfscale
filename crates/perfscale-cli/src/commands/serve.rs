use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{Html, Response};
use axum::{routing::get, routing::post, Json, Router};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::cli::ServeArgs;
use crate::error::CliError;

/// Bodies accepted on `POST /api/v1/metrics`: the end-of-run summary
/// (`{"lines": [...]}`) or a during-run snapshot batch from
/// `report.during_run` (`{"samples": [...], "seq": N}`).
#[derive(Deserialize)]
#[serde(untagged)]
enum MetricsPayload {
    Summary {
        lines: Vec<String>,
    },
    Snapshot {
        samples: Vec<LiveSample>,
        #[serde(default)]
        seq: Option<u64>,
    },
}

#[derive(Clone, Deserialize, Serialize)]
struct LiveSample {
    metric: String,
    #[serde(default)]
    labels: serde_json::Map<String, serde_json::Value>,
    value: f64,
}

/// One received during-run batch, kept for the dashboard's time series.
#[derive(Serialize)]
struct SnapshotBatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    samples: Vec<LiveSample>,
}

/// Retention for the in-memory dashboard feed: at the default 2s snapshot
/// interval 2000 batches cover ~66 minutes of a run; older batches drop.
const MAX_SNAPSHOT_BATCHES: usize = 2000;
/// End-of-run summaries are rare (one per finished run) but each is a full
/// k6-style block — keep the last few runs only.
const MAX_SUMMARIES: usize = 20;
/// Report artifacts (`report@v1` documents POSTed by `perfscale run`) — one
/// per reported run, kept to the last few like summaries.
const MAX_REPORTS: usize = 1000;

#[derive(Default)]
struct StateInner {
    snapshots: VecDeque<SnapshotBatch>,
    summaries: VecDeque<Vec<String>>,
    /// Received report@v1 artifacts (issue #9), oldest first.
    reports: VecDeque<serde_json::Value>,
}

/// What the dashboard polls on `GET /api/v1/state`.
#[derive(Serialize)]
struct StateView<'a> {
    snapshots: &'a VecDeque<SnapshotBatch>,
    summaries: &'a VecDeque<Vec<String>>,
    reports: &'a VecDeque<serde_json::Value>,
}

#[derive(Clone, Default)]
struct AppState {
    inner: Arc<Mutex<StateInner>>,
    history_path: Option<Arc<std::path::PathBuf>>,
    tests_dir: Option<Arc<std::path::PathBuf>>,
    data_dir: Option<Arc<std::path::PathBuf>>,
    report_url: Option<Arc<String>>,
}

impl AppState {
    fn persistent(directory: &std::path::Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(directory)?;
        let history_path = directory.join("runs.jsonl");
        let mut reports = VecDeque::new();
        if let Ok(contents) = std::fs::read_to_string(&history_path) {
            for line in contents.lines().filter(|line| !line.trim().is_empty()) {
                if let Ok(report) = serde_json::from_str::<serde_json::Value>(line) {
                    let run_id = report["run"]["run_id"].as_str();
                    if !run_id.is_some_and(|id| {
                        reports
                            .iter()
                            .any(|saved: &serde_json::Value| saved["run"]["run_id"] == id)
                    }) {
                        reports.push_back(report);
                    }
                }
            }
        }
        while reports.len() > MAX_REPORTS {
            reports.pop_front();
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(StateInner {
                reports,
                ..StateInner::default()
            })),
            history_path: Some(Arc::new(history_path)),
            tests_dir: Some(Arc::new(directory.join("tests"))),
            data_dir: Some(Arc::new(directory.to_path_buf())),
            report_url: None,
        })
    }

    fn import_dotenv(&self, path: &std::path::Path) {
        let Ok(contents) = std::fs::read_to_string(path) else {
            return;
        };
        let Some(directory) = &self.data_dir else {
            return;
        };
        let settings_path = directory.join("settings.json");
        let mut settings = std::fs::read_to_string(&settings_path)
            .ok()
            .and_then(|contents| serde_json::from_str(&contents).ok())
            .unwrap_or_else(|| {
                serde_json::json!({
                    "env": {},
                    "defaults": { "vus": 10, "duration": "30s" },
                    "theme": "system"
                })
            });
        let Some(env) = settings["env"].as_object_mut() else {
            return;
        };
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let Some((key, raw_value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() || env.contains_key(key) {
                continue;
            }
            let value = raw_value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .or_else(|| {
                    value
                        .strip_prefix('\'')
                        .and_then(|value| value.strip_suffix('\''))
                })
                .unwrap_or(value);
            let sensitive = ["key", "secret", "token", "password", "passwd", "credential"]
                .iter()
                .any(|part| key.to_ascii_lowercase().contains(part));
            env.insert(
                key.to_string(),
                serde_json::json!({
                    "value": value,
                    "visibility": if sensitive { "masked" } else { "visible" }
                }),
            );
        }
        let _ = std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap());
    }

    fn push_snapshot(&self, seq: Option<u64>, samples: Vec<LiveSample>) {
        let mut inner = self.inner.lock().unwrap();
        inner.snapshots.push_back(SnapshotBatch { seq, samples });
        while inner.snapshots.len() > MAX_SNAPSHOT_BATCHES {
            inner.snapshots.pop_front();
        }
    }

    fn push_summary(&self, lines: Vec<String>) {
        let mut inner = self.inner.lock().unwrap();
        inner.summaries.push_back(lines);
        while inner.summaries.len() > MAX_SUMMARIES {
            inner.summaries.pop_front();
        }
    }

    fn push_report(&self, report: serde_json::Value) {
        let run_id = report["run"]["run_id"].as_str();
        let mut inner = self.inner.lock().unwrap();
        if let Some(existing) = run_id.and_then(|id| {
            inner
                .reports
                .iter_mut()
                .find(|saved| saved["run"]["run_id"] == id)
        }) {
            if report.get("resources").is_some() {
                existing["resources"] = report["resources"].clone();
            }
        } else {
            inner.reports.push_back(report);
        }
        while inner.reports.len() > MAX_REPORTS {
            inner.reports.pop_front();
        }
        if let Some(path) = &self.history_path {
            let contents = inner
                .reports
                .iter()
                .filter_map(|report| serde_json::to_string(report).ok())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            let _ = std::fs::write(path.as_ref(), contents);
        }
    }
}

fn record_event(state: &AppState, action: &str, id: &str, name: &str) {
    let Some(directory) = &state.data_dir else {
        return;
    };
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let event = serde_json::json!({ "ts": timestamp, "action": action, "id": id, "name": name });
    if let Ok(mut line) = serde_json::to_string(&event) {
        line.push('\n');
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("events.jsonl"))
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

async fn events_list(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut events: Vec<serde_json::Value> = Vec::new();
    if let Some(contents) = state
        .data_dir
        .as_ref()
        .map(|dir| dir.join("events.jsonl"))
        .and_then(|path| std::fs::read_to_string(path).ok())
    {
        for line in contents.lines().filter(|line| !line.trim().is_empty()) {
            if let Ok(event) = serde_json::from_str(line) {
                events.push(event);
            }
        }
    }
    Json(serde_json::json!({ "events": events }))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct LocalTest {
    id: String,
    name: String,
    #[serde(rename = "type")]
    engine: String,
    updated_at: String,
    code: String,
    config: serde_json::Value,
}

#[derive(Deserialize)]
struct RunTestOptions {
    config: serde_json::Value,
}

fn test_path(state: &AppState, id: &str) -> Option<std::path::PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(state.tests_dir.as_ref()?.join(format!("{id}.json")))
}

fn list_tests(state: &AppState) -> std::io::Result<Vec<LocalTest>> {
    let Some(directory) = &state.tests_dir else {
        return Ok(Vec::new());
    };
    std::fs::create_dir_all(directory.as_ref())?;
    let mut tests = Vec::new();
    for entry in std::fs::read_dir(directory.as_ref())? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            if let Ok(contents) = std::fs::read_to_string(path) {
                if let Ok(test) = serde_json::from_str(&contents) {
                    tests.push(test);
                }
            }
        }
    }
    tests.sort_by(|a: &LocalTest, b| b.updated_at.cmp(&a.updated_at));
    Ok(tests)
}

fn save_test(state: &AppState, test: &LocalTest) -> std::io::Result<()> {
    let path = test_path(state, &test.id)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid test id"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(test)?)?;
    let directory = path.parent().unwrap();
    let id = path.file_stem().unwrap().to_string_lossy();
    match test.engine.as_str() {
        "native" => {
            std::fs::write(directory.join(format!("{id}.test.yaml")), &test.code)?;
            std::fs::write(
                directory.join(format!("{id}.config.yaml")),
                serde_yaml::to_string(&test.config).map_err(std::io::Error::other)?,
            )?;
        }
        "k6" => std::fs::write(directory.join(format!("{id}.js")), &test.code)?,
        "jmeter" => std::fs::write(directory.join(format!("{id}.jmx")), &test.code)?,
        "locust" => std::fs::write(directory.join(format!("{id}.py")), &test.code)?,
        _ => {}
    }
    Ok(())
}

async fn tests_list(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "tests": list_tests(&state).unwrap_or_default() }))
}

async fn tests_create(
    State(state): State<AppState>,
    Json(mut test): Json<LocalTest>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    test.id = format!("test-{}", uuid::Uuid::new_v4().simple());
    test.updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string();
    record_event(&state, "test.created", &test.id, &test.name);
    if let Err(error) = save_test(&state, &test) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error.to_string() })),
        );
    }
    (
        axum::http::StatusCode::CREATED,
        serde_json::to_value(test).map(Json).unwrap(),
    )
}

async fn tests_update(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(mut test): Json<LocalTest>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    test.id = id;
    test.updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string();
    match save_test(&state, &test) {
        Ok(()) => (
            axum::http::StatusCode::OK,
            serde_json::to_value(test).map(Json).unwrap(),
        ),
        Err(error) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error.to_string() })),
        ),
    }
}

async fn tests_delete(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::http::StatusCode {
    let Some(path) = test_path(&state, &id) else {
        return axum::http::StatusCode::BAD_REQUEST;
    };
    match std::fs::remove_file(path) {
        Ok(()) => axum::http::StatusCode::NO_CONTENT,
        Err(_) => axum::http::StatusCode::NOT_FOUND,
    }
}

async fn tests_run(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    options: Option<Json<RunTestOptions>>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    let Some(path) = test_path(&state, &id) else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "invalid test id" })),
        );
    };
    let id = path.file_stem().unwrap().to_string_lossy().into_owned();
    let Some(test) = list_tests(&state)
        .unwrap_or_default()
        .into_iter()
        .find(|test| test.id == id)
    else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "test not found" })),
        );
    };
    record_event(&state, "run.started", &id, &test.name);
    let Some(directory) = state
        .tests_dir
        .as_ref()
        .map(|dir| dir.join("runs").join(&id))
    else {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "local storage is disabled" })),
        );
    };
    if let Err(error) = std::fs::create_dir_all(&directory) {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error.to_string() })),
        );
    }
    let directory = match directory.canonicalize() {
        Ok(directory) => directory,
        Err(error) => {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
        }
    };
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
        }
    };
    let mut command = tokio::process::Command::new(executable);
    command.arg("run").current_dir(&directory);
    match test.engine.as_str() {
        "native" => {
            let test_path = directory.join("test.yaml");
            let config_path = directory.join("config.yaml");
            let config = options
                .as_ref()
                .map_or(&test.config, |options| &options.config);
            let config = match serde_yaml::to_string(config) {
                Ok(config) => config,
                Err(error) => {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": error.to_string() })),
                    )
                }
            };
            if let Err(error) = std::fs::write(&test_path, &test.code)
                .and_then(|_| std::fs::write(&config_path, config))
            {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": error.to_string() })),
                );
            }
            command.arg("-f").arg(test_path).arg("-c").arg(config_path);
        }
        "k6" | "jmeter" | "locust" => {
            let (flag, filename) = match test.engine.as_str() {
                "k6" => ("--k6", "script.js"),
                "jmeter" => ("--jmeter", "plan.jmx"),
                _ => ("--locust", "locustfile.py"),
            };
            let script = directory.join(filename);
            if let Err(error) = std::fs::write(&script, &test.code) {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": error.to_string() })),
                );
            }
            command.arg(flag).arg(script);
            if test.engine == "locust" {
                if let Some(host) = test.config["host"].as_str() {
                    command.arg("--host").arg(host);
                }
            }
        }
        _ => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "unsupported engine" })),
            )
        }
    }
    if let Some(url) = &state.report_url {
        command.arg("--report").arg(url.as_str());
    }
    command.arg("--label").arg(format!("testid={id}"));
    let artifact = directory.join("report.json");
    command
        .arg("--report")
        .arg(format!("json:{}", artifact.display()));
    let log = std::fs::File::create(directory.join("run.log"));
    if let Ok(file) = log {
        if let Ok(stderr) = file.try_clone() {
            command.stdout(file).stderr(stderr);
        }
    }
    match command.spawn() {
        Ok(child) => {
            let pid = child.id();
            let resources = std::sync::Arc::new(std::sync::Mutex::new((0.0_f32, 0_u64)));
            let sampled = resources.clone();
            let sampler = pid.map(|pid| {
                tokio::spawn(async move {
                    let mut system = sysinfo::System::new();
                    let pid = sysinfo::Pid::from_u32(pid);
                    let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));
                    loop {
                        interval.tick().await;
                        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
                        let Some(process) = system.process(pid) else {
                            break;
                        };
                        let mut peak = sampled.lock().unwrap();
                        peak.0 = peak.0.max(process.cpu_usage());
                        peak.1 = peak.1.max(process.memory());
                    }
                })
            });
            let run_id = id.clone();
            let run_name = test.name.clone();
            tokio::spawn(async move {
                let result = child.wait_with_output().await;
                if let Some(sampler) = sampler {
                    sampler.abort();
                }
                let succeeded = result.as_ref().is_ok_and(|output| output.status.success());
                record_event(
                    &state,
                    if succeeded {
                        "run.finished"
                    } else {
                        "run.failed"
                    },
                    &run_id,
                    &run_name,
                );
                if let Ok(contents) = std::fs::read_to_string(artifact) {
                    if let Ok(mut report) = serde_json::from_str::<serde_json::Value>(&contents) {
                        let (cpu, memory) = *resources.lock().unwrap();
                        report["resources"] = serde_json::json!({
                            "machine": "localhost", "runner_pid": pid,
                            "max_cpu_percent": cpu, "max_memory_bytes": memory,
                        });
                        state.push_report(report);
                    }
                }
            });
            (
                axum::http::StatusCode::ACCEPTED,
                Json(serde_json::json!({ "status": "running", "test_id": id })),
            )
        }
        Err(error) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error.to_string() })),
        ),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct LocalConfiguration {
    id: String,
    name: String,
    config: serde_json::Value,
}

fn configuration_path(state: &AppState, id: &str) -> Option<std::path::PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(
        state
            .data_dir
            .as_ref()?
            .join("configurations")
            .join(format!("{id}.json")),
    )
}

async fn configurations_list(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut configurations = Vec::new();
    if let Some(directory) = state
        .data_dir
        .as_ref()
        .map(|dir| dir.join("configurations"))
    {
        if let Ok(entries) = std::fs::read_dir(directory) {
            for path in entries.flatten().map(|entry| entry.path()) {
                if let Ok(contents) = std::fs::read_to_string(path) {
                    if let Ok(configuration) = serde_json::from_str(&contents) {
                        configurations.push(configuration);
                    }
                }
            }
        }
    }
    configurations.sort_by(|a: &LocalConfiguration, b| a.name.cmp(&b.name));
    Json(serde_json::json!({ "configurations": configurations }))
}

async fn configurations_create(
    State(state): State<AppState>,
    Json(mut configuration): Json<LocalConfiguration>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    configuration.id = format!("config-{}", uuid::Uuid::new_v4().simple());
    record_event(
        &state,
        "configuration.created",
        &configuration.id,
        &configuration.name,
    );
    match save_configuration(&state, &configuration) {
        Ok(()) => (
            axum::http::StatusCode::CREATED,
            serde_json::to_value(configuration).map(Json).unwrap(),
        ),
        Err(error) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error.to_string() })),
        ),
    }
}

fn save_configuration(state: &AppState, configuration: &LocalConfiguration) -> std::io::Result<()> {
    let path = configuration_path(state, &configuration.id).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid configuration id")
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(configuration)?)
}

async fn configurations_update(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(mut configuration): Json<LocalConfiguration>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    configuration.id = id;
    match save_configuration(&state, &configuration) {
        Ok(()) => (
            axum::http::StatusCode::OK,
            serde_json::to_value(configuration).map(Json).unwrap(),
        ),
        Err(error) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error.to_string() })),
        ),
    }
}

async fn configurations_delete(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::http::StatusCode {
    let Some(path) = configuration_path(&state, &id) else {
        return axum::http::StatusCode::BAD_REQUEST;
    };
    match std::fs::remove_file(path) {
        Ok(()) => axum::http::StatusCode::NO_CONTENT,
        Err(_) => axum::http::StatusCode::NOT_FOUND,
    }
}

async fn local_info(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    Json(serde_json::json!({
        "name": std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".into()),
        "status": "online",
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "version": env!("CARGO_PKG_VERSION"),
        "cpu_count": system.physical_core_count().unwrap_or(0),
        "cpu_brand": sysinfo::System::new().cpus().first().map(|cpu| cpu.brand()),
        "memory_total_bytes": system.total_memory(),
        "data_dir": state.data_dir.as_ref().map(|path| path.display().to_string()),
    }))
}

fn dashboard_path(state: &AppState) -> Option<std::path::PathBuf> {
    let directory = state.data_dir.as_ref()?;
    Some(
        if directory.file_name().is_some_and(|name| name == "serve") {
            directory
                .parent()
                .unwrap_or(directory)
                .join("dashboard.json")
        } else {
            directory.join("dashboard.json")
        },
    )
}

async fn dashboard_get(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(
        dashboard_path(&state)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|contents| serde_json::from_str(&contents).ok())
            .unwrap_or_else(|| serde_json::json!({ "panels": [] })),
    )
}

async fn dashboard_put(
    State(state): State<AppState>,
    Json(dashboard): Json<serde_json::Value>,
) -> axum::http::StatusCode {
    let Some(path) = dashboard_path(&state) else {
        return axum::http::StatusCode::BAD_REQUEST;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(&dashboard)
        .map_err(std::io::Error::other)
        .and_then(|contents| std::fs::write(path, contents))
    {
        Ok(()) => axum::http::StatusCode::NO_CONTENT,
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn settings_get(State(state): State<AppState>) -> Json<serde_json::Value> {
    let settings = state
        .data_dir
        .as_ref()
        .map(|dir| dir.join("settings.json"))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_else(|| {
            serde_json::json!({
                "env": {},
                "defaults": { "vus": 10, "duration": "30s" },
                "theme": "system"
            })
        });
    Json(settings)
}

async fn settings_put(
    State(state): State<AppState>,
    Json(settings): Json<serde_json::Value>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    let Some(directory) = &state.data_dir else {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "local storage is disabled" })),
        );
    };
    match std::fs::create_dir_all(directory.as_ref()).and_then(|_| {
        std::fs::write(
            directory.join("settings.json"),
            serde_json::to_vec_pretty(&settings).unwrap(),
        )
    }) {
        Ok(()) => (axum::http::StatusCode::OK, Json(settings)),
        Err(error) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error.to_string() })),
        ),
    }
}

async fn test_log(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> (axum::http::StatusCode, String) {
    let Some(path) = test_path(&state, &id) else {
        return (axum::http::StatusCode::BAD_REQUEST, String::new());
    };
    let directory = path.parent().unwrap();
    let id = path.file_stem().unwrap();
    match std::fs::read_to_string(directory.join("runs").join(id).join("run.log")) {
        Ok(log) => (axum::http::StatusCode::OK, log),
        Err(_) => (axum::http::StatusCode::NOT_FOUND, String::new()),
    }
}

#[cfg(test)]
fn app(ui: bool) -> Router {
    app_with_state(ui, AppState::default())
}

fn app_with_state(ui: bool, state: AppState) -> Router {
    let mut router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/v1/metrics", post(ingest))
        .route("/api/v1/report", post(ingest_report))
        .route("/api/v1/state", get(state_view))
        .route("/api/v1/tests", get(tests_list).post(tests_create))
        .route(
            "/api/v1/tests/:id",
            axum::routing::put(tests_update).delete(tests_delete),
        )
        .route("/api/v1/tests/:id/run", post(tests_run))
        .route("/api/v1/tests/:id/log", get(test_log))
        .route("/api/v1/local", get(local_info))
        .route("/api/v1/events", get(events_list))
        .route("/api/v1/settings", get(settings_get).put(settings_put))
        .route("/api/v1/dashboard", get(dashboard_get).put(dashboard_put))
        .route(
            "/api/v1/configurations",
            get(configurations_list).post(configurations_create),
        )
        .route(
            "/api/v1/configurations/:id",
            axum::routing::put(configurations_update).delete(configurations_delete),
        )
        .route("/ws", get(ws_upgrade));
    if ui {
        router = router.route("/", get(dashboard));
    }
    router.with_state(state)
}

/// `GET /` — the built-in dashboard (only with the UI enabled, see
/// [`ServeArgs::no_ui`]). A single self-contained page built from the React
/// app in `crates/perfscale-cli/ui` (committed prebuilt, so the Rust build
/// needs no Node); it polls `/api/v1/state` and draws the time series itself.
/// The `<!--__DOCS_DATA__-->` placeholder is substituted once with the
/// embedded docs blob (`serve_docs_data.html`, generated by `serve_docs.rs`
/// tests), so the page also carries the full markdown documentation under a
/// "Docs" tab.
async fn dashboard() -> Html<&'static str> {
    static HTML: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    Html(HTML.get_or_init(|| {
        include_str!("serve_ui.html")
            .replace("<!--__DOCS_DATA__-->", include_str!("serve_docs_data.html"))
    }))
}

/// `GET /api/v1/state` — everything the dashboard needs: recent snapshot
/// batches and the last run summaries, oldest first.
async fn state_view(State(state): State<AppState>) -> Json<serde_json::Value> {
    let inner = state.inner.lock().unwrap();
    Json(
        serde_json::to_value(StateView {
            snapshots: &inner.snapshots,
            summaries: &inner.summaries,
            reports: &inner.reports,
        })
        .unwrap_or_else(|_| serde_json::json!({ "snapshots": [], "summaries": [], "reports": [] })),
    )
}

/// `POST /api/v1/report` — receive a report@v1 artifact from
/// `perfscale run --report …` and keep it as a run artifact (issue #9).
/// Stored in memory and appended to the local JSONL history, surfaced via `/api/v1/state`.
async fn ingest_report(
    State(state): State<AppState>,
    Json(report): Json<serde_json::Value>,
) -> &'static str {
    let run_id = report["run"]["run_id"].as_str().unwrap_or("?").to_string();
    let schema = report["schemaVersion"].as_str().unwrap_or("?").to_string();
    println!("--- report artifact ({schema}, run {run_id}) ---");
    state.push_report(report);
    "ok"
}

/// Minimal local dev server: receives the aggregated summary that
/// `perfscale run --report <url>` posts after a run and prints it.
///
/// This is a local control-plane: report@v1 artifacts persist in the data
/// directory, while live snapshots remain in memory. There is no auth or
/// distributed aggregation. It exists so local runs from several terminals
/// can report to one place and retain their history across restarts.
///
/// Unless `--no-ui` is passed, `/` serves a built-in dashboard (live
/// time-series of during-run snapshots plus the last run summaries) backed
/// by `GET /api/v1/state`. The same page embeds the markdown documentation
/// under a "Docs" tab (English/Russian, fully offline).
///
/// With `--tls` the same endpoints are served over HTTPS using a self-signed
/// certificate generated at startup — a local TLS target for load tests
/// (clients must skip certificate verification).
pub async fn serve(args: ServeArgs) -> Result<(), CliError> {
    let addr = SocketAddr::from(([0, 0, 0, 0], args.port));
    let listener = std::net::TcpListener::bind(addr).map_err(|e| {
        CliError::new(format!("failed to bind {addr}"))
            .cause(e.to_string())
            .hint(format!(
                "port {} is likely taken — pick another with `--port <PORT>`, or use `--port 0` \
                 to let the OS choose a free one (printed at startup)",
                args.port
            ))
            .docs("cli/commands.md#perfscale-serve")
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|e| CliError::new("failed to configure listener").cause(e.to_string()))?;
    // Re-read the bound address: if `args.port == 0` the OS picks a free port,
    // and `addr` above still holds the placeholder `0`.
    let bound_addr = listener
        .local_addr()
        .map_err(|e| CliError::new("failed to read bound address").cause(e.to_string()))?;

    let server_error = |e: std::io::Error| {
        CliError::new("server error")
            .cause(e.to_string())
            .docs("cli/commands.md#perfscale-serve")
    };

    let state = AppState::persistent(&args.data_dir).map_err(|e| {
        CliError::new(format!(
            "failed to initialize local storage at {}",
            args.data_dir.display()
        ))
        .cause(e.to_string())
    })?;
    state.import_dotenv(&std::env::current_dir().unwrap_or_default().join(".env"));
    let state = AppState {
        report_url: Some(Arc::new(format!("http://{bound_addr}"))),
        ..state
    };
    let router = app_with_state(!args.no_ui, state);

    if args.tls {
        // reqwest's rustls-tls (ring) is also in this process, so rustls sees
        // more than one provider and needs an explicit process default.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let config = tls_config().await?;
        info!(addr = %bound_addr, "perfscale serve listening (tls)");
        println!("perfscale serve listening on https://{bound_addr} (self-signed certificate)");
        if !args.no_ui {
            println!("perfscale serve dashboard on https://{bound_addr}/ (--no-ui to disable)");
        }

        axum_server::from_tcp_rustls(listener, config)
            .serve(router.into_make_service())
            .await
            .map_err(server_error)
    } else {
        let listener = tokio::net::TcpListener::from_std(listener)
            .map_err(|e| CliError::new("failed to configure listener").cause(e.to_string()))?;

        info!(addr = %bound_addr, "perfscale serve listening");
        println!("perfscale serve listening on http://{bound_addr}");
        if !args.no_ui {
            println!("perfscale serve dashboard on http://{bound_addr}/ (--no-ui to disable)");
        }

        axum::serve(listener, router).await.map_err(server_error)
    }
}

/// Build a rustls config around a fresh self-signed certificate for
/// `localhost`/`127.0.0.1`. Generated per process start — nothing touches
/// the filesystem, and the throwaway key never needs rotation or storage.
async fn tls_config() -> Result<axum_server::tls_rustls::RustlsConfig, CliError> {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .map_err(|e| {
                CliError::new("failed to generate self-signed certificate").cause(e.to_string())
            })?;

    axum_server::tls_rustls::RustlsConfig::from_pem(
        certified.cert.pem().into_bytes(),
        certified.key_pair.serialize_pem().into_bytes(),
    )
    .await
    .map_err(|e| CliError::new("failed to build TLS config").cause(e.to_string()))
}

async fn ingest(
    State(state): State<AppState>,
    Json(payload): Json<MetricsPayload>,
) -> &'static str {
    match payload {
        MetricsPayload::Summary { lines } => {
            println!("--- metrics batch ({} lines) ---", lines.len());
            for line in &lines {
                println!("  {line}");
            }
            state.push_summary(lines);
        }
        MetricsPayload::Snapshot { samples, seq } => {
            let seq_label = seq.map_or_else(|| "?".to_string(), |s| s.to_string());
            println!(
                "--- live snapshot #{seq_label} ({} samples) ---",
                samples.len()
            );
            for s in &samples {
                println!("  {}{} {}", s.metric, format_labels(&s.labels), s.value);
            }
            state.push_snapshot(seq, samples);
        }
    }
    "ok"
}

/// Render labels Prometheus-style (`{quantile="0.95",gpu="0"}`); empty → "".
fn format_labels(labels: &serde_json::Map<String, serde_json::Value>) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = labels
        .iter()
        .map(|(k, v)| match v {
            serde_json::Value::String(s) => format!("{k}=\"{s}\""),
            other => format!("{k}=\"{other}\""),
        })
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// `GET /ws` — WebSocket echo endpoint: a loopback target for WebSocket load
/// tests and the `ws` benchmark suite. Every text (and binary) message is
/// echoed back verbatim.
async fn ws_upgrade(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(ws_echo)
}

async fn ws_echo(mut socket: WebSocket) {
    while let Some(Ok(msg)) = socket.recv().await {
        let reply = match msg {
            Message::Text(t) => Message::Text(t),
            Message::Binary(b) => Message::Binary(b),
            Message::Ping(p) => Message::Pong(p),
            Message::Close(_) => break,
            Message::Pong(_) => continue,
        };
        if socket.send(reply).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn persistent_reports_survive_state_recreation() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::persistent(directory.path()).unwrap();
        state.push_report(serde_json::json!({
            "schemaVersion": "report@v1",
            "run": { "run_id": "persisted-run" }
        }));
        let restored = AppState::persistent(directory.path()).unwrap();
        let inner = restored.inner.lock().unwrap();
        assert_eq!(inner.reports.len(), 1);
        assert_eq!(inner.reports[0]["run"]["run_id"], "persisted-run");
    }

    #[test]
    fn dotenv_variables_are_imported_without_overwriting_existing_values() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::persistent(directory.path()).unwrap();
        state.import_dotenv(&directory.path().join("missing.env"));
        std::fs::write(
            directory.path().join("settings.json"),
            r#"{"env":{"KEEP_ME":{"value":"existing","visibility":"hidden"}},"defaults":{"vus":10,"duration":"30s"},"theme":"system"}"#,
        )
        .unwrap();
        let dotenv = directory.path().join("test.env");
        std::fs::write(
            &dotenv,
            "KEEP_ME=changed\nAPI_URL=https://example.test\nexport API_TOKEN='secret'\n",
        )
        .unwrap();
        state.import_dotenv(&dotenv);
        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(directory.path().join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["env"]["KEEP_ME"]["value"], "existing");
        assert_eq!(settings["env"]["API_URL"]["visibility"], "visible");
        assert_eq!(settings["env"]["API_TOKEN"]["visibility"], "masked");
    }

    #[tokio::test]
    async fn local_tests_create_list_update_and_delete() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::persistent(directory.path()).unwrap();
        let test = LocalTest {
            id: String::new(),
            name: "smoke.yaml".into(),
            engine: "native".into(),
            updated_at: String::new(),
            code: "steps: []".into(),
            config: serde_json::json!({ "vus": 1, "duration": "1s" }),
        };
        let created = tests_create(State(state.clone()), Json(test)).await;
        assert_eq!(created.0, StatusCode::CREATED);
        let id = created.1["id"].as_str().unwrap().to_string();
        assert_eq!(list_tests(&state).unwrap().len(), 1);
        let mut updated = created.1;
        updated["name"] = serde_json::json!("renamed.yaml");
        let updated = tests_update(
            State(state.clone()),
            axum::extract::Path(id.clone()),
            Json(serde_json::from_value(updated.0).unwrap()),
        )
        .await;
        assert_eq!(updated.0, StatusCode::OK);
        assert_eq!(list_tests(&state).unwrap()[0].name, "renamed.yaml");
        assert_eq!(
            tests_delete(State(state), axum::extract::Path(id)).await,
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn local_run_and_log_reject_path_traversal_ids() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::persistent(directory.path()).unwrap();
        let id = "../outside".to_string();
        let run = tests_run(State(state.clone()), axum::extract::Path(id.clone()), None).await;
        assert_eq!(run.0, StatusCode::BAD_REQUEST);
        let log = test_log(State(state), axum::extract::Path(id)).await;
        assert_eq!(log.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn health_route_returns_ok() {
        let response = app(false)
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test]
    async fn health_route_rejects_post() {
        let response = app(false)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn metrics_route_accepts_json_batch() {
        let body = serde_json::json!({ "lines": ["a", "b"] }).to_string();
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/metrics")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = app(false).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test]
    async fn metrics_route_accepts_empty_lines() {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/metrics")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({ "lines": [] }).to_string()))
            .unwrap();
        let response = app(false).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn metrics_route_accepts_during_run_snapshot() {
        let body = serde_json::json!({
            "seq": 3,
            "samples": [
                {"metric": "llm_ttft_ms", "labels": {"quantile": "0.95"}, "value": 1.2, "ts": "1970-01-01T00:00:00.007Z"},
                {"metric": "gpu_utilization_pct", "labels": {"gpu": "0"}, "value": 97.0, "ts": 7}
            ]
        })
        .to_string();
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/metrics")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = app(false).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn format_labels_renders_prometheus_style() {
        let labels = serde_json::json!({"gpu": "0", "quantile": "0.95"});
        assert_eq!(
            super::format_labels(labels.as_object().unwrap()),
            r#"{gpu="0",quantile="0.95"}"#
        );
        assert_eq!(super::format_labels(&serde_json::Map::new()), "");
    }

    #[tokio::test]
    async fn report_route_accepts_and_stores_report_v1_artifacts() {
        let body = serde_json::json!({
            "schemaVersion": "report@v1",
            "run": {"run_id": "r-1", "engine": "native", "perfscale_version": "0.0.0",
                    "started_at": "2026-10-20T00:00:00Z", "duration_s": 1.0},
            "seq": null,
            "samples": []
        })
        .to_string();
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/report")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let state = app(false);
        let response = state.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = state
            .oneshot(
                Request::builder()
                    .uri("/api/v1/state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["reports"][0]["run"]["run_id"], "r-1");
    }

    #[tokio::test]
    async fn metrics_route_rejects_syntactically_invalid_json() {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/metrics")
            .header("content-type", "application/json")
            .body(Body::from("not json"))
            .unwrap();
        let response = app(false).oneshot(request).await.unwrap();
        // Syntax errors are a 400 (Bad Request); a well-formed-but-wrong-shape
        // body (see below) is a 422 — axum distinguishes the two.
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn metrics_route_rejects_missing_lines_field() {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/metrics")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let response = app(false).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn ws_route_echoes_text_messages() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite;

        // WebSocket needs a live server — tower's oneshot can't do the
        // upgrade handshake.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app(false)).await.unwrap();
        });

        let url = format!("ws://127.0.0.1:{}/ws", addr.port());
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        socket
            .send(tungstenite::Message::Text("hello echo".into()))
            .await
            .unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        assert_eq!(
            reply,
            tungstenite::Message::Text("hello echo".into()),
            "echoed message must match the sent one"
        );

        server.abort();
    }

    #[tokio::test]
    async fn tls_config_builds_from_generated_cert() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        assert!(tls_config().await.is_ok());
    }

    #[tokio::test]
    async fn tls_serve_responds_to_insecure_https_client() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let config = tls_config().await.unwrap();

        let server = tokio::spawn(async move {
            axum_server::from_tcp_rustls(listener, config)
                .serve(app(false).into_make_service())
                .await
                .unwrap();
        });

        // Self-signed certificate → verification must be skipped, exactly like
        // load-test clients pointed at `serve --tls` do.
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let body = client
            .get(format!("https://127.0.0.1:{}/health", addr.port()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
        server.abort();
    }

    #[tokio::test]
    async fn unknown_route_is_404() {
        let response = app(false)
            .oneshot(Request::builder().uri("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_is_served_when_ui_enabled() {
        let response = app(true)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("<title>perfscale serve</title>"), "{html}");
        // Self-contained: the dashboard must not depend on any CDN.
        assert!(!html.contains("<script src=\"https://cdn"), "{html}");
    }

    #[tokio::test]
    async fn dashboard_embeds_docs_data() {
        let response = app(true)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(body.to_vec()).unwrap();
        // The embedded docs blob is substituted in and carries the known
        // pages; no placeholder or external image source may survive.
        assert!(html.contains("window.PERFSCALE_DOCS"), "{html}");
        assert!(html.contains("yaml-reference"), "{html}");
        assert!(!html.contains("<!--__DOCS_DATA__-->"), "{html}");
        assert!(!html.contains("<script src=\"https://cdn"), "{html}");
        assert!(!html.contains("<img src=\"http"), "{html}");
    }

    #[test]
    fn embedded_ui_is_the_react_build_with_docs_placeholder() {
        // serve_ui.html is generated by `pnpm build` in crates/perfscale-cli/ui
        // and committed; guard against accidentally reverting to a hand-written
        // page or shipping a build without the docs placeholder.
        let html = include_str!("serve_ui.html");
        assert!(
            html.contains("__PERFSCALE_UI__"),
            "serve_ui.html is not the React build — run `pnpm build` in crates/perfscale-cli/ui"
        );
        assert!(
            html.contains("<!--__DOCS_DATA__-->"),
            "serve_ui.html lost the docs-data placeholder — the dashboard() substitution would no-op"
        );
    }

    #[tokio::test]
    async fn dashboard_is_404_when_ui_disabled() {
        let response = app(false)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn state_route_starts_empty() {
        let response = app(false)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "snapshots": [], "summaries": [], "reports": [] })
        );
    }

    /// POST a snapshot and a summary to a live server, then read them back
    /// through `/api/v1/state` exactly like the dashboard does.
    #[tokio::test]
    async fn state_route_reflects_ingested_metrics() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app(true)).await.unwrap();
        });
        let base = format!("http://127.0.0.1:{}", addr.port());
        let client = reqwest::Client::new();

        client
            .post(format!("{base}/api/v1/metrics"))
            .json(&serde_json::json!({
                "seq": 1,
                "samples": [{"metric": "llm_tokens_per_sec", "labels": {}, "value": 42.0}]
            }))
            .send()
            .await
            .unwrap();
        client
            .post(format!("{base}/api/v1/metrics"))
            .json(&serde_json::json!({ "lines": ["http_reqs: 10 2.00/s"] }))
            .send()
            .await
            .unwrap();

        let state: serde_json::Value = client
            .get(format!("{base}/api/v1/state"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(state["snapshots"][0]["seq"], 1);
        assert_eq!(
            state["snapshots"][0]["samples"][0]["metric"],
            "llm_tokens_per_sec"
        );
        assert_eq!(
            state["summaries"][0][0],
            serde_json::json!("http_reqs: 10 2.00/s")
        );

        server.abort();
    }
}
