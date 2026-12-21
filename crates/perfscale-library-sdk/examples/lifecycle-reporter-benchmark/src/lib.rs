mod bindings {
    wit_bindgen::generate!({
        path: "../../../../wit/reporter-lifecycle",
        world: "perfscale-lifecycle-reporter",
    });
}

use bindings::exports::perfscale::reporter::lifecycle::Guest as LifecycleGuest;
use bindings::exports::perfscale::reporter::reporter::Guest as ReporterGuest;

struct BenchmarkReporter;

impl LifecycleGuest for BenchmarkReporter {
    fn on_start(_event_json: String) -> Result<(), String> {
        Ok(())
    }
    fn on_before(_event_json: String) -> Result<(), String> {
        Ok(())
    }
    fn on_iteration(_event_json: String) -> Result<(), String> {
        Ok(())
    }
    fn on_step(_event_json: String) -> Result<(), String> {
        Ok(())
    }
    fn on_stdout(_event_json: String) -> Result<(), String> {
        Ok(())
    }
    fn on_error(_event_json: String) -> Result<(), String> {
        Ok(())
    }
    fn on_after(_event_json: String) -> Result<(), String> {
        Ok(())
    }
}

impl ReporterGuest for BenchmarkReporter {
    fn on_report(_report_json: String, _config_json: String) -> Result<String, String> {
        Ok("benchmark complete".into())
    }
}

bindings::export!(BenchmarkReporter with_types_in bindings);
