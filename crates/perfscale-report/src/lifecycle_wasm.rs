//! Stateful `perfscale:reporter@0.2.0` lifecycle components.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use perfscale_queue::Queue;

use serde_json::{json, Value};
use wasmtime::component::Linker;
use wasmtime::{Store, StoreLimitsBuilder};
use wasmtime_wasi::WasiCtx;
use wasmtime_wasi_http::WasiHttpCtx;

use super::wasm::{WasmReporter, REPORTER_FUEL, REPORTER_MEMORY_CAP};
use crate::library::wasm::{engine, net_allowlist, off_runtime, HostState};
use crate::report::lifecycle::{LifecycleBatch, LifecycleEvent, LifecycleReporter, LifecycleSink};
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
}

struct ReporterQueueState {
    requests: Queue<LifecycleRequest>,
    closed: bool,
}

struct RegisteredReporter {
    queues: Arc<Vec<Mutex<ReporterQueueState>>>,
    wake: Arc<OnceLock<std::thread::Thread>>,
    worker: Mutex<Option<std::thread::JoinHandle<LifecycleSession>>>,
    dropped: AtomicU64,
}

impl RegisteredReporter {
    fn enqueue(
        &self,
        shard: usize,
        request: LifecycleRequest,
    ) -> Result<Option<LifecycleRequest>, String> {
        let mut state = self.queues[shard].lock().unwrap();
        if state.closed {
            return Err("lifecycle reporter worker stopped".into());
        }
        let dropped = state.requests.push(request);
        drop(state);
        if let Some(thread) = self.wake.get() {
            thread.unpark();
        }
        Ok(dropped)
    }

