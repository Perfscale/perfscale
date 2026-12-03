//! wasm32 stand-in for `step::process`: a host without subprocesses has no
//! managed processes. The registry keeps the runner's calls compiling;
//! `std/child_process@v1` / `std/kill_process@v1` themselves report "not
//! available in the wasm build" from the action dispatch.

#[derive(Debug, Default)]
pub struct ProcessRegistry;

impl ProcessRegistry {
    pub fn new() -> Self {
        Self
    }

    pub fn alias(&self, _step: &str, _name: &str) {}

    pub async fn shutdown_all(&self) {}
}
