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

- **Broader, reproducible benchmarks**: the benchmark suite now exercises
  WebSocket, gRPC, raw TCP/UDP, SQL, pub/sub, shared variables, source IPs,
  and self-contained LLM workloads alongside HTTP. Docker-backed fixtures and
  protocol validation make cross-engine comparisons easier to reproduce in CI
  and locally.

- **Stronger API and ABI stability checks**: property-based contract tests and
  a sharded mutation-testing workflow now cover wire contracts, TPC-A/B
  invariants, batch boundaries, and duration parsing. Regression tests verify
  TPC timing against an independent wall clock and guard against non-terminating
  duration-parser mutations.

- **More reliable wasm publishing**: release builds pass the tag explicitly to
  the wasm package jobs and publish packages from their verified local paths.
