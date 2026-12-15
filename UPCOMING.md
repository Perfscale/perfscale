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

- **Lifecycle WASM reporters (ABI 0.2)**: a reporter can now implement
  `onStart`, `onBefore`, `onIteration`, `onStep`, `onStdout`, `onError`, and `onAfter`
  in addition to the final `onReport`. One component instance is retained
  across events, so guest state survives until the final report. Existing
  `perfscale:reporter@0.1.0` components keep working unchanged. TypeScript,
  Rust, and Go WIT bindings are included. High-frequency events use a bounded
  asynchronous shard queues, keeping slow reporters off the VU hot path;
  iteration batching and worker-side JSON serialization reduce callback cost,
  while `onReport` flushes pending events and reports any backpressure drops.
- **Resource-aware metrics delivery**: serve streaming can now pause on host
  RAM (`report.max_ram_percent`), working-filesystem disk utilization
  (`report.max_disk_percent`), and combined network throughput
  (`report.max_network_mbps`), alongside the existing CPU gate. Each new gate
  defaults to `0` (disabled), and final delivery always flushes without waiting.
