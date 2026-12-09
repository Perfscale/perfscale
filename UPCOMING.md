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

- **Local control-plane UI**: `perfscale serve` now provides an overview,
  persistent run history, detailed threshold/step/metric views, live telemetry,
  and offline docs. Reports survive restarts in `.perfscale/serve/runs.jsonl`
  (configurable with `--data-dir`), with no cloud account or external database.

- **Persistent raw TCP/UDP sessions**: new `std/tcp-connect@v1`,
  `std/tcp-send@v1`, `std/tcp-exchange@v1`, `std/tcp-recv@v1`, `std/tcp-close@v1` and matching UDP
  actions support multi-exchange scenarios. `scope: vu` reuses sockets across
  iterations, preserving TCP connections and UDP source ports for realistic
  warm-load and soak testing.

- **Scheduled soak coverage**: a daily workflow runs independent raw TCP/UDP,
  TLS, Basic auth, and Bearer auth YAML scenarios with SLO thresholds and
  downloadable JSON results. HTTP/2 prior-knowledge soak coverage is included.

- **HTTP/2 for ordinary HTTP steps**: `std/http@v1` now accepts
  `version: http2` for TLS ALPN and `version: http2-prior` for plaintext
  prior-knowledge connections. Dedicated HTTP/2 client pools preserve VU and
  source-IP pinning; the daily benchmark compares HTTP/1.1 with HTTP/2.

- **Reusable Rust extension contracts**: new `perfscale-metrics`,
  `perfscale-step`, and `perfscale-transport` crates share metric batches,
  step outputs, protocol targets, and transport observations independently of
  the engine. Existing `perfscale-core` action APIs remain source-compatible.

- **HTTP/3 over QUIC**: `std/http@v1` accepts `version: http3` for native
  HTTPS workloads, with QUIC connection reuse, VU/source-IP pinning, request
  bodies, timeouts, and response body limits. HTTP/3 has a real integration
  fixture, scheduled soak scenario, and benchmark suite with an independent
  quic-go client, multiplexed streams, and packet-loss comparison. Multipart uploads and automatic redirects match HTTP/1.1;
  WASM hosts are not supported on this transport.
