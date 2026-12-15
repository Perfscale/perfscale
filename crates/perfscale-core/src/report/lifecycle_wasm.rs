//! Stateful `perfscale:reporter@0.2.0` lifecycle components.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use perfscale_queue::Queue;

use serde_json::{json, Value};
use wasmtime::component::Linker;
use wasmtime::{Store, StoreLimitsBuilder};
use wasmtime_wasi::WasiCtx;
use wasmtime_wasi_http::WasiHttpCtx;

use super::lifecycle::{LifecycleBatch, LifecycleEvent};
use super::wasm::{WasmReporter, REPORTER_FUEL, REPORTER_MEMORY_CAP};
use crate::library::wasm::{engine, net_allowlist, off_runtime, HostState};
use crate::report::ReportRunConfig;

mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit/reporter-lifecycle",
        world: "perfscale-lifecycle-reporter",
    });
}

impl bindings::perfscale::reporter::host::Host for &mut HostState {
    fn emit_file(&mut self, name: String, contents: String) -> Result<(), String> {
        super::wasm::bindings::perfscale::reporter::host::Host::emit_file(self, name, contents)
    }
}

struct HasLifecycleReporter;

impl wasmtime::component::HasData for HasLifecycleReporter {
    type Data<'a> = &'a mut HostState;
}

struct LifecycleSession {
    store: Store<HostState>,
    instance: bindings::PerfscaleLifecycleReporter,
}

impl LifecycleSession {
    fn new(reporter: &WasmReporter, module: &Path, output: &Path) -> Result<Self, String> {
        let display = || module.display().to_string();
        let mut ctx = WasiCtx::builder();
        ctx.insecure_random_seed(0);
        let state = HostState {
            ctx: ctx.build(),
            http_ctx: WasiHttpCtx::new(),
            hooks: net_allowlist::NetHooks::new(Vec::new()),
            table: wasmtime::component::ResourceTable::new(),
            limits: StoreLimitsBuilder::new()
                .memory_size(REPORTER_MEMORY_CAP)
                .instances(16)
                .tables(16)
                .memories(1)
                .build(),
            reporter_output: Some(output.to_path_buf()),
        };
        let mut store = Store::new(engine()?, state);
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(REPORTER_FUEL)
            .map_err(|error| format!("reporter '{}': {error}", display()))?;
        let instance = bindings::PerfscaleLifecycleReporter::instantiate(
            &mut store,
            &reporter.component,
            &reporter.linker,
        )
        .map_err(|error| format!("reporter '{}': failed to instantiate: {error}", display()))?;
        Ok(Self { store, instance })
    }

    fn emit(&mut self, event: &str, payload: &Value) -> Result<(), String> {
        let event_json = serde_json::to_string(payload).map_err(|error| error.to_string())?;
        let lifecycle = self.instance.perfscale_reporter_lifecycle();
        let store = &mut self.store;
        let call = match event {
            "onStart" => lifecycle.call_on_start(store, &event_json),
            "onBefore" => lifecycle.call_on_before(store, &event_json),
            "onIteration" => lifecycle.call_on_iteration(store, &event_json),
            "onStep" => lifecycle.call_on_step(store, &event_json),
            "onStdout" => lifecycle.call_on_stdout(store, &event_json),
            "onError" => lifecycle.call_on_error(store, &event_json),
            "onAfter" => lifecycle.call_on_after(store, &event_json),
            _ => return Err(format!("unknown lifecycle event '{event}'")),
        };
        let result = off_runtime(|| call).map_err(|error| format!("{event} trapped: {error}"))?;
        result.map_err(|error| format!("{event} failed: {error}"))
    }

    fn report(&mut self, report_json: &str, config_json: &str) -> Result<String, String> {
        let result = off_runtime(|| {
            self.instance.perfscale_reporter_reporter().call_on_report(
                &mut self.store,
                report_json,
                config_json,
            )
        });
        match result {
            Ok(Ok(summary)) => Ok(summary),
            Ok(Err(error)) => Err(format!("onReport failed: {error}")),
            Err(error) => Err(format!("onReport trapped: {error}")),
        }
    }
}

