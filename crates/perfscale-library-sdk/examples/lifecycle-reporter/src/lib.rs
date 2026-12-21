mod bindings {
    wit_bindgen::generate!({
        path: "../../../../wit/reporter-lifecycle",
        world: "perfscale-lifecycle-reporter",
    });
}

use bindings::exports::perfscale::reporter::lifecycle::Guest as LifecycleGuest;
use bindings::exports::perfscale::reporter::reporter::Guest as ReporterGuest;
use bindings::perfscale::reporter::host;
use std::sync::Mutex;

static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct LifecycleReporter;

impl LifecycleGuest for LifecycleReporter {
    fn on_start(event_json: String) -> Result<(), String> {
        record("onStart", &event_json)
    }
    fn on_before(event_json: String) -> Result<(), String> {
        record("onBefore", &event_json)
    }
    fn on_iteration(event_json: String) -> Result<(), String> {
        record("onIteration", &event_json)
    }
    fn on_step(event_json: String) -> Result<(), String> {
        record("onStep", &event_json)
    }
    fn on_stdout(event_json: String) -> Result<(), String> {
        record("onStdout", &event_json)
    }
    fn on_error(event_json: String) -> Result<(), String> {
        record("onError", &event_json)
    }
    fn on_after(event_json: String) -> Result<(), String> {
        record("onAfter", &event_json)
    }
}

impl ReporterGuest for LifecycleReporter {
    fn on_report(report_json: String, _config_json: String) -> Result<String, String> {
        record("onReport", &report_json)?;
        let events = EVENTS.lock().unwrap().join("\n");
        host::emit_file("events.jsonl", &events)?;
        Ok(format!("{} events", EVENTS.lock().unwrap().len()))
    }
}

fn record(name: &str, payload: &str) -> Result<(), String> {
    let value: serde_json::Value = serde_json::from_str(payload)
        .map_err(|error| format!("invalid {name} payload: {error}"))?;
    EVENTS
        .lock()
        .unwrap()
        .push(serde_json::json!({"event": name, "payload": value}).to_string());
    Ok(())
}

bindings::export!(LifecycleReporter with_types_in bindings);
