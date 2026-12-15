#[cfg(feature = "wasm-libs")]
use serde_json::json;
use serde_json::Value;
#[cfg(feature = "wasm-libs")]
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum ActionDetail {
    None,
    Text(String),
    Error(Value),
}

#[derive(Debug, Clone)]
pub enum LifecyclePayload {
    Json(Value),
    Iteration {
        vu_id: u32,
        iteration: u64,
    },
    Action {
        phase: &'static str,
        step: String,
        action: String,
        vu_id: Option<u32>,
        iteration: Option<u64>,
        detail: ActionDetail,
    },
}

#[derive(Debug, Clone)]
pub struct LifecycleEvent {
    pub name: &'static str,
    pub payload: LifecyclePayload,
}

impl LifecycleEvent {
    pub fn json(name: &'static str, payload: Value) -> Self {
        Self {
            name,
            payload: LifecyclePayload::Json(payload),
        }
    }

    pub fn iteration(vu_id: u32, iteration: u64) -> Self {
        Self {
            name: "onIteration",
            payload: LifecyclePayload::Iteration { vu_id, iteration },
        }
    }

    pub fn action(
        name: &'static str,
        phase: &'static str,
        step: &str,
        action: &str,
        context: Option<(u32, u64)>,
        detail: ActionDetail,
    ) -> Self {
        Self {
            name,
            payload: LifecyclePayload::Action {
                phase,
                step: step.to_string(),
                action: action.to_string(),
                vu_id: context.map(|(vu_id, _)| vu_id),
                iteration: context.map(|(_, iteration)| iteration),
                detail,
            },
        }
    }

    #[cfg(feature = "wasm-libs")]
    pub fn into_json(self) -> Value {
        match self.payload {
            LifecyclePayload::Json(value) => value,
            LifecyclePayload::Iteration { vu_id, iteration } => {
                json!({"vu_id": vu_id, "iteration": iteration})
            }
            LifecyclePayload::Action {
                phase,
                step,
                action,
                vu_id,
                iteration,
                detail,
            } => {
                let mut payload = json!({
                    "phase": phase,
                    "step": step,
                    "action": action,
                });
                if let Some(vu_id) = vu_id {
                    payload["vu_id"] = json!(vu_id);
                }
                if let Some(iteration) = iteration {
                    payload["iteration"] = json!(iteration);
                }
                match detail {
                    ActionDetail::None => {}
                    ActionDetail::Text(text) => payload["text"] = json!(text),
                    ActionDetail::Error(error) => payload["error"] = error,
                }
                payload
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct LifecycleBatch {
    #[cfg(feature = "wasm-libs")]
    pub shard: usize,
    pub events: Vec<LifecycleEvent>,
    pub(crate) enabled: bool,
}

impl LifecycleBatch {
    pub fn new(shard: usize, enabled: bool) -> Self {
        #[cfg(not(feature = "wasm-libs"))]
        let _ = shard;
        Self {
            #[cfg(feature = "wasm-libs")]
            shard,
            events: if enabled {
                Vec::with_capacity(8)
            } else {
                Vec::new()
            },
            enabled,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn emit(&mut self, event: LifecycleEvent) {
        if self.enabled {
            self.events.push(event);
        }
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

#[cfg(feature = "wasm-libs")]
pub trait LifecycleReporter: Send + Sync {
    fn emit_batch(&self, batch: LifecycleBatch) -> Result<(), String>;
    fn flush(&self) -> Result<(), String>;
    fn report(&self, report_json: &str, config_json: &str) -> Result<String, String>;
    fn dropped(&self) -> u64 {
        0
    }
}

#[cfg(feature = "wasm-libs")]
pub type Reporters = Vec<(String, Arc<dyn LifecycleReporter>)>;

#[cfg(feature = "wasm-libs")]
#[derive(Clone)]
pub struct LifecycleSink {
    reporters: Arc<Reporters>,
    shards: usize,
}

#[cfg(feature = "wasm-libs")]
impl LifecycleSink {
    pub(crate) fn disabled() -> Self {
        Self {
            reporters: Arc::new(Vec::new()),
            shards: 1,
        }
    }

    pub fn new(reporters: Reporters, shards: usize) -> Self {
        Self {
            reporters: Arc::new(reporters),
            shards: shards.max(1),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.reporters.is_empty()
    }

    pub(crate) fn reporters(&self) -> &Arc<Reporters> {
        &self.reporters
    }

    pub fn batch(&self, vu_id: u32) -> LifecycleBatch {
        LifecycleBatch::new(vu_id as usize % self.shards, self.is_enabled())
    }

    pub fn emit(&self, event: LifecycleEvent) {
        if self.is_enabled() {
            if event.name == "onAfter" {
                for (_, reporter) in self.reporters.iter() {
                    if let Err(error) = reporter.flush() {
                        eprintln!("[report] lifecycle reporter flush failed: {error}");
                    }
                }
            }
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
        let last = self.reporters.len().saturating_sub(1);
        let mut batch = Some(batch);
        for (index, (_, reporter)) in self.reporters.iter().enumerate() {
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

#[cfg(all(test, feature = "wasm-libs"))]
mod tests {
    use super::*;

    #[test]
    fn disabled_batch_does_not_allocate_event_storage() {
        let mut batch = LifecycleBatch::new(0, false);
        assert_eq!(batch.events.capacity(), 0);
        batch.emit(LifecycleEvent::json("onStep", Value::Null));
        assert!(batch.is_empty());
    }

    #[test]
    fn typed_action_preserves_the_reporter_json_shape() {
        let event = LifecycleEvent::action(
            "onStdout",
            "step",
            "health",
            "std/http@v1",
            Some((3, 7)),
            ActionDetail::Text("ok".into()),
        );
        assert_eq!(event.name, "onStdout");
        assert_eq!(
            event.into_json(),
            json!({
                "phase": "step",
                "step": "health",
                "action": "std/http@v1",
                "vu_id": 3,
                "iteration": 7,
                "text": "ok",
            })
        );
    }

    #[test]
    fn setup_action_omits_vu_context() {
        let event = LifecycleEvent::action(
            "onStep",
            "before",
            "setup",
            "std/log@v1",
            None,
            ActionDetail::None,
        );
        assert_eq!(
            event.into_json(),
            json!({"phase": "before", "step": "setup", "action": "std/log@v1"})
        );
    }
}