enum LifecycleRequest {
    Batch(LifecycleBatch),
    Flush(std::sync::mpsc::Sender<()>),
    Report(
        String,
        String,
        std::sync::mpsc::Sender<Result<String, String>>,
    ),
}

struct ReporterQueueState {
    requests: Queue<LifecycleRequest>,
    closed: bool,
}

struct WorkerWake {
    sequence: AtomicU64,
    wait: Mutex<()>,
    ready: Condvar,
}

impl WorkerWake {
    fn new() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            wait: Mutex::new(()),
            ready: Condvar::new(),
        }
    }

    fn notify(&self) {
        self.sequence.fetch_add(1, Ordering::Release);
        self.ready.notify_one();
    }

    fn sequence(&self) -> u64 {
        self.sequence.load(Ordering::Acquire)
    }

    fn wait_for_change(&self, sequence: u64) {
        let mut wait = self.wait.lock().unwrap();
        while self.sequence() == sequence {
            wait = self.ready.wait(wait).unwrap();
        }
    }
}

struct RegisteredReporter {
    queues: Arc<Vec<Mutex<ReporterQueueState>>>,
    wake: Arc<WorkerWake>,
    dropped: AtomicU64,
}

impl RegisteredReporter {
    fn enqueue(
        &self,
        shard: usize,
        request: LifecycleRequest,
        wait_for_space: bool,
    ) -> Result<Option<LifecycleRequest>, String> {
        let mut state = self.queues[shard].lock().unwrap();
        while wait_for_space && state.requests.is_full() && !state.closed {
            drop(state);
            std::thread::yield_now();
            state = self.queues[shard].lock().unwrap();
        }
        if state.closed {
            return Err("lifecycle reporter worker stopped".into());
        }
        let dropped = state.requests.push(request);
        drop(state);
        self.wake.notify();
        Ok(dropped)
    }

