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

- **HTTP/3 gzip**: `version: http3` now requests and transparently decompresses
  gzip responses just like HTTP/1.1 and HTTP/2.
- **TPC-A/B retries lock contention**: `std/db-tpcab@v1` retries a
  transaction that failed on lock contention (SQLite `BUSY`/`LOCKED`, Postgres
  serialization/deadlock, MySQL deadlock) up to `max_retries` (default 3, like
  `pgbench --max-tries`) and reports `db_tpcab_retries`. Concurrent SQLite
  writers no longer fail transactions when the busy handler starves one.
- **Faster HTTP/2**: `version: http2` and `http2-prior` now run on a native
  HTTP/2 client (no reqwest/tower layers on the hot path; static steps resend
  a pre-assembled request), and every VU holds its own HTTP/2 connection per
  origin on the default `per-vu` pool instead of several VUs sharing one per
  core — the connection model of a real client, and of h2load / oha.
  `pool: shared` keeps the old multiplexed behaviour. HTTP/2 and HTTP/3 client
  lookups no longer take a process-wide lock per request, and VU exit now
  closes `pool: dedicated` HTTP/3 connections that used to stay open. No YAML
  changes.
- **Response bodies are skipped when nothing reads them**: a step whose
  `check:` looks only at `status` / `duration_ms_lt` (and has no `outputs:`,
  no `__last__` reader, no `http_debug`) now reads the body off the socket
  without keeping, decoding or copying it — like k6's `discardResponseBodies`,
  but automatic. Checks also stop cloning the response they inspect and, with
  `--quiet`, stop formatting passing-check lines that were thrown away.
  Set `keep_response_body: true` in the config, or run with
  `--keep-response-body`, to keep full responses while debugging.

- **Local control-plane workspace**: `perfscale serve` now mirrors the
  Controlplane information architecture with Machines, Configurations, Tests,
  Runs & Logs, Metrics, Settings, and a Resource Hub. The Tests workspace
  includes scenario CRUD, synchronized Code/Visual editing, load settings, and
  local execution for native YAML, k6, JMeter, and Locust. Scenarios, settings,
  run artifacts, and logs persist under `--data-dir`. A `.env` file in the
  serve working directory is imported into Configurations → Environment
  Variables without overwriting existing values; sensitive keys default to
  masked. Tests use bundled Monaco with snippets, real YAML/script files on
  disk, and a run dialog with live logs. Runs & Logs includes system activity,
  Settings includes MCP configuration, and Configurations supports clear
  Visual/YAML tabs in light and dark themes. Configuration dialogs have opaque
  themed backdrops and bounded scrolling; test-specific building blocks,
  synchronous Monaco completion, and an environment-variable reference panel
  are included.
