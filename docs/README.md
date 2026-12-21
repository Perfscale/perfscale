# perfscale documentation

perfscale is a single CLI for running load tests with [k6](https://k6.io),
[locust](https://locust.io), or perfscale's own native step engine — plus a
tiny local dev server for collecting results.

## Start here

- [Getting started](getting-started.md) — install, first run, first results
- [Guides](guides/index.mdx) — task-oriented load-testing recipes and YAML examples
- [OSS and Pro feature matrix](oss-pro-matrix.md) — editions, protocols and copy-paste use cases
- [YAML reference](yaml-reference.md) — the `test.yaml` / `config.yaml` formats
- [Library SDKs](library-sdk.md) — author WASM value-generator libraries in
  Rust, TypeScript, or Go
- [Custom steps](core/custom-steps.md) — build a WASM action with outputs,
  checks, metrics, and sandboxed host capabilities
- [Custom reporters](core/custom-reporters.md) — turn `report@v1` into your
  own text, JSON, or multi-file output with a WASM reporter

## CLI (`perfscale` binary)

- [Commands](cli/commands.md) — `run`, `serve`, `lint`, and `schema` reference
- [Recipes](cli/examples.md) — copy-paste examples for common workflows
- [Benchmarks](benchmarks.md) — engine comparison methodology & CI runs
- [WebAssembly builds](wasm.md) — the engine in WebContainers, Node and browsers: `wasm-nodejs` vs `wasm-web` targets and their limits
- [MCP server](mcp.md) — drive perfscale from AI agents over the Model Context Protocol
- [Coding agents](agents.md) — `init-skills` / `init-agents`: skills, agent definitions, and prompts for Claude Code, Codex, Copilot, opencode, VS Code

## Core (`perfscale-core` library)

- [Architecture](core/architecture.md) — how the pieces fit together
- [Runners](core/runners.md) — k6, locust, JMeter, and the native engine
- [Actions](core/actions.md) — `std/http`, `std/tcp`, `std/udp`, `std/ws*`
  (WebSocket), `std/graphql` (GraphQL), `std/grpc*` (gRPC), `std/db-*` (SQL databases), `std/check`,
  `std/sleep`, `std/log`,
  `std/file-*`, `std/child_process`, `std/kill_process`,
  `std/set_shared_variable`, `std/get_shared_variable`, `std/thresholds`
- [Setup and teardown](core/setup-teardown.md) — `before:`/`after:` lifecycle,
  `config.*`/`vars.*` data flow, background processes
- [Imports](core/imports.md) — compose test/config documents from a shared
  base: local paths, HTTP URLs, git repos; merge semantics, caching, and the
  `--allow-remote-import` security gate
- [Libraries guide](core/libraries.md) — custom value generators for
  `${alias.fn(...)}` tokens: the `@std/random` built-in, WASM components,
  the capability sandbox, and authoring your own with the Rust / TypeScript
  / Go SDKs
- [Custom steps guide](core/custom-steps.md) — complete `lib/<alias>/<step>`
  example: manifest, build, YAML, outputs, metrics, and capabilities
- [Custom reporters guide](core/custom-reporters.md) — complete WASM
  reporter example: `report@v1`, `emit`, configuration, and tests
- [Metrics](core/metrics.md) — `http_req_*`, `[stats]` lines, custom
  counters/histograms, `--quiet`, summary forwarding
- [Lifecycle reporters](core/lifecycle-reporters.md) — `onStart`, `onBefore`,
  `onIteration`, `onStep`, `onError`, `onAfter`, and `onReport` in one
  stateful WASM component
- [WebSocket guide](core/websocket.md) — sessions, live connections, message
  RTT, assertions
- [GraphQL guide](core/graphql.md) — queries/mutations, introspection
  schema validation
- [gRPC guide](core/grpc.md) — dynamic schemas (reflection / descriptor
  sets), unary calls, streams
- [Shared variables guide](core/shared-variables.md) — cross-VU shared
  mutable state: counters, producer/consumer queues, barriers
- [GPU metrics guide](core/gpu.md) — utilization/VRAM/temp/power during a
  run, `nvidia-smi` and dcgm-exporter sources
- [JMeter guide](core/jmeter.md) — run existing `.jmx` plans headless,
  translated k6-compatible summary, parameterization, limits
- [Docker](core/docker.md) — ready-to-run ghcr.io images (slim and
  k6-bundled flavors), mounting scenarios, CI recipes
- [Kubernetes](core/kubernetes.md) — the perfscaled agent Helm chart
  (DaemonSet, fleet library policy, cache volume) and one-shot CLI Jobs

## For contributors

- [Repository README](../README.md) — layout, local development, release builds
- [Examples](../examples/) — runnable sample files for each engine
- [JSON Schemas](../schema/) — generated schemas for editor autocomplete