    fn emit_batch(&self, batch: LifecycleBatch) -> Result<(), String> {
        if batch.events.is_empty() {
            return Ok(());
        }
        let shard = batch.shard % self.queues.len();
        if let Some(LifecycleRequest::Batch(dropped)) =
            self.enqueue(shard, LifecycleRequest::Batch(batch))?
        {
            self.dropped
                .fetch_add(dropped.events.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), String> {
        let mut flushed = Vec::with_capacity(self.queues.len());
        for shard in 0..self.queues.len() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.enqueue(shard, LifecycleRequest::Flush(tx))?;
            flushed.push(rx);
        }
        for rx in flushed {
            rx.recv().map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn report(&self, report_json: &str, config_json: &str) -> Result<String, String> {
        self.close();
        let worker = self.worker.lock().unwrap().take();
        let mut session = worker
            .ok_or_else(|| "lifecycle reporter already finished".to_string())?
            .join()
            .map_err(|_| "lifecycle reporter worker panicked".to_string())?;
        session.report(report_json, config_json)
    }

    fn close(&self) {
        for queue in self.queues.iter() {
            queue.lock().unwrap().closed = true;
        }
        if let Some(thread) = self.wake.get() {
            thread.unpark();
        }
    }
}

impl Drop for RegisteredReporter {
    fn drop(&mut self) {
        self.close();
    }
}

impl LifecycleReporter for RegisteredReporter {
    fn emit_batch(&self, batch: LifecycleBatch) -> Result<(), String> {
        RegisteredReporter::emit_batch(self, batch)
    }

    fn flush(&self) -> Result<(), String> {
        RegisteredReporter::flush(self)
    }

    fn report(&self, report_json: &str, config_json: &str) -> Result<String, String> {
        RegisteredReporter::report(self, report_json, config_json)
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

const LIFECYCLE_QUEUE_CAPACITY: usize = 8192;
const LIFECYCLE_MAX_SHARDS: usize = 4;

fn queue_capacity(shards: usize) -> usize {
    LIFECYCLE_QUEUE_CAPACITY / shards
}

fn next_shard(shard: usize, shards: usize) -> usize {
    (shard + 1) % shards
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
    let queue_capacity = queue_capacity(shards);
    let mut registered = Vec::new();
    for reporter in &config.reporters {
        if !reporter.trace {
            continue;
        }
        let Some(module) = crate::report::wasm_reporter_module(&reporter.use_) else {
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
        let wake = Arc::new(OnceLock::new());
        let worker_queues = Arc::clone(&queues);
        let worker_wake = Arc::clone(&wake);
        let worker = std::thread::spawn(move || {
            let _ = worker_wake.set(std::thread::current());
            let mut next_shard = 0;
            loop {
                let mut request = None;
                let mut closed = true;
                for offset in 0..worker_queues.len() {
                    let shard = (next_shard + offset) % worker_queues.len();
                    let mut state = worker_queues[shard].lock().unwrap();
                    if let Some(next) = state.requests.pop() {
                        request = Some(next);
                        next_shard = self::next_shard(shard, worker_queues.len());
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
                    }
                } else if closed {
                    break;
                } else {
                    std::thread::park();
                }
            }
            session
        });
        registered.push((
            module.to_string(),
            Arc::new(RegisteredReporter {
                queues,
                wake,
                worker: Mutex::new(Some(worker)),
                dropped: AtomicU64::new(0),
            }) as Arc<dyn LifecycleReporter>,
        ));
    }
    if registered.is_empty() {
        return Ok(LifecycleSink::new(Vec::new(), 1));
    }
    let sink = LifecycleSink::new(registered, shards);
    crate::report::lifecycle_wasm::register_run(run_id, &sink);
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

pub use crate::report::lifecycle_wasm::finish_run;

pub fn report_once(
    module: &Path,
    output: Option<&str>,
    report_json: &str,
    config_json: &str,
) -> Result<String, String> {
    let reporter = WasmReporter::load(module, output)?;
    let mut session = LifecycleSession::new(&reporter, module, &reporter.output)?;
    session.report(report_json, config_json)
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
    fn reporter_queue_is_bounded_and_drops_oldest_without_blocking() {
        let reporter = RegisteredReporter {
            queues: Arc::new(vec![Mutex::new(ReporterQueueState {
                requests: Queue::bounded(2),
                closed: false,
            })]),
            wake: Arc::new(OnceLock::new()),
            worker: Mutex::new(None),
            dropped: AtomicU64::new(0),
        };
        for event in ["first", "second", "third"] {
            let mut batch = LifecycleBatch::new(0, true);
            batch.emit(LifecycleEvent::json(event, Value::Null));
            reporter.emit_batch(batch).unwrap();
        }
        assert_eq!(reporter.dropped.load(Ordering::Relaxed), 1);
        assert_eq!(LifecycleReporter::dropped(&reporter), 1);
        let mut state = reporter.queues[0].lock().unwrap();
        assert_eq!(state.requests.len(), 2);
        for expected in ["second", "third"] {
            match state.requests.pop() {
                Some(LifecycleRequest::Batch(batch)) => {
                    assert_eq!(batch.events[0].name, expected);
                }
                _ => panic!("expected lifecycle batch"),
            }
        }
    }

    fn test_reporter(shards: usize) -> RegisteredReporter {
        RegisteredReporter {
            queues: Arc::new(
                (0..shards)
                    .map(|_| {
                        Mutex::new(ReporterQueueState {
                            requests: Queue::bounded(2),
                            closed: false,
                        })
                    })
                    .collect(),
            ),
            wake: Arc::new(OnceLock::new()),
            worker: Mutex::new(None),
            dropped: AtomicU64::new(0),
        }
    }

    #[test]
    fn batches_use_their_shard_and_dropped_defaults_to_zero() {
        let reporter = test_reporter(2);
        let mut batch = LifecycleBatch::new(1, true);
        batch.emit(LifecycleEvent::json("onStep", Value::Null));
        reporter.emit_batch(batch).unwrap();
        assert!(reporter.queues[0].lock().unwrap().requests.is_empty());
        assert_eq!(reporter.queues[1].lock().unwrap().requests.len(), 1);
        assert_eq!(LifecycleReporter::dropped(&reporter), 0);
        assert_eq!(queue_capacity(4), 2048);
        assert_eq!(next_shard(0, 2), 1);
        assert_eq!(next_shard(1, 2), 0);
    }

    #[test]
    fn close_and_drop_close_every_queue() {
        let reporter = test_reporter(2);
        reporter.close();
        assert!(reporter
            .queues
            .iter()
            .all(|queue| queue.lock().unwrap().closed));
        let reporter = test_reporter(2);
        let queues = Arc::clone(&reporter.queues);
        drop(reporter);
        assert!(queues.iter().all(|queue| queue.lock().unwrap().closed));
    }

    #[test]
    fn flush_waits_for_every_shard_acknowledgement() {
        let reporter = Arc::new(test_reporter(2));
        let flushing = {
            let reporter = Arc::clone(&reporter);
            std::thread::spawn(move || reporter.flush())
        };
        for queue in reporter.queues.iter() {
            let request = (0..100).find_map(|_| {
                let request = queue.lock().unwrap().requests.pop();
                if request.is_none() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                request
            });
            match request {
                Some(LifecycleRequest::Flush(reply)) => reply.send(()).unwrap(),
                _ => panic!("flush request must reach the worker queue"),
            }
        }
        flushing.join().unwrap().unwrap();
    }

    #[test]
    fn lifecycle_component_is_final_only_without_trace_opt_in() {
        let _lock = crate::wasm::tests::cache_test_lock();
        let module = fixture();
        if !module.exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let run_id = format!("final-only-{}", uuid::Uuid::new_v4());
        let config = ReportRunConfig {
            reporters: vec![ReporterConfig {
                use_: format!("wasm:{}", module.display()),
                during_run: false,
                trace: false,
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
        let sink = start_run(&run_id, &config, json!({}), json!({})).unwrap();
        assert!(!sink.is_enabled());
        assert!(finish_run(&run_id, &module.to_string_lossy(), "{}", "{}").is_none());
        let reporter = WasmReporter::load(&module, Some(dir.path().to_str().unwrap())).unwrap();
        let summary = if reporter.is_lifecycle() {
            report_once(
                &module,
                Some(dir.path().to_str().unwrap()),
                "{\"schemaVersion\":\"report@v1\"}",
                "{}",
            )
        } else {
            reporter.run("{\"schemaVersion\":\"report@v1\"}", "{}")
        };
        assert_eq!(summary.unwrap(), "1 events");
        let events = std::fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
        assert_eq!(events.lines().count(), 1);
        assert!(events.contains("onReport"));
    }

    #[test]
    fn lifecycle_events_share_one_component_until_on_report() {
        let _lock = crate::wasm::tests::cache_test_lock();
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
                trace: true,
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
        crate::install();
        let _lock = crate::wasm::tests::cache_test_lock();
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
                trace: true,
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
        let (tx, mut rx) = mpsc::channel::<LogLine>(128);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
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
        drain.await.unwrap();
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
                trace: true,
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
        let _lock = crate::wasm::tests::cache_test_lock();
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
        let _lock = crate::wasm::tests::cache_test_lock();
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