    fn emit_batch(&self, batch: LifecycleBatch) -> Result<(), String> {
        if batch.events.is_empty() {
            return Ok(());
        }
        let shard = batch.shard % self.queues.len();
        if let Some(LifecycleRequest::Batch(dropped)) =
            self.enqueue(shard, LifecycleRequest::Batch(batch), false)?
        {
            self.dropped
                .fetch_add(dropped.events.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    fn report(&self, report_json: &str, config_json: &str) -> Result<String, String> {
        let mut flushed = Vec::with_capacity(self.queues.len());
        for shard in 0..self.queues.len() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.enqueue(shard, LifecycleRequest::Flush(tx), true)?;
            flushed.push(rx);
        }
        for rx in flushed {
            rx.recv().map_err(|error| error.to_string())?;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.enqueue(
            0,
            LifecycleRequest::Report(report_json.to_string(), config_json.to_string(), tx),
            true,
        )?;
        rx.recv().map_err(|error| error.to_string())?
    }

    fn close(&self) {
        for queue in self.queues.iter() {
            queue.lock().unwrap().closed = true;
        }
        self.wake.notify();
    }
}

impl Drop for RegisteredReporter {
    fn drop(&mut self) {
        self.close();
    }
}

type Reporters = Vec<(String, Arc<RegisteredReporter>)>;

static RUNS: OnceLock<Mutex<HashMap<String, Reporters>>> = OnceLock::new();

fn runs() -> &'static Mutex<HashMap<String, Reporters>> {
    RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

const LIFECYCLE_QUEUE_CAPACITY: usize = 8192;
const LIFECYCLE_MAX_SHARDS: usize = 4;

#[derive(Clone)]
pub struct LifecycleSink {
    reporters: Arc<Reporters>,
    shards: usize,
}

impl LifecycleSink {
    pub(crate) fn disabled() -> Self {
        Self {
            reporters: Arc::new(Vec::new()),
            shards: 1,
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.reporters.is_empty()
    }

    pub fn batch(&self, vu_id: u32) -> LifecycleBatch {
        LifecycleBatch::new(vu_id as usize % self.shards, self.is_enabled())
    }

    pub fn emit(&self, event: LifecycleEvent) {
        if self.is_enabled() {
            self.emit_batch(LifecycleBatch {
                shard: 0,
                events: vec![event],
                enabled: true,
            });
        }
    }

    pub fn emit_batch(&self, batch: LifecycleBatch) {
        if batch.events.is_empty() {
            return;
        }
        let reporters = self.reporters.clone();
        let last = reporters.len().saturating_sub(1);
        let mut batch = Some(batch);
        for (index, (_, reporter)) in reporters.iter().enumerate() {
            let next = if index == last {
                batch.take().expect("last reporter consumes the batch")
            } else {
                batch
                    .as_ref()
                    .expect("batch remains for later reporters")
                    .clone()
            };
            if let Err(error) = reporter.emit_batch(next) {
                eprintln!("[report] lifecycle reporter delivery failed: {error}");
            }
        }
    }
}

/// Start all 0.2 lifecycle reporters for one run and return the runner's
/// thread-safe event sink. Final-only 0.1 reporters are deliberately skipped.
pub fn start_run(
    run_id: &str,
    config: &ReportRunConfig,
    configuration: Value,
    scenario: Value,
) -> Result<LifecycleSink, String> {
    let shards = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(LIFECYCLE_MAX_SHARDS);
    let queue_capacity = LIFECYCLE_QUEUE_CAPACITY / shards;
    let mut registered = Vec::new();
    for reporter in &config.reporters {
        let Some(module) = super::wasm_reporter_module(&reporter.use_) else {
            continue;
        };
        let path = Path::new(module);
        let reporter = WasmReporter::load(path, reporter.with.output.as_deref())?;
        if !reporter.is_lifecycle() {
            continue;
        }
        let output = reporter.output.clone();
        let mut session = LifecycleSession::new(&reporter, path, &output)?;
        let queues = Arc::new(
            (0..shards)
                .map(|_| {
                    Mutex::new(ReporterQueueState {
                        requests: Queue::bounded(queue_capacity),
                        closed: false,
                    })
                })
                .collect::<Vec<_>>(),
        );
        let wake = Arc::new(WorkerWake::new());
        let worker_queues = Arc::clone(&queues);
        let worker_wake = Arc::clone(&wake);
        std::thread::spawn(move || {
            let mut next_shard = 0;
            loop {
                let sequence = worker_wake.sequence();
                let mut request = None;
                let mut closed = true;
                for offset in 0..worker_queues.len() {
                    let shard = (next_shard + offset) % worker_queues.len();
                    let mut state = worker_queues[shard].lock().unwrap();
                    if let Some(next) = state.requests.pop() {
                        request = Some(next);
                        next_shard = (shard + 1) % worker_queues.len();
                        break;
                    }
                    closed &= state.closed;
                }
                if let Some(request) = request {
                    match request {
                        LifecycleRequest::Batch(batch) => {
                            for event in batch.events {
                                let name = event.name;
                                let payload = event.into_json();
                                if let Err(error) = session.emit(name, &payload) {
                                    eprintln!("[report] lifecycle reporter {name} failed: {error}");
                                }
                            }
                        }
                        LifecycleRequest::Flush(reply) => {
                            let _ = reply.send(());
                        }
                        LifecycleRequest::Report(report, config, reply) => {
                            let _ = reply.send(session.report(&report, &config));
                        }
                    }
                } else if closed {
                    break;
                } else {
                    worker_wake.wait_for_change(sequence);
                }
            }
        });
        registered.push((
            module.to_string(),
            Arc::new(RegisteredReporter {
                queues,
                wake,
                dropped: AtomicU64::new(0),
            }),
        ));
    }
    if registered.is_empty() {
        return Ok(LifecycleSink::disabled());
    }
    runs()
        .lock()
        .unwrap()
        .insert(run_id.to_string(), registered.clone());
    let sink = LifecycleSink {
        reporters: Arc::new(registered),
        shards,
    };
    sink.emit(LifecycleEvent::json(
        "onStart",
        json!({
            "run_id": run_id,
            "environment": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "env_values": "masked"
            },
            "configuration": configuration,
            "scenario": scenario,
        }),
    ));
    Ok(sink)
}

/// Deliver onReport to a lifecycle reporter and remove it from the run map.
/// `None` means this module is final-only and should use the 0.1 delivery path.
pub fn finish_run(
    run_id: &str,
    module: &str,
    report_json: &str,
    config_json: &str,
) -> Option<Result<String, String>> {
    let session = runs()
        .lock()
        .unwrap()
        .get_mut(run_id)
        .and_then(|reporters| {
            let index = reporters
                .iter()
                .position(|(candidate, _)| candidate == module)?;
            Some(reporters.remove(index).1)
        })?;
    let result = session.report(report_json, config_json);
    let dropped = session.dropped.load(Ordering::Relaxed);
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

/// Whether a compiled component exports the 0.2 lifecycle interface.
pub(crate) fn is_lifecycle_component(component: &wasmtime::component::Component) -> bool {
    let Ok(engine) = engine() else { return false };
    component
        .component_type()
        .exports(engine)
        .any(|(name, _)| name.starts_with("perfscale:reporter/lifecycle@0.2."))
}

/// Link the 0.2 emit-file import alongside the 0.1 import.
pub(crate) fn add_host(linker: &mut Linker<HostState>) -> Result<(), String> {
    bindings::perfscale::reporter::host::add_to_linker::<HostState, HasLifecycleReporter>(
        linker,
        |state| state,
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::ReporterConfig;
    use std::path::PathBuf;

    pub(crate) fn fixture() -> PathBuf {
        std::env::var_os("PERFSCALE_LIFECYCLE_FIXTURE").map(PathBuf::from).unwrap_or_else(|| {
            Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../perfscale-library-sdk/examples/lifecycle-reporter/target/wasm32-wasip2/release/perfscale_lifecycle_reporter_example.wasm"
            )).to_path_buf()
        })
    }

    #[test]
    fn worker_wake_preserves_notifications_sent_before_waiting() {
        let wake = WorkerWake::new();
        let sequence = wake.sequence();
        wake.notify();
        wake.wait_for_change(sequence);
        assert_eq!(wake.sequence(), sequence + 1);
    }

    #[test]
    fn reporter_queue_is_bounded_and_drops_oldest_without_blocking() {
        let reporter = RegisteredReporter {
            queues: Arc::new(vec![Mutex::new(ReporterQueueState {
                requests: Queue::bounded(2),
                closed: false,
            })]),
            wake: Arc::new(WorkerWake::new()),
            dropped: AtomicU64::new(0),
        };
        for event in ["first", "second", "third"] {
            let mut batch = LifecycleBatch::new(0, true);
            batch.emit(LifecycleEvent::json(event, Value::Null));
            reporter.emit_batch(batch).unwrap();
        }
        assert_eq!(reporter.dropped.load(Ordering::Relaxed), 1);
        let mut state = reporter.queues[0].lock().unwrap();
        assert_eq!(state.requests.len(), 2);
        for expected in ["second", "third"] {
            let Some(LifecycleRequest::Batch(batch)) = state.requests.pop() else {
                panic!("expected lifecycle batch")
            };
            assert_eq!(batch.events[0].name, expected);
        }
    }

    #[test]
    fn lifecycle_events_share_one_component_until_on_report() {
        let _lock = crate::report::wasm::tests::cache_test_lock();
        let module = fixture();
        if !module.exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let run_id = format!("lifecycle-{}", uuid::Uuid::new_v4());
        let config = ReportRunConfig {
            reporters: vec![ReporterConfig {
                use_: format!("wasm:{}", module.display()),
                during_run: false,
                interval_ms: None,
                labels: Default::default(),
                max_series: None,
                max_samples: None,
                with: crate::report::ReporterWith {
                    output: Some(dir.path().display().to_string()),
                    ..Default::default()
                },
            }],
            ..Default::default()
        };
        let sink = start_run(
            &run_id,
            &config,
            serde_json::json!({"vus": 1}),
            serde_json::json!({"steps": []}),
        )
        .unwrap();
        for event in [
            "onBefore",
            "onIteration",
            "onStep",
            "onStdout",
            "onError",
            "onAfter",
        ] {
            sink.emit(LifecycleEvent::json(
                event,
                serde_json::json!({"event": event}),
            ));
        }
        let summary = finish_run(
            &run_id,
            &module.to_string_lossy(),
            "{\"schemaVersion\":\"report@v1\"}",
            "{}",
        )
        .expect("lifecycle reporter")
        .unwrap();
        assert_eq!(summary, "8 events");
        let events = std::fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
        let names = events
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["event"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "onStart",
                "onBefore",
                "onIteration",
                "onStep",
                "onStdout",
                "onError",
                "onAfter",
                "onReport"
            ]
        );
    }
}

#[cfg(test)]
mod runner_tests {
    use super::*;
    use crate::report::ReporterConfig;
    use crate::runner::LogLine;
    use crate::step::RunConfig;
    use tokio::sync::mpsc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)]
    async fn native_runner_emits_lifecycle_in_order() {
        let _lock = crate::report::wasm::tests::cache_test_lock();
        let module = tests::fixture();
        if !module.exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let run_id = format!("runner-lifecycle-{}", uuid::Uuid::new_v4());
        let config = ReportRunConfig {
            reporters: vec![ReporterConfig {
                use_: format!("wasm:{}", module.display()),
                during_run: false,
                interval_ms: None,
                labels: Default::default(),
                max_series: None,
                max_samples: None,
                with: crate::report::ReporterWith {
                    output: Some(dir.path().display().to_string()),
                    ..Default::default()
                },
            }],
            ..Default::default()
        };
        let steps = crate::yaml::parse_test_file(
            "steps:\n  - use: std/log@v1\n    with: { message: hello }",
        )
        .unwrap()
        .steps;
        let before = crate::yaml::parse_test_file(
            "steps:\n  - use: std/log@v1\n    with: { message: before }",
        )
        .unwrap()
        .steps;
        let after = crate::yaml::parse_test_file(
            "steps:\n  - use: std/log@v1\n    with: { message: after }",
        )
        .unwrap()
        .steps;
        let (tx, rx) = mpsc::channel::<LogLine>(128);
        let outcome = crate::step::runner::run_native(
            steps,
            before,
            after,
            RunConfig {
                vus: 1,
                duration: "10ms".into(),
                run_id_override: Some(run_id.clone()),
                report: Some(config),
                ..Default::default()
            },
            Default::default(),
            Default::default(),
            Vec::new(),
            false,
            tx,
            None,
        )
        .await;
        assert!(!outcome.failed());
        drop(rx);
        let summary = finish_run(
            &run_id,
            &module.to_string_lossy(),
            "{\"schemaVersion\":\"report@v1\"}",
            "{}",
        )
        .expect("lifecycle reporter")
        .unwrap();
        assert!(summary.ends_with(" events"));
        let events = std::fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
        let names = events
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["event"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(&names[..3], ["onStart", "onBefore", "onStep"]);
        assert_eq!(
            &names[names.len() - 4..],
            ["onAfter", "onStep", "onStdout", "onReport"]
        );
        assert!(names.iter().any(|name| name == "onIteration"));
        let stdout = events
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| {
                event["event"] == "onStdout"
                    && event["payload"]["phase"] == "step"
                    && event["payload"]["text"] == "hello"
            })
            .expect("masked step stdout event");
        assert_eq!(stdout["payload"]["step"], "std/log@v1");
        assert_eq!(stdout["payload"]["action"], "std/log@v1");
        assert_eq!(stdout["payload"]["vu_id"], 1);
        assert_eq!(stdout["payload"]["iteration"], 1);
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use crate::report::ReporterConfig;

    fn rng(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    fn random_payload(state: &mut u64) -> Value {
        let n = rng(state) % 6;
        match n {
            0 => Value::Null,
            1 => Value::Bool(rng(state) & 1 == 0),
            2 => Value::Number((rng(state) % 1000).into()),
            3 => Value::String(format!("event-{}-😀", rng(state))),
            4 => serde_json::json!({"nested": [rng(state), "text", true]}),
            _ => serde_json::json!({"error": {"message": rng(state).to_string()}}),
        }
    }

    fn config(dir: &Path, module: &Path) -> ReportRunConfig {
        ReportRunConfig {
            reporters: vec![ReporterConfig {
                use_: format!("wasm:{}", module.display()),
                during_run: false,
                interval_ms: None,
                labels: Default::default(),
                max_series: None,
                max_samples: None,
                with: crate::report::ReporterWith {
                    output: Some(dir.display().to_string()),
                    ..Default::default()
                },
            }],
            ..Default::default()
        }
    }

    #[test]
    fn lifecycle_sequence_properties_hold_for_random_payloads() {
        let _lock = crate::report::wasm::tests::cache_test_lock();
        let module = tests::fixture();
        if !module.exists() {
            return;
        }
        let mut state = 0x5eed_cafe_d15c_0deau64;
        for case in 0..24 {
            let dir = tempfile::tempdir().unwrap();
            let run_id = format!("property-{case}-{}", uuid::Uuid::new_v4());
            let sink = start_run(
                &run_id,
                &config(dir.path(), &module),
                serde_json::json!({"case": case}),
                serde_json::json!({"steps": []}),
            )
            .unwrap();
            let events = [
                "onBefore",
                "onIteration",
                "onStep",
                "onStdout",
                "onError",
                "onAfter",
            ];
            let count = 8 + (rng(&mut state) % 24) as usize;
            for _ in 0..count {
                let event = events[rng(&mut state) as usize % events.len()];
                sink.emit(LifecycleEvent::json(event, random_payload(&mut state)));
            }
            let summary = finish_run(
                &run_id,
                &module.to_string_lossy(),
                "{\"schemaVersion\":\"report@v1\"}",
                "{}",
            )
            .expect("lifecycle reporter")
            .unwrap();
            assert_eq!(summary, format!("{} events", count + 2));
            let events = std::fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
            let names = events
                .lines()
                .map(|line| {
                    serde_json::from_str::<Value>(line).unwrap()["event"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect::<Vec<_>>();
            assert_eq!(names.first().map(String::as_str), Some("onStart"));
            assert_eq!(names.last().map(String::as_str), Some("onReport"));
            assert_eq!(names.len(), count + 2);
        }
    }

    #[test]
    fn unknown_events_and_random_payloads_never_panic() {
        let _lock = crate::report::wasm::tests::cache_test_lock();
        let module = tests::fixture();
        if !module.exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let reporter = WasmReporter::load(&module, Some(dir.path().to_str().unwrap())).unwrap();
        let mut session = LifecycleSession::new(&reporter, &module, dir.path()).unwrap();
        let mut state = 0xf022_0bad_c0deu64;
        for index in 0..5000 {
            let event = match index % 7 {
                0 => "unknown",
                1 => "",
                2 => "onstart",
                3 => "onStart\0",
                4 => "on🙂",
                _ => "not-an-event",
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                session.emit(event, &random_payload(&mut state))
            }));
            assert!(result.is_ok(), "panicked at iteration {index}");
            assert!(
                result.unwrap().is_err(),
                "unknown event accepted at {index}"
            );
        }
    }
}
