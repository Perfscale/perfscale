# Upcoming release

<!--
Release notes for the next release, written as features land.

- Append short, user-facing entries below this comment as you merge changes
  (what changed and why a user cares — not commit messages).
- On a `v*` tag, the release workflow publishes everything below the comment
  as the release body (with the auto-generated changelog appended), then
  resets this file back to the template.
- If this file has no entries at tag time, the release falls back to
  auto-generated notes and the workflow prints a warning.
-->

- **Opt-in tracing WASM reporters (ABI 0.2)**: every reporter receives the final
  `onReport` with per-step `report@v1` aggregates by default. Setting
  `trace: true` opts a 0.2 component into `onStart`, `onBefore`, `onIteration`,
  `onStep`, `onStdout`, `onError`, and `onAfter`, retaining one component
  instance across events. Existing 0.1 components keep working unchanged.
  TypeScript, Rust, and Go WIT bindings are included. Tracing uses bounded
  asynchronous shard queues, keeping slow reporters off the VU hot path;
  `onReport` flushes pending events and reports any backpressure drops.
- **Resource-aware metrics delivery**: serve streaming can now pause on host
  RAM (`report.max_ram_percent`), working-filesystem disk utilization
  (`report.max_disk_percent`), and combined network throughput
  (`report.max_network_mbps`), alongside the existing CPU gate. Each new gate
  defaults to `0` (disabled), and final delivery always flushes without waiting.
