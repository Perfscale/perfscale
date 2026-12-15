//! Reporter delivery, resource gates, exporters and WASM lifecycle runtime.

pub mod cpu;
pub mod delivery;
pub mod lifecycle_wasm;
#[cfg(not(target_arch = "wasm32"))]
pub mod otel;
pub mod prometheus_rw;
pub mod resources;
pub mod serve;
pub mod wasm;

pub use perfscale_core::report;
pub use perfscale_core::{gpu, import, library, metrics, rt, runner, step, yaml};
pub use report::{reporters, stream, v1};
pub use report::{
    snapshot_to_samples, wasm_reporter_module, MetricSnapshot, ReportRunConfig, ReporterConfig,
    Sample, SeriesSnapshot,
};
pub use serve::{Auth, DuringRunShipper};

pub fn install() {
    report::lifecycle_wasm::register_start_run(lifecycle_wasm::start_run);
    report::reporters::register_wasm_validator(|reporter, module| {
        wasm::WasmReporter::check(std::path::Path::new(module))
            .map_err(|error| format!("reporter '{}': {error}", reporter.use_))
    });
}
