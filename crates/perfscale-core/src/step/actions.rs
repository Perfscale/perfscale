//! Built-in action implementations — the dispatch layer of the native engine.
//!
//! # Role in the pipeline
//!
//! The runner (`step::runner`) calls [`execute_action`] once per step, after
//! the context (`step::context`) has interpolated `${{ … }}` placeholders in
//! the step's `with` parameters. This module matches the step's `use` id
//! against the built-ins below and runs the implementation, returning an
//! [`ActionOutput`]: a JSON value stored under the step's `outputs:` name,
//! log lines, a success flag, and an optional HTTP timing sample that the
//! runner folds into the run metrics.
//!
//! The protocol families with *live* connections (`std/ws-connect`,
//! `std/grpc-connect`, `std/db-connect` and their per-step companions) are
//! thin dispatch targets here; the implementations live in `step::ws`,
//! `step::grpc`, and `step::db`. A connect step parks its handle in
//! `step::resources` (registries from the `perfscale-connection` crate) and
//! returns a JSON Connection ID (`"ws-1"`, …); later steps reference the
//! handle by that id, and the runner drains whatever is still parked at the
//! end of each iteration.
//!
//! # Built-in actions
//!
//! | Action ID        | What it does                                     |
//! |------------------|--------------------------------------------------|
//! | `std/http@v1`    | HTTP request (any method) with timing            |
//! | `std/graphql@v1` | GraphQL query/mutation over HTTP, schema-validated |
//! | `std/tcp@v1`     | Raw TCP connect / send / receive with timing     |
//! | `std/udp@v1`     | Raw UDP send / receive with timing               |
//! | `std/tcp-connect@v1` / `std/udp-connect@v1` | Park a persistent raw socket |
//! | `std/tcp-send@v1` / `std/tcp-exchange@v1` / `std/tcp-recv@v1` / `std/tcp-close@v1` | Exchange on a live TCP socket |
//! | `std/udp-send@v1` / `std/udp-exchange@v1` / `std/udp-recv@v1` / `std/udp-close@v1` | Exchange on a live UDP socket |
//! | `std/pubsub@v1`  | Pub/sub publish + subscribe with e2e latency (drivers: memory, nats) |
//! | `std/llm@v1`     | LLM chat completion (openai/anthropic/generic) with TTFT + tokens/sec |
//! | `std/ws@v1`      | WebSocket one-shot session (connect→msgs→close)  |
//! | `std/ws-connect@v1` | Open a live WebSocket, returns its id         |
//! | `std/ws-send@v1`    | Send message(s) on a live WebSocket           |
//! | `std/ws-recv@v1`    | Read from a live WebSocket until a rule       |
//! | `std/ws-ping@v1`    | Ping→pong round trip on a live WebSocket      |
//! | `std/ws-close@v1`   | Gracefully close a live WebSocket             |
//! | `std/grpc@v1`       | One-shot gRPC unary call (connect→call→close) |
//! | `std/grpc-connect@v1` | Open a live gRPC channel + schema, returns id |
//! | `std/grpc-call@v1`    | Unary call on a live gRPC channel             |
//! | `std/grpc-stream-open@v1` | Start a streaming call on a channel       |
//! | `std/grpc-stream-send@v1` | Send message(s) on an open gRPC stream    |
//! | `std/grpc-stream-recv@v1` | Read from an open gRPC stream             |
//! | `std/grpc-stream-close@v1`| Half-close + drain an open gRPC stream    |
//! | `std/db-connect@v1` | Open a DB pool (or per-query profile), returns id |
//! | `std/db-query@v1`   | Run a parameterized query on a parked connection |
//! | `std/db-tx-begin@v1` / `std/db-tx-commit@v1` / `std/db-tx-rollback@v1` | Transaction on a persistent DB connection |
//! | `std/db-close@v1`   | Close a parked DB connection                   |
//! | `std/db-tpcab-init@v1` | Initialize the TPC-A/B schema and data      |
//! | `std/db-tpcab@v1`   | Run one atomic TPC-A/B transaction              |
//! | `std/check@v1`   | Assert properties of a previous step output      |
//! | `std/sleep@v1`   | Wait N milliseconds                              |
//! | `std/log@v1`     | Emit a log line                                  |
//! | `std/file-read@v1`  | Read a file (process-wide cached)            |
//! | `std/read-json@v1`  | Read and parse a JSON file (process-wide cached) |
//! | `std/file-write@v1` | Write content to a file                      |
//! | `std/child_process@v1` | Spawn a managed OS process (restart, readiness gate, output capture) |
//! | `std/kill_process@v1`  | Signal/stop a managed process by registry name or raw pid |
//! | `std/thresholds@v1` | Run-level SLO gates over collected metrics (for `after:` blocks) |
//! | `std/set_shared_variable@v1` | Atomic set/increment/append on a shared variable (drivers: memory) |
//! | `std/get_shared_variable@v1` | Atomic get/pop on a shared variable, with `wait_for` blocking reads |
//!
//! # Extending with custom actions
//!
//! Downstream crates (e.g. proprietary `pro/*` actions such as `pro/fix@v1`)
//! can plug in their own actions without living in this OSS crate by
//! implementing [`ActionHandler`] and calling [`register_action`] once at
//! process start. Registered handlers are consulted only when no built-in
//! `std/*` action matches, so built-ins never pay a lookup.

#[cfg(not(target_arch = "wasm32"))]
use crate::rt::Instant;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use crate::rt::time::Duration;
use serde_json::{json, Value};

use super::json_path;
use crate::step::context::Context;

// ---------------------------------------------------------------------------
// Output types
// ---------------------------------------------------------------------------

/// Result of executing one action.
#[derive(Debug, Clone)]
pub struct ActionOutput {
    /// JSON value stored in the context under the step's `outputs` name.
    pub value: Value,
    /// Log lines emitted by this action.
    pub logs: Vec<(LogTag, String)>,
    /// Whether this step is considered successful.
    pub success: bool,
    /// HTTP timing (for the HTTP-based actions: `std/http@v1`, `std/graphql@v1`).
    pub http_sample: Option<HttpSample>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogTag {
    Out, // "[out]" → stdout
    Err, // "[err]" → stderr
    Sys, // "[sys]" → system
    /// `std/log@v1` output → stdout. Unlike `Out` (per-request lines,
    /// passing checks) it is printed even in quiet mode — the user asked
    /// for it.
    User,
}

/// Raw timing from one HTTP request.
///
/// Sub-millisecond precision matters here: against a fast local/loopback
/// target, most requests complete in well under 1ms — truncating to whole
/// milliseconds would round essentially every sample down to 0 and flatten
/// every percentile to "0.00ms".
#[derive(Debug, Clone)]
pub struct HttpSample {
    pub duration_ms: f64,
    pub status: u16,
    pub failed: bool,
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// True when any string leaf contains a `${{ ... }}` placeholder. Keys are
/// never interpolated, so only values are scanned.
pub(crate) fn has_placeholder(v: &Value) -> bool {
    match v {
        Value::String(s) => crate::generate::find_placeholder_open(s).is_some(),
        Value::Object(m) => m.values().any(has_placeholder),
        Value::Array(a) => a.iter().any(has_placeholder),
        _ => false,
    }
}

/// Why an action family can't run on wasm32 — `None` when it can. The wasm
/// host (WebContainers, Node, browsers) exposes `fetch` and timers, not raw
/// sockets, subprocesses or native database/gRPC/NATS clients.
#[cfg(target_arch = "wasm32")]
fn wasm_unavailable(action_id: &str) -> Option<&'static str> {
    let id = action_id.strip_prefix("std/").unwrap_or(action_id);
    let id = id.split('@').next().unwrap_or(id);
    Some(match id {
        "tcp" | "udp" | "tcp-connect" | "tcp-send" | "tcp-exchange" | "tcp-recv" | "tcp-close"
        | "udp-connect" | "udp-send" | "udp-exchange" | "udp-recv" | "udp-close" => {
            "the host exposes no raw sockets"
        }
        "pubsub" => "the NATS client needs raw TCP sockets",
        "grpc" | "grpc-connect" | "grpc-call" | "grpc-stream-open" | "grpc-stream-send"
        | "grpc-stream-recv" | "grpc-stream-close" => "gRPC needs HTTP/2 over raw TCP",
        "db-connect" | "db-query" | "db-tx-begin" | "db-tx-commit" | "db-tx-rollback"
        | "db-close" | "db-tpcab-init" | "db-tpcab" => "the SQL drivers need raw TCP sockets",
        "child_process" | "kill_process" => "the host has no subprocesses",
        _ => return None,
    })
}

/// Execute a step action by its ID, with interpolation already resolved.
pub async fn execute_action(
    action_id: &str,
    params: &Value,
    ctx: &Context,
    step_name: &str,
) -> ActionOutput {
    // Interpolation deep-clones the whole params tree; most steps have no
    // placeholders, and this runs once per step per iteration — a cheap
    // borrow-only scan skips the clone on the hot path. Strict mode: a
    // missing `${{ env.NAME }}` fails the step instead of silently
    // substituting an empty string (an empty api_key is a confusing 401).
    #[cfg(target_arch = "wasm32")]
    if let Some(why) = wasm_unavailable(action_id) {
        return err(
            step_name,
            &format!("`{action_id}` is not available in the wasm build: {why}"),
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    let is_db_query = matches!(action_id, "std/db-query@v1" | "db-query");
    #[cfg(target_arch = "wasm32")]
    let is_db_query = false;
    let resolved: std::borrow::Cow<'_, Value> = if is_db_query {
        #[cfg(not(target_arch = "wasm32"))]
        // db-query interpolates everything EXCEPT the SQL text itself — the
        // query is bound via `params`, never string-interpolated.
        match super::db::interpolate_query_params(params, ctx) {
            Ok(v) => v,
            Err(msg) => return err(step_name, &msg),
        }
        #[cfg(target_arch = "wasm32")]
        unreachable!()
    } else if has_placeholder(params) {
        match ctx.try_interpolate_value(params) {
            Ok(v) => std::borrow::Cow::Owned(v),
            Err(msg) => return err(step_name, &msg),
        }
    } else {
        std::borrow::Cow::Borrowed(params)
    };

    match action_id {
        "std/http@v1" | "http" => super::http::http_action(&resolved, step_name, ctx).await,
        "std/graphql@v1" | "graphql" => {
            super::graphql::graphql_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/tcp@v1" | "tcp" => tcp_action(&resolved, step_name, ctx).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/udp@v1" | "udp" => udp_action(&resolved, step_name, ctx).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/tcp-connect@v1" | "tcp-connect" => {
            super::raw::tcp_connect(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/tcp-send@v1" | "tcp-send" => super::raw::tcp_send(&resolved, ctx, step_name).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/tcp-exchange@v1" | "tcp-exchange" => {
            super::raw::tcp_exchange(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/tcp-recv@v1" | "tcp-recv" => super::raw::tcp_recv(&resolved, ctx, step_name).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/tcp-close@v1" | "tcp-close" => super::raw::close(&resolved, ctx, step_name, "TCP"),
        #[cfg(not(target_arch = "wasm32"))]
        "std/udp-connect@v1" | "udp-connect" => {
            super::raw::udp_connect(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/udp-send@v1" | "udp-send" => super::raw::udp_send(&resolved, ctx, step_name).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/udp-exchange@v1" | "udp-exchange" => {
            super::raw::udp_exchange(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/udp-recv@v1" | "udp-recv" => super::raw::udp_recv(&resolved, ctx, step_name).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/udp-close@v1" | "udp-close" => super::raw::close(&resolved, ctx, step_name, "UDP"),
        #[cfg(not(target_arch = "wasm32"))]
        "std/pubsub@v1" | "pubsub" => super::pubsub::pubsub_action(&resolved, step_name, ctx).await,
        "std/llm@v1" | "llm" => super::llm::llm_action(&resolved, ctx, step_name).await,
        "std/ws@v1" | "ws" => super::ws::ws_session_action(&resolved, ctx, step_name).await,
        "std/ws-connect@v1" | "ws-connect" => {
            super::ws::ws_connect_action(&resolved, ctx, step_name).await
        }
        "std/ws-send@v1" | "ws-send" => super::ws::ws_send_action(&resolved, ctx, step_name).await,
        "std/ws-recv@v1" | "ws-recv" => super::ws::ws_recv_action(&resolved, ctx, step_name).await,
        "std/ws-ping@v1" | "ws-ping" => super::ws::ws_ping_action(&resolved, ctx, step_name).await,
        "std/ws-close@v1" | "ws-close" => {
            super::ws::ws_close_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/grpc@v1" | "grpc" => super::grpc::grpc_unary_action(&resolved, ctx, step_name).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/grpc-connect@v1" | "grpc-connect" => {
            super::grpc::grpc_connect_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/grpc-call@v1" | "grpc-call" => {
            super::grpc::grpc_call_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/grpc-stream-open@v1" | "grpc-stream-open" => {
            super::grpc::grpc_stream_open_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/grpc-stream-send@v1" | "grpc-stream-send" => {
            super::grpc::grpc_stream_send_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/grpc-stream-recv@v1" | "grpc-stream-recv" => {
            super::grpc::grpc_stream_recv_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/grpc-stream-close@v1" | "grpc-stream-close" => {
            super::grpc::grpc_stream_close_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-connect@v1" | "db-connect" => {
            super::db::db_connect_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-query@v1" | "db-query" => {
            super::db::db_query_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-tx-begin@v1" | "db-tx-begin" => {
            super::db::db_tx_begin_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-tx-commit@v1" | "db-tx-commit" => {
            super::db::db_tx_commit_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-tx-rollback@v1" | "db-tx-rollback" => {
            super::db::db_tx_rollback_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-close@v1" | "db-close" => {
            super::db::db_close_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-tpcab-init@v1" | "db-tpcab-init" => {
            super::db::tpc::tpcab_init_action(&resolved, ctx, step_name).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/db-tpcab@v1" | "db-tpcab" => {
            super::db::tpc::tpcab_action(&resolved, ctx, step_name).await
        }
        "std/check@v1" | "check" => check_action(&resolved, ctx, step_name),
        "std/random@v1" | "random" => random_action(&resolved, step_name, ctx),
        "std/sleep@v1" | "sleep" => sleep_action(&resolved, step_name, ctx).await,
        "std/log@v1" | "log" => log_action(&resolved, step_name),
        "std/file-read@v1" | "file-read" => file_read_action(&resolved, step_name, ctx).await,
        "std/read-json@v1" | "read-json" => read_json_action(&resolved, step_name, ctx).await,
        "std/pick@v1" | "pick" => pick_action(&resolved, step_name, ctx).await,
        "std/file-write@v1" | "file-write" => file_write_action(&resolved, step_name, ctx).await,
        #[cfg(not(target_arch = "wasm32"))]
        "std/child_process@v1" | "child_process" => {
            child_process_action(&resolved, step_name, ctx).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        "std/kill_process@v1" | "kill_process" => {
            kill_process_action(&resolved, step_name, ctx).await
        }
        "std/thresholds@v1" | "thresholds" => {
            super::thresholds::thresholds_action(&resolved, ctx, step_name)
        }
        "std/set_shared_variable@v1" | "set_shared_variable" => {
            super::shared_variable::set_shared_variable_action(&resolved, step_name).await
        }
        "std/get_shared_variable@v1" | "get_shared_variable" => {
            super::shared_variable::get_shared_variable_action(&resolved, step_name).await
        }
        unknown if unknown.starts_with("lib/") => {
            // RFC 009 custom SDK steps — resolved BEFORE registered (pro)
            // handlers so a handler can never shadow the user namespace.
            super::libstep::execute_lib_step(unknown, &resolved, ctx, step_name)
        }
        unknown => {
            // No built-in match — hand off to a downstream-registered handler
            // (proprietary `pro/*` actions live outside this OSS crate). The
            // Arc is cloned out before the lock is released so no guard is held
            // across the handler's `.await`.
            let handler = {
                let reg = action_registry().read().unwrap();
                reg.iter().find(|h| h.matches(unknown)).cloned()
            };
            match handler {
                Some(h) => h.call(unknown, &resolved, ctx, step_name).await,
                None => ActionOutput {
                    value: Value::Null,
                    logs: vec![(
                        LogTag::Err,
                        format!(
                            "{step_name}: unknown action '{unknown}' — expected std/*, a registered pro/* handler, or lib/<alias>/<step>"
                        ),
                    )],
                    success: false,
                    http_sample: None,
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Extension registry — pluggable custom actions
// ---------------------------------------------------------------------------

/// Boxed future returned by a registered [`ActionHandler`].
pub type ActionFuture<'a> = Pin<Box<dyn Future<Output = ActionOutput> + Send + 'a>>;

/// A pluggable action implementation supplied by a downstream crate.
///
/// Perfscale is open source; higher-tier actions (e.g. the proprietary FIX
/// protocol action `pro/fix@v1`) live in closed crates and register
/// themselves here at process start via [`register_action`]. Handlers are
/// only consulted for action IDs no built-in `std/*` action matches.
pub trait ActionHandler: Send + Sync {
    /// True when this handler serves `action_id` (e.g. `"pro/fix@v1"`).
    fn matches(&self, action_id: &str) -> bool;

    /// Execute the action. `params` already has `${{ }}` interpolation applied.
    fn call<'a>(
        &'a self,
        action_id: &'a str,
        params: &'a Value,
        ctx: &'a Context,
        step_name: &'a str,
    ) -> ActionFuture<'a>;
}

fn action_registry() -> &'static RwLock<Vec<Arc<dyn ActionHandler>>> {
    static REGISTRY: OnceLock<RwLock<Vec<Arc<dyn ActionHandler>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(Vec::new()))
}

/// Register a custom [`ActionHandler`]. Handlers are consulted in registration
/// order. Typically called once at startup (e.g. a paid agent build enabling
/// `pro/fix@v1`); registering the same action twice just shadows the later one.
///
/// Panics when the handler claims the reserved `lib/` namespace (RFC 009):
/// that namespace belongs to user-declared WASM steps, dispatched before any
/// registered handler. Registration is startup code; a startup lie is worse
/// than a startup crash.
pub fn register_action(handler: Arc<dyn ActionHandler>) {
    for probe in ["lib/", "lib/x/y"] {
        assert!(
            !handler.matches(probe),
            "a registered action handler must not match the reserved `lib/` namespace (RFC 009) — \
             lib/<alias>/<step> belongs to user-declared WASM libraries and is dispatched before \
             registered handlers"
        );
    }
    action_registry().write().unwrap().push(handler);
}

/// Whether any registered [`ActionHandler`] serves `action_id`
/// (e.g. `"pro/webrtc-connect@v1"`). Used by capability gates: a config
/// feature backed by a pro module fails validation with a clear "module
/// required" error on builds that do not include it.
pub fn action_registered(action_id: &str) -> bool {
    action_registry()
        .read()
        .unwrap()
        .iter()
        .any(|h| h.matches(action_id))
}

// ---------------------------------------------------------------------------
// HTTP plumbing — `std/http@v1` and the transport shared by HTTP-based
// protocol families live in `step::http`. The re-exports below keep the
// historic `step::actions` paths working for the other families and the
// runner.
// ---------------------------------------------------------------------------

pub(crate) use super::http::{client_shard_count, error_chain};
// ---------------------------------------------------------------------------
// std/tcp@v1
// ---------------------------------------------------------------------------
//
// Raw TCP: open a connection, optionally send a payload, optionally read a
// response, and time the whole exchange. No protocol framing — this is the
// building block for probing arbitrary line/binary services (Redis, SMTP,
// custom gateways) under load.
//
// Parameters:
//   host / port  – target; alternatively `address: "host:port"`
//   send         – optional string payload to write after connecting; `${…}`
//                  generator tokens expand per execution
//   send_base64  – optional base64 payload (mutually exclusive with `send`);
//                  use for binary protocols (never expanded)
//   read         – optional bool (default: true when the target is expected to
//                  reply — i.e. whenever `expect` is set, otherwise false).
//                  When true, read one chunk of the response.
//   read_bytes   – optional cap on bytes to read, default 65536
//   expect       – optional substring the response must contain (implies read)
//   timeout      – optional ms for connect + exchange, default 10000
//
// Output:
//   { "connected": <bool>, "sent": <u64>, "received": <u64>,
//     "response": <string>, "duration_ms": <f64> }
//
// The `response` is UTF-8 lossy; binary services should assert on length via a
// later step rather than the string. Timing feeds the same latency histogram
// as HTTP (reported under `http_req_duration`), so percentiles are comparable
// across transports.

#[cfg(not(target_arch = "wasm32"))]
async fn tcp_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    let addr = match resolve_address(params) {
        Ok(a) => a,
        Err(msg) => return err(step_name, &msg),
    };
    let timeout_ms = params["timeout"].as_u64().unwrap_or(10_000);
    let payload = match resolve_payload(params, step_name, ctx) {
        Ok(p) => p,
        Err(out) => return out,
    };
    let expect = params["expect"].as_str();
    let want_read = params["read"].as_bool().unwrap_or(expect.is_some());
    let read_cap = params["read_bytes"].as_u64().unwrap_or(65536) as usize;

    let t0 = Instant::now();
    let exchange = crate::rt::time::timeout(Duration::from_millis(timeout_ms), async {
        let mut stream = TcpStream::connect(&addr).await?;
        let mut sent = 0u64;
        if let Some(bytes) = &payload {
            stream.write_all(bytes).await?;
            stream.flush().await?;
            sent = bytes.len() as u64;
        }
        let mut buf = Vec::new();
        if want_read {
            let mut chunk = vec![0u8; read_cap.min(65536)];
            let n = stream.read(&mut chunk).await?;
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok::<_, std::io::Error>((sent, buf))
    })
    .await;

    let duration_ms = t0.elapsed().as_secs_f64() * 1000.0;

    match exchange {
        Ok(Ok((sent, buf))) => {
            let response = String::from_utf8_lossy(&buf).into_owned();
            let received = buf.len() as u64;
            let matched = expect.map(|e| response.contains(e));
            let failed = matched == Some(false);
            let mut logs = vec![(
                if failed { LogTag::Err } else { LogTag::Out },
                format!(
                    "TCP {addr} → connected, sent {sent}B, recv {received}B ({duration_ms:.2}ms)"
                ),
            )];
            if failed {
                logs.push((
                    LogTag::Err,
                    format!("TCP {addr}: response did not contain {:?}", expect.unwrap()),
                ));
            }
            ActionOutput {
                value: json!({
                    "connected": true,
                    "sent": sent,
                    "received": received,
                    "response": response,
                    "duration_ms": duration_ms,
                }),
                logs,
                success: !failed,
                http_sample: Some(HttpSample {
                    duration_ms,
                    status: 0,
                    failed,
                }),
            }
        }
        Ok(Err(e)) => tcp_udp_err("TCP", &addr, &error_chain(&e), duration_ms),
        Err(_) => tcp_udp_err(
            "TCP",
            &addr,
            &format!("TIMEOUT after {duration_ms:.2}ms"),
            duration_ms,
        ),
    }
}

// ---------------------------------------------------------------------------
// std/udp@v1
// ---------------------------------------------------------------------------
//
// Raw UDP: bind an ephemeral local socket, send a datagram to the target, and
// optionally wait for a reply. Round-trip latency is measured from send to the
// reply datagram (or just the send when no reply is expected).
//
// Parameters:
//   host / port  – target; alternatively `address: "host:port"`
//   send         – string payload (or `send_base64` for binary); required.
//                  `${…}` generator tokens expand per execution (`send_base64`
//                  is never expanded)
//   read         – optional bool: wait for a reply datagram
//                  (default: true when `expect` is set, otherwise false)
//   read_bytes   – optional cap on the reply size, default 65536
//   expect       – optional substring the reply must contain (implies read)
//   timeout      – optional ms for the exchange, default 10000
//
// Output:
//   { "sent": <u64>, "received": <u64>, "response": <string>,
//     "duration_ms": <f64> }
//
// UDP is connectionless: a "successful" send only means the datagram left the
// host. Set `read`/`expect` to actually validate a response.

#[cfg(not(target_arch = "wasm32"))]
async fn udp_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    use tokio::net::UdpSocket;

    let addr = match resolve_address(params) {
        Ok(a) => a,
        Err(msg) => return err(step_name, &msg),
    };
    let timeout_ms = params["timeout"].as_u64().unwrap_or(10_000);
    let payload = match resolve_payload(params, step_name, ctx) {
        Ok(Some(p)) => p,
        Ok(None) => return err(step_name, "'send' (or 'send_base64') is required for UDP"),
        Err(out) => return out,
    };
    let expect = params["expect"].as_str();
    let want_read = params["read"].as_bool().unwrap_or(expect.is_some());
    let read_cap = params["read_bytes"].as_u64().unwrap_or(65536) as usize;

    let t0 = Instant::now();
    let exchange = crate::rt::time::timeout(Duration::from_millis(timeout_ms), async {
        // ":0" lets the OS pick an ephemeral port on the matching family. UDP
        // over IPv4 targets binds 0.0.0.0; a v6 literal target would need a v6
        // bind, but host:port targets here are resolved by `connect`.
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket.connect(&addr).await?;
        socket.send(&payload).await?;
        let sent = payload.len() as u64;
        let mut buf = Vec::new();
        if want_read {
            let mut chunk = vec![0u8; read_cap.min(65536)];
            let n = socket.recv(&mut chunk).await?;
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok::<_, std::io::Error>((sent, buf))
    })
    .await;

    let duration_ms = t0.elapsed().as_secs_f64() * 1000.0;

    match exchange {
        Ok(Ok((sent, buf))) => {
            let response = String::from_utf8_lossy(&buf).into_owned();
            let received = buf.len() as u64;
            let matched = expect.map(|e| response.contains(e));
            let failed = matched == Some(false);
            let mut logs = vec![(
                if failed { LogTag::Err } else { LogTag::Out },
                format!("UDP {addr} → sent {sent}B, recv {received}B ({duration_ms:.2}ms)"),
            )];
            if failed {
                logs.push((
                    LogTag::Err,
                    format!("UDP {addr}: reply did not contain {:?}", expect.unwrap()),
                ));
            }
            ActionOutput {
                value: json!({
                    "sent": sent,
                    "received": received,
                    "response": response,
                    "duration_ms": duration_ms,
                }),
                logs,
                success: !failed,
                http_sample: Some(HttpSample {
                    duration_ms,
                    status: 0,
                    failed,
                }),
            }
        }
        Ok(Err(e)) => tcp_udp_err("UDP", &addr, &error_chain(&e), duration_ms),
        Err(_) => tcp_udp_err(
            "UDP",
            &addr,
            &format!("TIMEOUT after {duration_ms:.2}ms"),
            duration_ms,
        ),
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Build a `host:port` string from either an `address` param or separate
/// `host` + `port` params.
pub(crate) fn resolve_address(params: &Value) -> Result<String, String> {
    if let Some(addr) = params["address"].as_str() {
        return Ok(addr.to_string());
    }
    let host = params["host"]
        .as_str()
        .ok_or_else(|| "'host' (with 'port') or 'address' is required".to_string())?;
    let port = params["port"]
        .as_u64()
        .ok_or_else(|| "'port' is required (a number)".to_string())?;
    Ok(format!("{host}:{port}"))
}

#[cfg(not(target_arch = "wasm32"))]
/// Resolve an outbound payload from `send` (text) or `send_base64` (binary).
/// Returns `Ok(None)` when neither is present. The two are mutually exclusive.
/// `${…}` generator tokens in the text `send` expand per execution (an
/// expansion error fails the step); `send_base64` is binary by contract and
/// never expanded.
pub(crate) fn resolve_payload(
    params: &Value,
    step_name: &str,
    ctx: &Context,
) -> Result<Option<Vec<u8>>, ActionOutput> {
    let text = params["send"].as_str();
    let b64 = params["send_base64"].as_str();
    match (text, b64) {
        (Some(_), Some(_)) => Err(err(
            step_name,
            "'send' and 'send_base64' are mutually exclusive",
        )),
        (Some(s), None) => match ctx.token_expander().expand(s) {
            Ok(expanded) => Ok(Some(expanded.into_bytes())),
            Err(msg) => Err(err(step_name, &msg)),
        },
        (None, Some(b)) => {
            use base64::Engine as _;
            match base64::engine::general_purpose::STANDARD.decode(b) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) => Err(err(
                    step_name,
                    &format!("invalid base64 in 'send_base64': {e}"),
                )),
            }
        }
        (None, None) => Ok(None),
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Shared error shape for the raw transport actions: a failed sample so the
/// error still counts toward the failure rate, plus a single stderr line.
pub(crate) fn tcp_udp_err(proto: &str, addr: &str, detail: &str, duration_ms: f64) -> ActionOutput {
    ActionOutput {
        value: json!({ "connected": false, "error": detail, "duration_ms": duration_ms }),
        logs: vec![(LogTag::Err, format!("{proto} {addr} → ERROR: {detail}"))],
        success: false,
        http_sample: Some(HttpSample {
            duration_ms,
            status: 0,
            failed: true,
        }),
    }
}

// ---------------------------------------------------------------------------
// std/check@v1
// ---------------------------------------------------------------------------
//
// Parameters (the check object itself):
//   on            – variable to check (optional; defaults to "__last__").
//                   Dots descend into the value: `on: got.messages.0`
//                   addresses one message by position (an Indexed assert).
//   status        – HTTP status must equal this value
//   duration_ms_lt – duration_ms must be strictly less than this value
//   body_contains  – response body must contain this string
//
// Message asserts — over the `messages` list that message-exchanging actions
// (std/ws@v1, std/ws-recv@v1, pro/fix@v1) expose in their output. All use the
// ANY quantifier: at least one message must match, because streams carry
// noise (heartbeats, unrelated events). When `on` addresses a single message
// (or a non-message output), that value alone is the candidate set.
//   message_contains   – some message's text form contains this substring
//   message_matches    – some message JSON-subset-matches this object
//                        (objects — e.g. FIX tag maps — match directly;
//                        strings are parsed as JSON first)
//   messages_count_gte – the messages list has at least N entries

fn check_action(params: &Value, ctx: &Context, step_name: &str) -> ActionOutput {
    let on_var = params.get("on").and_then(|v| v.as_str());
    let target = on_var
        .and_then(|path| resolve_check_target(ctx, path))
        .or_else(|| ctx.vars.get("__last__").map(|v| (**v).clone()))
        .unwrap_or(Value::Null);

    let mut all_pass = true;
    let mut logs = Vec::new();

    for (key, expected) in params.as_object().into_iter().flatten() {
        if key == "on" {
            continue;
        }

        let (pass, detail) = match key.as_str() {
            "status" => {
                let got = target["status"].as_u64().unwrap_or(0);
                let want = expected.as_u64().unwrap_or(0);
                let ok = got == want;
                (
                    ok,
                    format!(
                        "status=={want} → {} (got {got})",
                        if ok { "PASS" } else { "FAIL" }
                    ),
                )
            }
            "duration_ms_lt" => {
                let got = target["duration_ms"].as_f64().unwrap_or(f64::MAX);
                let want = expected.as_f64().unwrap_or(0.0);
                let ok = got < want;
                (
                    ok,
                    format!(
                        "duration<{want}ms → {} ({got:.2}ms)",
                        if ok { "PASS" } else { "FAIL" }
                    ),
                )
            }
            "body_contains" => {
                let body = target["body"].as_str().unwrap_or("");
                let want = expected.as_str().unwrap_or("");
                let ok = body.contains(want);
                (
                    ok,
                    format!(
                        "body contains {:?} → {}",
                        want,
                        if ok { "PASS" } else { "FAIL" }
                    ),
                )
            }
            "message_contains" => {
                let want = expected.as_str().unwrap_or("");
                let ok = message_candidates(&target)
                    .iter()
                    .any(|m| message_text(m).contains(want));
                (
                    ok,
                    format!(
                        "some message contains {:?} → {}",
                        want,
                        if ok { "PASS" } else { "FAIL" }
                    ),
                )
            }
            "message_matches" => {
                let ok = message_candidates(&target)
                    .iter()
                    .any(|m| message_json_matches(expected, m));
                (
                    ok,
                    format!(
                        "some message matches {expected} → {}",
                        if ok { "PASS" } else { "FAIL" }
                    ),
                )
            }
            "messages_count_gte" => {
                let got = message_candidates(&target).len() as u64;
                let want = expected.as_u64().unwrap_or(u64::MAX);
                let ok = got >= want;
                (
                    ok,
                    format!(
                        "messages count>={want} → {} (got {got})",
                        if ok { "PASS" } else { "FAIL" }
                    ),
                )
            }
            other => (false, format!("unknown check type '{other}'")),
        };

        all_pass &= pass;
        logs.push((
            if pass { LogTag::Out } else { LogTag::Err },
            format!("[check] {step_name}: {detail}"),
        ));
    }

    ActionOutput {
        value: json!({ "passed": all_pass }),
        logs,
        success: all_pass,
        http_sample: None,
    }
}

/// Resolve the `on:` path — a variable name, optionally descending into the
/// stored value one JSON level per `.` (array indices included), so
/// `on: got.messages.0` checks a single message.
fn resolve_check_target(ctx: &Context, path: &str) -> Option<Value> {
    let mut segments = path.split('.');
    let mut current = ctx.vars.get(segments.next()?).map(|v| &**v)?;
    for seg in segments {
        current = match current {
            Value::Array(a) => a.get(seg.parse::<usize>().ok()?)?,
            other => other.get(seg)?,
        };
    }
    Some(current.clone())
}

/// The messages a message-assert quantifies over: the target's `messages`
/// list, the target itself when it *is* a list, else the target alone (an
/// `on:`-addressed single message).
fn message_candidates(target: &Value) -> Vec<&Value> {
    match target.get("messages") {
        Some(Value::Array(a)) => a.iter().collect(),
        _ => match target {
            Value::Array(a) => a.iter().collect(),
            other => vec![other],
        },
    }
}

/// A message's text form: strings as-is (WS frames), objects/values as their
/// JSON rendering (FIX tag maps).
fn message_text(m: &Value) -> String {
    match m {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// JSON-subset match for one message: objects (FIX tag maps) match directly,
/// strings (WS text frames) are parsed as JSON first.
fn message_json_matches(pattern: &Value, m: &Value) -> bool {
    match m {
        Value::String(s) => serde_json::from_str::<Value>(s)
            .is_ok_and(|parsed| super::params::json_subset_match(pattern, &parsed)),
        other => super::params::json_subset_match(pattern, other),
    }
}

// ---------------------------------------------------------------------------
// std/file-read@v1
// ---------------------------------------------------------------------------
//
// Parameters:
//   path     – required, file to read
//   encoding – "text" (default; file must be valid UTF-8) or "base64"
//   query    – optional jq-style path (see step::json_path); the content is
//              parsed as JSON and the subvalue at the path becomes the whole
//              step output. `?` on a segment turns a miss into null.
//
// Output:
//   { "content": <string>, "size": <u64>, "path": <string> }
//   — or, with `query`, the extracted JSON subvalue directly.
//
// Content is cached process-wide, keyed by (path, encoding) and validated
// against the file's (mtime, len) on every access: the first iteration pays
// the disk read, subsequent iterations across all VUs hit RAM, and a file
// edited between runs of a long-lived agent is picked up via a cheap stat.
//
// File access is fail-closed: the run must opt in via
// `RunConfig::allow_file_actions`, and when `RunConfig::fs_root` is set the
// path must stay under it (see [`confine_fs_path`]).

/// Gate and confine a filesystem path for the file actions (`std/file-*@v1`)
/// and multipart `file` parts.
///
/// Fail-closed: returns `Err` unless the run opted in via
/// `Context::allow_file_actions`. When `Context::fs_root` is set, the
/// canonicalized path must stay under the canonicalized root, rejecting
/// `../` escapes and symlink hops out of the sandbox. Write targets may not
/// exist yet, so their parent directory is canonicalized instead (`for_write`).
///
/// Returns the path to actually use: canonicalized when confined, the
/// original path untouched otherwise (no behaviour change for unconfined
/// runs).
pub(crate) fn confine_fs_path(
    ctx: &Context,
    path: &str,
    for_write: bool,
) -> Result<std::path::PathBuf, String> {
    super::json_doc::confine_fs(
        ctx.allow_file_actions,
        ctx.fs_root.as_deref(),
        path,
        for_write,
    )
}

/// Actual disk reads performed by `std/file-read@v1` — observable cache behaviour
/// for tests; costs one relaxed increment per miss.
static FILE_DISK_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

type FileCacheKey = (String, String); // (path, encoding)
type FileCacheEntry = (Option<crate::rt::SystemTime>, u64, std::sync::Arc<String>);

fn file_cache() -> &'static std::sync::Mutex<std::collections::HashMap<FileCacheKey, FileCacheEntry>>
{
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<FileCacheKey, FileCacheEntry>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

async fn file_read_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    let Some(path) = params["path"].as_str() else {
        return err(step_name, "'path' is required");
    };
    let encoding = params["encoding"].as_str().unwrap_or("text");
    if !matches!(encoding, "text" | "base64") {
        return err(
            step_name,
            &format!("invalid encoding '{encoding}' — use \"text\" or \"base64\""),
        );
    }
    let path = match confine_fs_path(ctx, path, false) {
        Ok(p) => p,
        Err(msg) => return err(step_name, &msg),
    };

    let meta = match crate::rt::fs::metadata(&path).await {
        Ok(m) => m,
        Err(e) => {
            return err(
                step_name,
                &format!("cannot read file '{}': {e}", path.display()),
            );
        }
    };
    let (mtime, len) = (meta.modified().ok(), meta.len());
    let key = (path.to_string_lossy().into_owned(), encoding.to_owned());

    // Never hold the lock across an await: check-release, read, insert.
    let cached = {
        let cache = file_cache().lock().unwrap();
        cache.get(&key).and_then(|(m, l, content)| {
            (*m == mtime && *l == len).then(|| std::sync::Arc::clone(content))
        })
    };

    let content = match cached {
        Some(c) => c,
        None => {
            FILE_DISK_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let bytes = match crate::rt::fs::read(&path).await {
                Ok(b) => b,
                Err(e) => {
                    return err(
                        step_name,
                        &format!("cannot read file '{}': {e}", path.display()),
                    );
                }
            };
            let encoded = match encoding {
                "base64" => {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD.encode(&bytes)
                }
                _ => match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(_) => {
                        return err(
                            step_name,
                            &format!(
                                "file '{}' is not valid UTF-8 — use `encoding: base64` for binary content",
                                path.display()
                            ),
                        );
                    }
                },
            };
            let arc = std::sync::Arc::new(encoded);
            file_cache()
                .lock()
                .unwrap()
                .insert(key, (mtime, len, std::sync::Arc::clone(&arc)));
            arc
        }
    };

    if let Some(query) = params["query"].as_str().filter(|q| !q.is_empty()) {
        let segments = match json_path::parse(query) {
            Ok(s) => s,
            Err(msg) => return err(step_name, &msg),
        };
        let parsed: Value = match serde_json::from_str(content.as_str()) {
            Ok(v) => v,
            Err(e) => {
                return err(
                    step_name,
                    &format!("file '{}' is not valid JSON: {e}", path.display()),
                );
            }
        };
        return match json_path::get(&parsed, &segments) {
            Ok(Some(v)) => ActionOutput {
                value: v.clone(),
                logs: Vec::new(),
                success: true,
                http_sample: None,
            },
            // A tolerant (`?`) segment missed → null output, still a success.
            Ok(None) => ActionOutput {
                value: Value::Null,
                logs: Vec::new(),
                success: true,
                http_sample: None,
            },
            Err(msg) => err(step_name, &msg),
        };
    }

    ActionOutput {
        value: json!({ "content": content.as_str(), "size": len, "path": path.to_string_lossy() }),
        // No per-iteration log line: cache hits are the hot path and a line
        // per request would spam the stream (see the yaml quiet story).
        logs: Vec::new(),
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// std/random@v1
// ---------------------------------------------------------------------------
//
// Parameters: type = integer|float, min/max = numeric bounds. Integer output
// is inclusive on both ends; float output is in [min, max).
// Output: the generated number itself.

fn random_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    enum Range {
        Integer(i64, i64),
        Float(f64, f64),
    }

    let range = match params["type"].as_str() {
        Some("integer") => match (params["min"].as_i64(), params["max"].as_i64()) {
            (Some(min), Some(max)) if min <= max => Range::Integer(min, max),
            (Some(_), Some(_)) => {
                return err(step_name, "`min` must be less than or equal to `max`")
            }
            _ => return err(step_name, "`min` and `max` must be integers"),
        },
        Some("float") => match (params["min"].as_f64(), params["max"].as_f64()) {
            (Some(min), Some(max)) if min.is_finite() && max.is_finite() && min <= max => {
                Range::Float(min, max)
            }
            (Some(_), Some(_)) => {
                return err(step_name, "`min` must be less than or equal to `max`")
            }
            _ => return err(step_name, "`min` and `max` must be finite numbers"),
        },
        _ => return err(step_name, "`type` must be `integer` or `float`"),
    };
    let mut generator = match ctx.new_generator() {
        Ok(generator) => generator,
        Err(msg) => return err(step_name, &msg),
    };
    let value = match range {
        Range::Integer(min, max) => Value::from(generator.rand_range(min, max)),
        Range::Float(min, max) => {
            match serde_json::Number::from_f64(generator.rand_float(min, max)) {
                Some(number) => Value::Number(number),
                None => return err(step_name, "random result is not finite"),
            }
        }
    };
    ActionOutput {
        value,
        logs: Vec::new(),
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// std/pick@v1
// ---------------------------------------------------------------------------
//
// Parameters (one source):
//   from  – an array or object, or a string holding a JSON array/object
//           (`"${{ feed.body.posts }}"`)
//   file  – path to a JSON array/object file; uses the shared json_doc cache
//           (needs allow_file_actions)
//   index – optional integer (or string: `${{ __vu__ }}`); wraps modulo the
//           array length. Omitted → a uniformly random element.
//   index_offset – optional signed integer added to index before wrapping.
//   key   – for an object source: select the value at this key (string, or a
//           number canonicalised to its string form). Mutually exclusive with
//           index/index_offset, required unless `remap` is given.
//   remap – object of `source-field: destination-field` renames applied to
//           the picked value (or, for an object source without key, to the
//           object itself). Unmapped fields are kept; renamed sources are
//           removed. Missing sources, empty/non-string or duplicate
//           destinations, and destinations colliding with an unrenamed field
//           fail the step.
//
// Output: the picked value, with `remap` applied when provided.

async fn pick_file(path: &str, ctx: &Context) -> Result<std::sync::Arc<Value>, String> {
    let doc = super::json_doc::load_async(path, ctx).await?;
    if doc.is_array() || doc.is_object() {
        Ok(doc)
    } else {
        Err(format!("file '{path}' is not a JSON array or object"))
    }
}

fn apply_remap(obj: &Value, remap: &Value) -> Result<Value, String> {
    let Some(map) = remap.as_object() else {
        return Err("`remap` must be an object of `source: destination`".into());
    };
    let Some(obj) = obj.as_object() else {
        return Err("`remap` requires the picked value to be an object".into());
    };
    let mut renames: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (src, dst) in map {
        if !obj.contains_key(src) {
            return Err(format!("remap source '{src}' not found"));
        }
        let Some(dst) = dst.as_str().filter(|d| !d.is_empty()) else {
            return Err(format!(
                "remap destination for '{src}' must be a non-empty string"
            ));
        };
        if src == dst {
            continue;
        }
        if renames.values().any(|d| *d == dst) {
            return Err(format!("duplicate remap destination '{dst}'"));
        }
        renames.insert(src, dst);
    }
    // Check only after collecting every rename so swaps are independent of map
    // order. A no-op `source: source` stays in place and therefore collides
    // with another field renamed onto it.
    for dst in renames.values() {
        if obj.contains_key(*dst) && !renames.contains_key(*dst) {
            return Err(format!(
                "remap destination '{dst}' conflicts with an existing field"
            ));
        }
    }
    let mut out = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        out.insert(
            renames.get(k.as_str()).unwrap_or(&k.as_str()).to_string(),
            v.clone(),
        );
    }
    Ok(Value::Object(out))
}

async fn pick_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    let items: std::sync::Arc<Value> = match (&params["from"], params["file"].as_str()) {
        (Value::Null, Some(path)) => match pick_file(path, ctx).await {
            Ok(items) => items,
            Err(msg) => return err(step_name, &msg),
        },
        (v @ (Value::Array(_) | Value::Object(_)), None) => std::sync::Arc::new(v.clone()),
        (Value::String(s), None) => match serde_json::from_str::<Value>(s) {
            Ok(v @ (Value::Array(_) | Value::Object(_))) => std::sync::Arc::new(v),
            _ => return err(step_name, "`from` must be a JSON array or object"),
        },
        (Value::Null, None) => return err(step_name, "one of `from` or `file` is required"),
        (_, Some(_)) => return err(step_name, "`from` and `file` are mutually exclusive"),
        _ => return err(step_name, "`from` must be an array or object"),
    };
    let key = match &params["key"] {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        other => {
            return err(
                step_name,
                &format!("`key` must be a string or number, got {other}"),
            )
        }
    };
    if let Some(obj) = items.as_object() {
        if params["index"] != Value::Null || params["index_offset"] != Value::Null {
            return err(step_name, "`index`/`index_offset` require an array source");
        }
        let picked = match key {
            Some(key) => match obj.get(&key) {
                Some(v) => v.clone(),
                None => return err(step_name, &format!("key '{key}' not found")),
            },
            None => {
                if params["remap"] == Value::Null {
                    return err(step_name, "an object source requires `key` or `remap`");
                }
                (*items).clone()
            }
        };
        return finish_pick(picked, params, step_name);
    }
    if key.is_some() {
        return err(step_name, "`key` requires an object source");
    }
    let Some(items) = items.as_array() else {
        return err(step_name, "`from` must be an array or object");
    };
    if items.is_empty() {
        return err(step_name, "cannot pick from an empty array");
    }
    let index = match &params["index"] {
        Value::Null => {
            let token = format!("${{rand(0,{})}}", items.len() - 1);
            match ctx
                .token_expander()
                .expand(&token)
                .map(|s| s.parse::<u64>())
            {
                Ok(Ok(i)) => i,
                _ => return err(step_name, "random index generation failed"),
            }
        }
        Value::Number(n) if n.as_u64().is_some() => n.as_u64().unwrap_or_default(),
        Value::String(s) => match s.trim().parse::<u64>() {
            Ok(i) => i,
            Err(_) => {
                return err(
                    step_name,
                    &format!("`index` must be a non-negative integer, got {s:?}"),
                )
            }
        },
        other => {
            return err(
                step_name,
                &format!("`index` must be a non-negative integer, got {other}"),
            )
        }
    };
    let offset = match &params["index_offset"] {
        Value::Null => 0,
        Value::Number(n) if n.as_i64().is_some() => n.as_i64().unwrap_or_default(),
        Value::String(s) => match s.trim().parse::<i64>() {
            Ok(offset) => offset,
            Err(_) => {
                return err(
                    step_name,
                    &format!("`index_offset` must be an integer, got {s:?}"),
                )
            }
        },
        other => {
            return err(
                step_name,
                &format!("`index_offset` must be an integer, got {other}"),
            )
        }
    };
    let adjusted =
        (i128::from(index) + i128::from(offset)).rem_euclid(items.len() as i128) as usize;
    finish_pick(items[adjusted].clone(), params, step_name)
}

fn finish_pick(picked: Value, params: &Value, step_name: &str) -> ActionOutput {
    let value = match params["remap"] {
        Value::Null => picked,
        ref remap => match apply_remap(&picked, remap) {
            Ok(v) => v,
            Err(msg) => return err(step_name, &msg),
        },
    };
    ActionOutput {
        value,
        logs: Vec::new(),
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// std/read-json@v1
// ---------------------------------------------------------------------------
//
// Parameters:
//   file  – required, path to a JSON file
//   query – optional jq-style path (see step::json_path) selecting a subvalue;
//           `?` on a segment turns a miss into a null output (success)
//
// Output: the parsed JSON document, or the subvalue at `query`.
//
// The parsed document lives in the cache shared with the `@std/json@v1`
// library (see [`super::json_doc`]) — the same contract as
// `std/file-read@v1`, but the cache holds the parsed `Value`, so iterations
// past the first skip both the disk read and the parse.
//
// File access is fail-closed like the other file actions (see
// [`confine_fs_path`]).

async fn read_json_file(path: &str, ctx: &Context) -> Result<std::sync::Arc<Value>, String> {
    super::json_doc::load_async(path, ctx).await
}

async fn read_json_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    let Some(file) = params["file"].as_str() else {
        return err(step_name, "'file' is required");
    };
    let doc = match read_json_file(file, ctx).await {
        Ok(d) => d,
        Err(msg) => return err(step_name, &msg),
    };

    let value = match params["query"].as_str().filter(|q| !q.is_empty()) {
        None => (*doc).clone(),
        Some(query) => {
            let segments = match json_path::parse(query) {
                Ok(s) => s,
                Err(msg) => return err(step_name, &msg),
            };
            match json_path::get(&doc, &segments) {
                Ok(Some(v)) => v.clone(),
                // A tolerant (`?`) segment missed → null output, still a success.
                Ok(None) => Value::Null,
                Err(msg) => return err(step_name, &msg),
            }
        }
    };

    ActionOutput {
        value,
        // No per-iteration log line — same hot-path reasoning as file-read.
        logs: Vec::new(),
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// std/file-write@v1
// ---------------------------------------------------------------------------
//
// Parameters:
//   path     – required, file to write
//   content  – required string; interpolation makes `${{ resp.body }}` the
//              typical payload
//   encoding – "text" (default: write the string as-is) or "base64"
//              (decode before writing — the inverse of file-read's base64)
//   append   – optional bool, default false (overwrite)
//   query    – optional jq-style path (see step::json_path): read-modify-write
//              instead of a plain write. The file (must be JSON, missing file
//              starts from an empty document) is loaded, `content` — parsed as
//              JSON when it parses, stored as a string otherwise — is set at
//              the path creating intermediate objects/arrays like jq (an
//              array index must be within bounds or equal to len = append),
//              and the document is written back. `query` does not combine with
//              `append` or `encoding: base64`.
//
// Output:
//   { "path": <string>, "size": <u64> }   // bytes written this call
//
// Writing revalidates any `std/file-read@v1` cache entry for the same path
// automatically — the read cache is keyed by (mtime, len), which the write
// changes. With `append: true` and multiple VUs the per-call write is a
// single O_APPEND syscall, so calls do not interleave mid-content.
//
// File access is fail-closed: the run must opt in via
// `RunConfig::allow_file_actions`, and when `RunConfig::fs_root` is set the
// path must stay under it (see [`confine_fs_path`]).

async fn file_write_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    let Some(path) = params["path"].as_str() else {
        return err(step_name, "'path' is required");
    };
    let Some(content) = params["content"].as_str() else {
        return err(step_name, "'content' is required (a string)");
    };
    // `${…}` generator tokens in the written text expand per execution (an
    // expansion error fails the step). Base64 content contains no `$` by
    // alphabet, so this is a no-op for binary writes.
    let content = match ctx.token_expander().expand(content) {
        Ok(c) => c,
        Err(msg) => return err(step_name, &msg),
    };
    let encoding = params["encoding"].as_str().unwrap_or("text");
    let append = params["append"].as_bool().unwrap_or(false);

    if let Some(query) = params["query"].as_str().filter(|q| !q.is_empty()) {
        if append {
            return err(step_name, "`query` cannot be combined with `append`");
        }
        if encoding != "text" {
            return err(step_name, "`query` requires `encoding: text`");
        }
        let segments = match json_path::parse(query) {
            Ok(s) => s,
            Err(msg) => return err(step_name, &msg),
        };
        let path = match confine_fs_path(ctx, path, true) {
            Ok(p) => p,
            Err(msg) => return err(step_name, &msg),
        };
        // Read-modify-write: a missing file starts from an empty document.
        let mut doc = match crate::rt::fs::read(&path).await {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) => v,
                Err(e) => {
                    return err(
                        step_name,
                        &format!("file '{}' is not valid JSON: {e}", path.display()),
                    );
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
            Err(e) => {
                return err(
                    step_name,
                    &format!("cannot read file '{}': {e}", path.display()),
                );
            }
        };
        // JSON content is stored as JSON; anything else as a string.
        let new = serde_json::from_str::<Value>(&content).unwrap_or(Value::String(content));
        if let Err(msg) = json_path::set(&mut doc, &segments, new) {
            return err(step_name, &msg);
        }
        let bytes = serde_json::to_vec(&doc).expect("a Value always serializes");
        if let Err(e) = crate::rt::fs::write(&path, &bytes).await {
            return err(
                step_name,
                &format!("cannot write file '{}': {e}", path.display()),
            );
        }
        return ActionOutput {
            value: json!({ "path": path, "size": bytes.len() }),
            logs: Vec::new(),
            success: true,
            http_sample: None,
        };
    }

    let bytes: Vec<u8> = match encoding {
        "text" => content.into_bytes(),
        "base64" => {
            use base64::Engine as _;
            match base64::engine::general_purpose::STANDARD.decode(content) {
                Ok(b) => b,
                Err(e) => return err(step_name, &format!("invalid base64 content: {e}")),
            }
        }
        other => {
            return err(
                step_name,
                &format!("invalid encoding '{other}' — use \"text\" or \"base64\""),
            );
        }
    };

    let path = match confine_fs_path(ctx, path, true) {
        Ok(p) => p,
        Err(msg) => return err(step_name, &msg),
    };

    let result = if append {
        crate::rt::fs::append(&path, &bytes).await
    } else {
        crate::rt::fs::write(&path, &bytes).await
    };

    if let Err(e) = result {
        return err(
            step_name,
            &format!("cannot write file '{}': {e}", path.display()),
        );
    }

    ActionOutput {
        value: json!({ "path": path, "size": bytes.len() }),
        // No per-iteration log line — same hot-path reasoning as file-read.
        logs: Vec::new(),
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// std/child_process@v1
// ---------------------------------------------------------------------------
//
// Parameters:
//   command      – required, executable to spawn
//   args         – optional array of strings
//   env          – optional object { "NAME": "value" }
//   cwd          – optional working directory of the child
//   port         – optional port the process answers on (echoed to outputs);
//                  0 auto-assigns a free port and exports it as the PORT env
//                  var (standard PaaS convention)
//   restart      – "never" (default) | "on-failure" | "always"
//   max_restarts – restart budget, default 3
//   backoff_ms   – delay before each restart, default 1000
//   buffer_kb    – captured stdout/stderr tail size, default 64 (KiB)
//   waitUntil    – optional readiness gate. Object form:
//                  { stdout_contains, stderr_contains, stdout_matches,
//                    stderr_matches (regex), port_open, timeout ("30s"
//                    default), on_timeout ("fail" default | "continue") };
//                  or the string form 'contains(stdout, "...")' /
//                  'matches(stderr, "re")' / 'port_open(8080)'.
//
// Output:
//   { "pid": <u32>, "ppid": <u32>, "pgid": <u32>, "port": <u16>?,
//     "stdout": <string>, "stderr": <string>, "restart_count": <u32> }
//   ppid is the perfscale process itself; pgid is the child's process group
//   (it leads its own group, so tree kills are safe). pid/pgid/restart_count
//   are a snapshot — they move on restarts; kill by registry `name`, not by a
//   captured pid.
//
// The child keeps running after the step: its output streams into the run
// log with a `{step}: ` prefix, the supervisor applies the restart policy,
// and whatever is still alive at the end of the run is stopped automatically
// (see `ProcessRegistry::shutdown_all`).
//
// Process access is fail-closed: the run must opt in via
// `RunConfig::allow_process_actions`.

#[cfg(not(target_arch = "wasm32"))]
async fn child_process_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    use super::process::{ManagedProcess, ProcSpec, Restart, WaitUntil, DEFAULT_BUFFER_CAP};

    if !ctx.allow_process_actions {
        return err(
            step_name,
            "process actions disabled (allow_process_actions is false)",
        );
    }
    let Some(registry) = ctx.processes.as_ref() else {
        return err(
            step_name,
            "no process registry in this context — child_process needs a native run (before/after/steps)",
        );
    };

    let Some(command) = params["command"].as_str() else {
        return err(step_name, "'command' is required");
    };
    let args = match params.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect(),
        Some(_) => return err(step_name, "'args' must be an array of strings"),
    };
    let mut env = Vec::new();
    if let Some(v) = params.get("env").filter(|v| !v.is_null()) {
        let Some(obj) = v.as_object() else {
            return err(step_name, "'env' must be an object { \"NAME\": \"value\" }");
        };
        for (k, val) in obj {
            match val.as_str() {
                Some(s) => env.push((k.clone(), s.to_string())),
                None => return err(step_name, &format!("'env.{k}' must be a string")),
            }
        }
    }
    let cwd = params["cwd"].as_str().map(str::to_owned);
    let port = match params.get("port").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => match v.as_u64().filter(|p| *p <= 65535) {
            Some(p) => Some(p as u16),
            None => return err(step_name, "'port' must be an integer 0..=65535"),
        },
    };
    let restart = match params["restart"].as_str() {
        None => Restart::default(),
        Some(s) => match Restart::parse(s) {
            Some(r) => r,
            None => {
                return err(
                    step_name,
                    &format!("invalid restart '{s}' — use \"never\", \"on-failure\" or \"always\""),
                );
            }
        },
    };
    let max_restarts = params["max_restarts"].as_u64().unwrap_or(3) as u32;
    let backoff = Duration::from_millis(params["backoff_ms"].as_u64().unwrap_or(1000));
    let buffer_cap = (params["buffer_kb"]
        .as_u64()
        .map(|kb| kb as usize)
        .unwrap_or(DEFAULT_BUFFER_CAP / 1024))
        * 1024;

    // Parse the readiness gate before spawning anything — a broken gate spec
    // must not leave a running child behind.
    let wait = match params.get("waitUntil").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => match WaitUntil::parse(v) {
            Ok(w) => Some(w),
            Err(msg) => return err(step_name, &msg),
        },
    };

    let spec = ProcSpec {
        command: command.to_string(),
        args,
        env,
        cwd,
        port,
        restart,
        max_restarts,
        backoff,
        buffer_cap,
    };
    let mp = match ManagedProcess::spawn(
        spec,
        step_name.to_string(),
        ctx.log_tx.clone(),
        ctx.secrets.clone(),
    ) {
        Ok(mp) => mp,
        Err(msg) => return err(step_name, &msg),
    };
    registry.insert(step_name, &mp);

    let mut logs = Vec::new();
    if let Some(w) = &wait {
        match mp.wait_until(w).await {
            Ok(()) => {}
            Err(msg) if w.on_timeout_continue => {
                logs.push((
                    LogTag::Sys,
                    format!("{step_name}: waitUntil: {msg} (on_timeout: continue)"),
                ));
            }
            Err(msg) => {
                // The run's shutdown (or a later kill_process) reaps the
                // child — fail the step without leaving the registry dirty.
                return err(step_name, &format!("waitUntil: {msg}"));
            }
        }
    }

    ActionOutput {
        value: mp.snapshot(),
        logs,
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// std/kill_process@v1
// ---------------------------------------------------------------------------
//
// Parameters:
//   name     – registry name of a process started with std/child_process@v1
//              (its step name or `outputs` name). Preferred: the lookup
//              always targets the *current* pid, even across restarts.
//   pid      – raw OS pid, best-effort fallback for processes outside the
//              registry. Exactly one of `name`/`pid` is required.
//   signal   – TERM (default), KILL, INT, HUP, QUIT, USR1, USR2
//              (a "SIG" prefix is accepted)
//   grace_ms – wait this long for the process to die before escalating to
//              SIGKILL, default 5000
//   tree     – also signal the whole process group, default true
//
// Output:
//   { "pid": <u32>, "signal": <string>, "exit_code": <i32|null>,
//     "waited_ms": <u64> }
//   exit_code is null when the process died to a signal (or, for raw pids,
//   is always null — a non-child's status cannot be collected).
//
// Process access is fail-closed: the run must opt in via
// `RunConfig::allow_process_actions`.

#[cfg(not(target_arch = "wasm32"))]
async fn kill_process_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    if !ctx.allow_process_actions {
        return err(
            step_name,
            "process actions disabled (allow_process_actions is false)",
        );
    }

    let signal = params["signal"].as_str().unwrap_or("TERM");
    let grace = Duration::from_millis(params["grace_ms"].as_u64().unwrap_or(5000));
    let tree = params["tree"].as_bool().unwrap_or(true);

    if let Some(name) = params["name"].as_str() {
        let Some(registry) = ctx.processes.as_ref() else {
            return err(
                step_name,
                "no process registry in this context — kill_process by name needs a native run",
            );
        };
        let Some(mp) = registry.get(name) else {
            return err(step_name, &format!("no managed process named '{name}'"));
        };
        let outcome = match mp.kill(signal, grace, tree).await {
            Ok(o) => o,
            Err(msg) => return err(step_name, &msg),
        };
        return ActionOutput {
            value: json!({
                "pid": outcome.pid,
                "signal": outcome.signal,
                "exit_code": outcome.exit_code,
                "waited_ms": outcome.waited_ms,
            }),
            logs: vec![(
                LogTag::Sys,
                format!(
                    "{step_name}: sent {} to '{name}' (pid {})",
                    outcome.signal,
                    outcome
                        .pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "?".into())
                ),
            )],
            success: true,
            http_sample: None,
        };
    }

    if let Some(pid) = params["pid"].as_u64() {
        #[cfg(unix)]
        {
            let outcome = match super::process::kill_raw_pid(pid as u32, signal, grace, tree).await
            {
                Ok(o) => o,
                Err(msg) => return err(step_name, &msg),
            };
            return ActionOutput {
                value: json!({
                    "pid": outcome.pid,
                    "signal": outcome.signal,
                    "exit_code": outcome.exit_code,
                    "waited_ms": outcome.waited_ms,
                }),
                logs: vec![(
                    LogTag::Sys,
                    format!("{step_name}: sent {} to pid {pid}", outcome.signal),
                )],
                success: true,
                http_sample: None,
            };
        }
        #[cfg(not(unix))]
        {
            let _ = (pid, signal, grace, tree);
            return err(
                step_name,
                "kill by raw 'pid' is not supported on this platform — use 'name'",
            );
        }
    }

    err(step_name, "'name' or 'pid' is required")
}

// ---------------------------------------------------------------------------
// std/sleep@v1
// ---------------------------------------------------------------------------
//
// Parameters:
//   ms      – milliseconds to sleep (default 1000)
//   seconds – alternative to ms
//
// Either may be a string: `${…}` tokens expand first, so
// `ms: "${rand(3000,7000)}"` is a random think time. A string that is not a
// number after expansion fails the step instead of falling back to 1000ms.

async fn sleep_action(params: &Value, step_name: &str, ctx: &Context) -> ActionOutput {
    let mut tokens = ctx.token_expander();
    let mut number = |key: &str| -> Result<Option<f64>, String> {
        match &params[key] {
            Value::Null => Ok(None),
            Value::Number(n) => Ok(n.as_f64()),
            Value::String(s) => {
                let expanded = tokens.expand(s)?;
                expanded
                    .trim()
                    .parse::<f64>()
                    .map(Some)
                    .map_err(|_| format!("`{key}` must be a number, got {expanded:?}"))
            }
            other => Err(format!("`{key}` must be a number, got {other}")),
        }
    };
    let ms = match (number("ms"), number("seconds")) {
        (Err(e), _) | (_, Err(e)) => return err(step_name, &e),
        (Ok(Some(ms)), _) => ms,
        (Ok(None), Ok(Some(s))) => s * 1000.0,
        (Ok(None), Ok(None)) => 1000.0,
    };
    if !ms.is_finite() || ms < 0.0 {
        return err(
            step_name,
            &format!("sleep duration must be >= 0, got {ms}ms"),
        );
    }
    let ms = ms as u64;

    crate::rt::time::sleep(Duration::from_millis(ms)).await;

    ActionOutput {
        value: Value::Null,
        logs: vec![(LogTag::Sys, format!("{step_name}: sleep {ms}ms"))],
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// std/log@v1
// ---------------------------------------------------------------------------
//
// Parameters:
//   message – string to emit (interpolation applied before this function)

fn log_action(params: &Value, _step_name: &str) -> ActionOutput {
    let msg = params["message"].as_str().unwrap_or("").to_string();
    ActionOutput {
        value: Value::Null,
        logs: vec![(LogTag::User, msg)],
        success: true,
        http_sample: None,
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn err(step_name: &str, msg: &str) -> ActionOutput {
    ActionOutput {
        value: Value::Null,
        logs: vec![(LogTag::Err, format!("{step_name}: {msg}"))],
        success: false,
        http_sample: None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration as StdDuration;

    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::step::context::Context;

    // -----------------------------------------------------------------
    // std/http@v1
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn http_action_success_returns_status_and_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ok"))
            .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "method": "GET", "url": format!("{}/ok", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;

        assert!(out.success);
        assert_eq!(out.value["status"], 200);
        assert_eq!(out.value["body"], "hello");
        let sample = out.http_sample.unwrap();
        assert_eq!(sample.status, 200);
        assert!(!sample.failed);
    }

    /// Regression: `duration_ms` used to be truncated to whole milliseconds
    /// via `Duration::as_millis() as u64`, so a fast in-process/loopback
    /// target would round every sample down to exactly 0, flattening
    /// avg/p50/p90/p95 to "0.00ms". A real round trip always takes a
    /// strictly positive amount of wall time — with the bug, that could
    /// still surface as an integer 0.
    #[tokio::test]
    async fn http_action_records_submillisecond_duration() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/fast"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/fast", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;

        let sample = out.http_sample.unwrap();
        assert!(
            sample.duration_ms > 0.0,
            "expected a positive sub-ms-precision duration, got {}",
            sample.duration_ms
        );
        assert_eq!(
            out.value["duration_ms"].as_f64().unwrap(),
            sample.duration_ms
        );
    }

    #[tokio::test]
    async fn http_action_exposes_response_headers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hdr"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-request-id", "req-42")
                    .insert_header("x-multi", "a")
                    .append_header("x-multi", "b"),
            )
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/hdr", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;

        assert!(out.success);
        assert_eq!(out.value["headers"]["x-request-id"], "req-42");
        // Repeated headers are joined with ", ".
        assert_eq!(out.value["headers"]["x-multi"], "a, b");
    }

    /// The user-facing chain: request 1 → response headers → request 2
    /// reuses one of them via `${{ r1.headers.<name> }}`.
    #[tokio::test]
    async fn http_action_response_header_flows_into_next_request() {
        use wiremock::matchers::header;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/first"))
            .respond_with(ResponseTemplate::new(200).insert_header("x-session", "sess-777"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/second"))
            .and(header("x-session", "sess-777"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let mut ctx = Context::new();
        let first = execute_action(
            "std/http@v1",
            &json!({ "url": format!("{}/first", server.uri()) }),
            &ctx,
            "first",
        )
        .await;
        ctx.set("r1", first.value.clone());

        let second = execute_action(
            "std/http@v1",
            &json!({
                "url": format!("{}/second", server.uri()),
                "headers": { "x-session": "${{ r1.headers.x-session }}" },
            }),
            &ctx,
            "second",
        )
        .await;

        assert!(second.success, "logs: {:?}", second.logs);
        server.verify().await;
    }

    #[tokio::test]
    async fn http_action_4xx_marks_failed_but_returns_value() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/missing", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;

        assert!(!out.success);
        assert_eq!(out.value["status"], 404);
        assert!(out.http_sample.unwrap().failed);
    }

    #[tokio::test]
    async fn http_action_defaults_to_get_when_method_omitted() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/default"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/default", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
    }

    #[tokio::test]
    async fn http_action_sends_custom_headers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/headers"))
            .and(header("x-api-key", "secret"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({
            "url": format!("{}/headers", server.uri()),
            "headers": { "x-api-key": "secret" },
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
    }

    #[tokio::test]
    async fn http_action_sends_json_body_for_object() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/echo"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({
            "method": "POST",
            "url": format!("{}/echo", server.uri()),
            "body": { "hello": "world" },
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
    }

    #[tokio::test]
    async fn http_action_sends_string_body_as_text_plain() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/text"))
            .and(header("content-type", "text/plain"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({
            "method": "POST",
            "url": format!("{}/text", server.uri()),
            "body": "raw text",
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
    }

    /// QUERY (draft-ietf-httpbis-safe-method-w-body) is an extension method:
    /// safe like GET, but carries a request body. `Method::from_bytes`
    /// accepts any valid token, so this pins that QUERY — and by extension
    /// other non-registered methods — keeps working end to end with a body.
    #[tokio::test]
    async fn http_action_supports_query_method_with_body() {
        let server = MockServer::start().await;
        Mock::given(method("QUERY"))
            .and(path("/search"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"hits":3}"#))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({
            "method": "QUERY",
            "url": format!("{}/search", server.uri()),
            "body": { "q": "load testing" },
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;

        assert!(out.success);
        assert_eq!(out.value["status"], 200);
        assert_eq!(out.value["body"], r#"{"hits":3}"#);
        let sample = out.http_sample.unwrap();
        assert!(!sample.failed);
    }

    #[tokio::test]
    async fn http_action_insecure_flag_uses_dedicated_client() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/insecure"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        // Plain-HTTP target: `insecure` only relaxes TLS verification, so the
        // request must behave identically — this pins the param wiring.
        let ctx = Context::new();
        let params = json!({ "url": format!("{}/insecure", server.uri()), "insecure": true });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
        assert_eq!(out.value["status"], 200);
    }

    // -----------------------------------------------------------------
    // std/http@v1 — multipart/form-data
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn http_action_multipart_uploads_file_and_text_fields() {
        use wiremock::matchers::body_string_contains;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("payload.bin");
        std::fs::write(&file_path, b"file-bytes-123").unwrap();

        let server = MockServer::start().await;
        // The multipart body carries each part with its content-disposition;
        // matching on those fragments pins names, filename, and contents.
        Mock::given(method("POST"))
            .and(path("/upload"))
            .and(body_string_contains("name=\"file\""))
            .and(body_string_contains("filename=\"payload.bin\""))
            .and(body_string_contains("file-bytes-123"))
            .and(body_string_contains("name=\"description\""))
            .and(body_string_contains("load test upload"))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = file_ctx();
        let params = json!({
            "method": "POST",
            "url": format!("{}/upload", server.uri()),
            "multipart": [
                { "name": "file", "file": file_path.to_str().unwrap(),
                  "content_type": "application/octet-stream" },
                { "name": "description", "value": "load test upload" },
            ],
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;

        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["status"], 201);
        server.verify().await;

        // Content-Type must be multipart/form-data with a boundary.
        let reqs = server.received_requests().await.unwrap();
        let ct = reqs[0]
            .headers
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            ct.starts_with("multipart/form-data; boundary="),
            "content-type: {ct}"
        );
    }

    #[tokio::test]
    async fn http_action_multipart_custom_filename_and_interpolation() {
        use wiremock::matchers::body_string_contains;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("data.tmp");
        std::fs::write(&file_path, b"x").unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload"))
            .and(body_string_contains("filename=\"report.csv\""))
            .and(body_string_contains("run-77")) // interpolated field value
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let mut ctx = file_ctx();
        ctx.set("run", json!({ "id": "run-77" }));
        let params = json!({
            "method": "POST",
            "url": format!("{}/upload", server.uri()),
            "multipart": [
                { "name": "file", "file": file_path.to_str().unwrap(),
                  "filename": "report.csv" },
                { "name": "run_id", "value": "${{ run.id }}" },
            ],
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success, "logs: {:?}", out.logs);
        server.verify().await;
    }

    #[tokio::test]
    async fn http_action_multipart_missing_file_errors_without_network_call() {
        let ctx = file_ctx();
        let params = json!({
            "method": "POST",
            "url": "http://127.0.0.1:1/upload",
            "multipart": [ { "name": "file", "file": "/nonexistent/nope.bin" } ],
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.http_sample.is_none(), "no request must be attempted");
        assert!(out.logs[0].1.contains("cannot read file"), "{:?}", out.logs);
    }

    #[tokio::test]
    async fn http_action_multipart_and_body_are_mutually_exclusive() {
        let ctx = Context::new();
        let params = json!({
            "method": "POST",
            "url": "http://127.0.0.1:1/upload",
            "body": "text",
            "multipart": [ { "name": "f", "value": "v" } ],
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("mutually exclusive"),
            "{:?}",
            out.logs
        );
    }

    #[tokio::test]
    async fn http_action_multipart_rejects_malformed_parts() {
        let ctx = Context::new();
        for (params, needle) in [
            (
                json!({ "url": "http://x/", "multipart": {} }),
                "must be an array",
            ),
            (
                json!({ "url": "http://x/", "multipart": [] }),
                "must not be empty",
            ),
            (
                json!({ "url": "http://x/", "multipart": [{ "value": "no-name" }] }),
                "'name' is required",
            ),
            (
                json!({ "url": "http://x/", "multipart": [{ "name": "f" }] }),
                "needs 'value' (text) or 'file' (path)",
            ),
        ] {
            let out = execute_action("std/http@v1", &params, &ctx, "step").await;
            assert!(!out.success);
            assert!(out.logs[0].1.contains(needle), "{:?}", out.logs);
        }
    }

    #[tokio::test]
    async fn http_action_missing_url_errors_without_network_call() {
        let ctx = Context::new();
        let out = execute_action("std/http@v1", &json!({}), &ctx, "step").await;
        assert!(!out.success);
        assert!(out.http_sample.is_none());
        assert!(out.logs[0].1.contains("'url' is required"));
    }

    #[tokio::test]
    async fn http_action_invalid_method_errors() {
        let ctx = Context::new();
        let params = json!({ "method": "NOT A METHOD", "url": "http://localhost/" });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("invalid HTTP method"));
    }

    #[tokio::test]
    async fn http_action_connection_refused_is_reported_as_error() {
        let ctx = Context::new();
        // Port 0 is never listening; connection should fail fast, not hang.
        let params = json!({ "url": "http://127.0.0.1:0/", "timeout": 2000 });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.http_sample.unwrap().failed);
    }

    #[tokio::test]
    async fn http_action_timeout_is_reported_distinctly() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(StdDuration::from_millis(300)))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/slow", server.uri()), "timeout": 50 });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("TIMEOUT"));
    }

    #[tokio::test]
    async fn http_action_binary_body_surfaces_as_base64() {
        use base64::Engine as _;
        let server = MockServer::start().await;
        let payload: &[u8] = b"\x00\x01\x02\xff\xfe\xfd not utf-8";
        Mock::given(method("GET"))
            .and(path("/bin"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/octet-stream")
                    .set_body_bytes(payload),
            )
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/bin", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
        assert_eq!(out.value["body"], "");
        let b64 = out.value["body_base64"]
            .as_str()
            .expect("body_base64 present");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(decoded, payload);
    }

    #[tokio::test]
    async fn http_action_text_body_unchanged_without_base64() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json; charset=utf-8")
                    .set_body_string(r#"{"ok":true}"#),
            )
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/json", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
        assert_eq!(out.value["body"], r#"{"ok":true}"#);
        assert!(
            out.value.get("body_base64").is_none(),
            "text has no body_base64"
        );
    }

    #[tokio::test]
    async fn http_action_binary_without_content_type_is_sniffed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/raw"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"\xff\xfe\x00 binary"))
            .mount(&server)
            .await;

        let ctx = Context::new();
        let params = json!({ "url": format!("{}/raw", server.uri()) });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success);
        assert_eq!(out.value["body"], "");
        assert!(out.value["body_base64"].as_str().is_some());
    }

    // -----------------------------------------------------------------
    // std/http@v1 — `${…}` generator token expansion (RFC 005)
    // -----------------------------------------------------------------

    /// A context with the `@std/random@v1` built-in library declared, so
    /// `${random.…}` tokens resolve (see `Context::new_generator`).
    fn ctx_with_random_library() -> Context {
        let mut ctx = Context::new();
        let libraries = crate::library::validate_libraries(
            &[crate::library::LibraryRef {
                use_: "@std/random@v1".into(),
                sha256: None,
                r#as: None,
                capabilities: Some(vec![]),
                with: None,
                secret: None,
                allow: None,
                deny: None,
                log: None,
            }],
            false,
            None,
        )
        .unwrap();
        ctx.libraries = Some(std::sync::Arc::new(crate::library::LibrarySet {
            libraries,
        }));
        ctx
    }

    #[tokio::test]
    async fn http_action_expands_tokens_in_url_headers_and_body() {
        use wiremock::matchers::body_string_contains;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            // `${seq}` in the URL → 1 (fresh generator, one begin_message).
            .and(path("/items/1"))
            // `${seq}` in a header value shares the same message context.
            .and(header("x-request", "req-1"))
            // JSON body string leaves expand: a library token…
            .and(body_string_contains(r#""kind":"a""#))
            // …and a built-in token.
            .and(body_string_contains(r#""n":"7""#))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = ctx_with_random_library();
        let params = json!({
            "method": "POST",
            "url": format!("{}/items/${{seq}}", server.uri()),
            "headers": { "x-request": "req-${seq}" },
            "body": {
                "id": "${random.nanoid(4)}",
                "kind": "${random.pick(a)}",
                "n": "${rand(7,7)}",
            },
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success, "logs: {:?}", out.logs);
        server.verify().await;

        // The library token produced a 4-char id; no token text leaked.
        let reqs = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        let id = body["id"].as_str().unwrap();
        assert_eq!(id.len(), 4, "{id}");
        assert!(!reqs[0].body.windows(2).any(|w| w == b"${"));
    }

    #[tokio::test]
    async fn http_action_leaves_unknown_tokens_verbatim() {
        use wiremock::matchers::body_string_contains;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v"))
            .and(body_string_contains("${bogus}"))
            .and(body_string_contains("${faker.email()}"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        // Even with a library declared, an unknown alias stays verbatim.
        let ctx = ctx_with_random_library();
        let params = json!({
            "method": "POST",
            "url": format!("{}/v", server.uri()),
            "body": "keep ${bogus} and ${faker.email()}",
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(out.success, "logs: {:?}", out.logs);
        server.verify().await;
    }

    #[tokio::test]
    async fn http_action_known_alias_unknown_function_fails_before_sending() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0) // no request may go out
            .mount(&server)
            .await;

        let ctx = ctx_with_random_library();
        let params = json!({
            "method": "POST",
            "url": format!("{}/never", server.uri()),
            "body": "id=${random.uuid9()}",
        });
        let out = execute_action("std/http@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("unknown function"), "{:?}", out.logs);
        assert!(out.http_sample.is_none(), "no request must be attempted");
        server.verify().await;
    }

    // -----------------------------------------------------------------
    // std/tcp@v1
    // -----------------------------------------------------------------

    /// Spawn a one-shot TCP echo server; returns its bound address.
    async fn spawn_tcp_echo() -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        crate::rt::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                crate::rt::spawn(async move {
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = sock.read(&mut buf).await {
                        let _ = sock.write_all(&buf[..n]).await;
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn tcp_action_sends_and_reads_echo() {
        let addr = spawn_tcp_echo().await;
        let ctx = Context::new();
        let params = json!({ "address": addr, "send": "ping", "read": true });
        let out = execute_action("std/tcp@v1", &params, &ctx, "step").await;

        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["connected"], true);
        assert_eq!(out.value["sent"], 4);
        assert_eq!(out.value["response"], "ping");
        assert!(!out.http_sample.unwrap().failed);
    }

    #[tokio::test]
    async fn tcp_action_expect_mismatch_fails() {
        let addr = spawn_tcp_echo().await;
        let ctx = Context::new();
        let params = json!({ "address": addr, "send": "ping", "expect": "pong" });
        let out = execute_action("std/tcp@v1", &params, &ctx, "step").await;

        assert!(!out.success);
        assert!(out.http_sample.unwrap().failed);
        assert!(out.logs.iter().any(|(_, m)| m.contains("did not contain")));
    }

    #[tokio::test]
    async fn tcp_action_host_port_form_and_base64_payload() {
        let addr = spawn_tcp_echo().await;
        let (host, port) = addr.rsplit_once(':').unwrap();
        let ctx = Context::new();
        // "AQID" == bytes [1,2,3]
        let params = json!({
            "host": host, "port": port.parse::<u16>().unwrap(),
            "send_base64": "AQID", "read": true,
        });
        let out = execute_action("std/tcp@v1", &params, &ctx, "step").await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["sent"], 3);
        assert_eq!(out.value["received"], 3);
    }

    #[tokio::test]
    async fn tcp_action_connection_refused_is_failed_sample() {
        let ctx = Context::new();
        // Port 1 on loopback is not listening; connect fails fast.
        let params = json!({ "host": "127.0.0.1", "port": 1, "timeout": 2000 });
        let out = execute_action("std/tcp@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert_eq!(out.value["connected"], false);
        assert!(out.http_sample.unwrap().failed);
    }

    #[tokio::test]
    async fn tcp_action_missing_target_errors() {
        let ctx = Context::new();
        let out = execute_action("std/tcp@v1", &json!({}), &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("'host'"));
        assert!(out.http_sample.is_none());
    }

    #[tokio::test]
    async fn tcp_action_send_and_send_base64_mutually_exclusive() {
        let ctx = Context::new();
        let params = json!({ "address": "127.0.0.1:1", "send": "x", "send_base64": "eA==" });
        let out = execute_action("std/tcp@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("mutually exclusive"));
    }

    #[tokio::test]
    async fn tcp_action_expands_generator_tokens_in_send_payload() {
        let addr = spawn_tcp_echo().await;
        let ctx = ctx_with_random_library();
        let params = json!({
            "address": addr,
            "send": "ping-${seq}-${random.pick(x|y)}",
            "expect": "ping-1-",
        });
        let out = execute_action("std/tcp@v1", &params, &ctx, "step").await;
        assert!(out.success, "logs: {:?}", out.logs);
        let response = out.value["response"].as_str().unwrap();
        assert!(
            response == "ping-1-x" || response == "ping-1-y",
            "{response}"
        );
    }

    // -----------------------------------------------------------------
    // std/udp@v1
    // -----------------------------------------------------------------

    /// Spawn a one-shot UDP echo server; returns its bound address.
    async fn spawn_udp_echo() -> String {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap().to_string();
        crate::rt::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok((n, peer)) = socket.recv_from(&mut buf).await {
                let _ = socket.send_to(&buf[..n], peer).await;
            }
        });
        addr
    }

    #[tokio::test]
    async fn udp_action_sends_and_reads_echo() {
        let addr = spawn_udp_echo().await;
        let ctx = Context::new();
        let params = json!({ "address": addr, "send": "ping", "read": true, "timeout": 2000 });
        let out = execute_action("std/udp@v1", &params, &ctx, "step").await;

        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["sent"], 4);
        assert_eq!(out.value["response"], "ping");
        assert!(!out.http_sample.unwrap().failed);
    }

    #[tokio::test]
    async fn udp_action_send_only_succeeds_without_reply() {
        let addr = spawn_udp_echo().await;
        let ctx = Context::new();
        // No `read`/`expect` → fire-and-forget; success once the datagram is sent.
        let params = json!({ "address": addr, "send": "fire" });
        let out = execute_action("std/udp@v1", &params, &ctx, "step").await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["received"], 0);
    }

    #[tokio::test]
    async fn udp_action_requires_payload() {
        let ctx = Context::new();
        let out = execute_action(
            "std/udp@v1",
            &json!({ "address": "127.0.0.1:9" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("required"));
    }

    #[tokio::test]
    async fn udp_action_expect_reply_timeout_is_failed_sample() {
        let ctx = Context::new();
        // A likely-dead port with no listener: expect a reply that never comes.
        let params = json!({
            "host": "127.0.0.1", "port": 9,
            "send": "x", "expect": "y", "timeout": 200,
        });
        let out = execute_action("std/udp@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.http_sample.unwrap().failed);
    }

    // -----------------------------------------------------------------
    // Extension registry — custom action handlers
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn registered_handler_serves_custom_action() {
        struct Echo;
        impl ActionHandler for Echo {
            fn matches(&self, id: &str) -> bool {
                id == "pro/echo@v1"
            }
            fn call<'a>(
                &'a self,
                _id: &'a str,
                params: &'a Value,
                _ctx: &'a Context,
                _step: &'a str,
            ) -> ActionFuture<'a> {
                Box::pin(async move {
                    ActionOutput {
                        value: json!({ "echoed": params["msg"].clone() }),
                        logs: Vec::new(),
                        success: true,
                        http_sample: None,
                    }
                })
            }
        }
        register_action(Arc::new(Echo));

        let ctx = Context::new();
        let out = execute_action("pro/echo@v1", &json!({ "msg": "hi" }), &ctx, "step").await;
        assert!(out.success);
        assert_eq!(out.value["echoed"], "hi");
        // An action no handler matches still reports the clear built-in error.
        let miss = execute_action("pro/nope@v1", &json!({}), &ctx, "step").await;
        assert!(!miss.success);
        assert!(miss.logs[0].1.contains("unknown action"));
    }

    /// RFC 009: `lib/` is the user-WASM-step namespace, dispatched before any
    /// registered handler — a handler claiming it is a startup lie, so
    /// registration panics before the registry is touched.
    #[test]
    fn register_action_rejects_the_reserved_lib_namespace() {
        struct LibSquatter;
        impl ActionHandler for LibSquatter {
            fn matches(&self, id: &str) -> bool {
                id.starts_with("lib/")
            }
            fn call<'a>(
                &'a self,
                _id: &'a str,
                _params: &'a Value,
                _ctx: &'a Context,
                _step: &'a str,
            ) -> ActionFuture<'a> {
                unreachable!()
            }
        }
        let result = std::panic::catch_unwind(|| register_action(Arc::new(LibSquatter)));
        assert!(result.is_err(), "lib/ squatting must panic at registration");
        // The registry is intact: a non-matching handler still registers.
        struct Fine;
        impl ActionHandler for Fine {
            fn matches(&self, id: &str) -> bool {
                id == "pro/fine@v1"
            }
            fn call<'a>(
                &'a self,
                _id: &'a str,
                _params: &'a Value,
                _ctx: &'a Context,
                _step: &'a str,
            ) -> ActionFuture<'a> {
                unreachable!()
            }
        }
        register_action(Arc::new(Fine));
        assert!(action_registered("pro/fine@v1"));
    }

    /// A `lib/` id without any declared libraries fails with the lib dispatch
    /// error, not the generic unknown-action one.
    #[tokio::test]
    async fn lib_step_without_libraries_fails_actionably() {
        let ctx = Context::new();
        let out = execute_action("lib/sig/login", &json!({}), &ctx, "step").await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("unknown library alias 'sig'"),
            "{:?}",
            out.logs
        );
    }

    // -----------------------------------------------------------------
    // std/check@v1
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn check_action_status_pass() {
        let mut ctx = Context::new();
        ctx.set("__last__", json!({ "status": 200 }));
        let out = execute_action("std/check@v1", &json!({ "status": 200 }), &ctx, "step").await;
        assert!(out.success);
        assert_eq!(out.value["passed"], true);
    }

    #[tokio::test]
    async fn check_action_status_fail() {
        let mut ctx = Context::new();
        ctx.set("__last__", json!({ "status": 500 }));
        let out = execute_action("std/check@v1", &json!({ "status": 200 }), &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("FAIL"));
    }

    #[tokio::test]
    async fn check_action_duration_ms_lt_pass_and_fail() {
        let mut ctx = Context::new();
        ctx.set("__last__", json!({ "duration_ms": 50 }));

        let pass = execute_action(
            "std/check@v1",
            &json!({ "duration_ms_lt": 100 }),
            &ctx,
            "step",
        )
        .await;
        assert!(pass.success);

        let fail = execute_action(
            "std/check@v1",
            &json!({ "duration_ms_lt": 10 }),
            &ctx,
            "step",
        )
        .await;
        assert!(!fail.success);
    }

    #[tokio::test]
    async fn check_action_duration_ms_lt_handles_fractional_values() {
        let mut ctx = Context::new();
        ctx.set("__last__", json!({ "duration_ms": 0.4 }));

        let pass = execute_action(
            "std/check@v1",
            &json!({ "duration_ms_lt": 1.0 }),
            &ctx,
            "step",
        )
        .await;
        assert!(pass.success);

        let fail = execute_action(
            "std/check@v1",
            &json!({ "duration_ms_lt": 0.2 }),
            &ctx,
            "step",
        )
        .await;
        assert!(!fail.success);
    }

    #[tokio::test]
    async fn check_action_body_contains_pass_and_fail() {
        let mut ctx = Context::new();
        ctx.set("__last__", json!({ "body": "hello world" }));

        let pass = execute_action(
            "std/check@v1",
            &json!({ "body_contains": "world" }),
            &ctx,
            "step",
        )
        .await;
        assert!(pass.success);

        let fail = execute_action(
            "std/check@v1",
            &json!({ "body_contains": "missing" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!fail.success);
    }

    #[tokio::test]
    async fn check_action_unknown_type_fails() {
        let ctx = Context::new();
        let out = execute_action("std/check@v1", &json!({ "frobnicate": 1 }), &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("unknown check type"));
    }

    #[tokio::test]
    async fn check_action_targets_named_variable_via_on() {
        let mut ctx = Context::new();
        ctx.set("resp", json!({ "status": 201 }));
        ctx.set("__last__", json!({ "status": 999 })); // should be ignored when "on" is given
        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "resp", "status": 201 }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
    }

    #[tokio::test]
    async fn check_action_missing_target_fails_gracefully() {
        let ctx = Context::new(); // no __last__ set at all
        let out = execute_action("std/check@v1", &json!({ "status": 200 }), &ctx, "step").await;
        assert!(!out.success);
    }

    /// Message asserts quantify over the `messages` list with ANY semantics:
    /// one matching message among noise passes; none fails.
    #[tokio::test]
    async fn check_action_message_contains_any_semantics() {
        let mut ctx = Context::new();
        ctx.set(
            "got",
            json!({ "messages": ["heartbeat", "8=FIX.4.4|35=8|150=F", "heartbeat"] }),
        );
        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "got", "message_contains": "35=8" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);

        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "got", "message_contains": "35=9" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
    }

    /// `message_matches` handles both message shapes: WS text frames (strings,
    /// parsed as JSON) and FIX frames (tag→value objects, matched directly).
    #[tokio::test]
    async fn check_action_message_matches_ws_strings_and_fix_objects() {
        let mut ctx = Context::new();
        ctx.set(
            "ws_out",
            json!({ "messages": [r#"{"type":"trade","px":1.5,"extra":1}"#, "not json"] }),
        );
        ctx.set(
            "fix_out",
            json!({ "messages": [ { "35": "8", "150": "F", "55": "EURUSD" } ] }),
        );

        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "ws_out", "message_matches": { "type": "trade" } }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);

        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "fix_out", "message_matches": { "35": "8", "150": "F" } }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);

        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "fix_out", "message_matches": { "35": "9" } }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
    }

    #[tokio::test]
    async fn check_action_messages_count_gte() {
        let mut ctx = Context::new();
        ctx.set("got", json!({ "messages": ["a", "b", "c"] }));
        for (want, pass) in [(3, true), (4, false)] {
            let out = execute_action(
                "std/check@v1",
                &json!({ "on": "got", "messages_count_gte": want }),
                &ctx,
                "step",
            )
            .await;
            assert_eq!(out.success, pass, "count>={want}");
        }
    }

    /// An Indexed assert: `on:` descends into the output, so a check can
    /// address one message by position (deterministic exchanges only —
    /// streams are unordered).
    #[tokio::test]
    async fn check_action_on_path_addresses_single_message() {
        let mut ctx = Context::new();
        ctx.set(
            "got",
            json!({ "messages": [r#"{"type":"welcome"}"#, r#"{"type":"data"}"#] }),
        );
        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "got.messages.0", "message_matches": { "type": "welcome" } }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);

        // The wrong index fails — the indexed message is the only candidate.
        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "got.messages.1", "message_matches": { "type": "welcome" } }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
    }

    /// A bad `on:` path falls back to `__last__` (same forgiving behavior as
    /// an unknown variable name always had).
    #[tokio::test]
    async fn check_action_bad_on_path_falls_back_to_last() {
        let mut ctx = Context::new();
        ctx.set("__last__", json!({ "status": 200 }));
        let out = execute_action(
            "std/check@v1",
            &json!({ "on": "got.messages.99", "status": 200 }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
    }

    // -----------------------------------------------------------------
    // std/file-read@v1 / std/file-write@v1
    // -----------------------------------------------------------------

    fn disk_reads() -> u64 {
        FILE_DISK_READS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// File actions are fail-closed without `allow_file_actions`; the tests
    /// below exercise the actions themselves, so they opt in (unconfined).
    fn file_ctx() -> Context {
        let mut ctx = Context::new();
        ctx.allow_file_actions = true;
        ctx
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_reads_content_and_reports_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.txt");
        std::fs::write(&path, "hello fixture").unwrap();

        let ctx = file_ctx();
        let params = json!({ "path": path.to_str().unwrap() });
        let out = execute_action("std/file-read@v1", &params, &ctx, "step").await;

        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["content"], "hello fixture");
        assert_eq!(out.value["size"], 13);
        assert_eq!(out.value["path"], path.to_str().unwrap());
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_output_interpolates_into_later_steps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.json");
        std::fs::write(&path, r#"{"kind":"fixture"}"#).unwrap();

        let mut ctx = file_ctx();
        let params = json!({ "path": path.to_str().unwrap() });
        let out = execute_action("std/file-read@v1", &params, &ctx, "load").await;
        ctx.set("payload", out.value.clone());

        // The whole point: file content flows into other steps as a variable.
        let log = execute_action(
            "std/log@v1",
            &json!({ "message": "body=${{ payload.content }}" }),
            &ctx,
            "use",
        )
        .await;
        assert_eq!(log.logs[0].1, r#"body={"kind":"fixture"}"#);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_caches_across_calls_and_revalidates_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cached.txt");
        std::fs::write(&path, "version-one").unwrap();
        let ctx = file_ctx();
        let params = json!({ "path": path.to_str().unwrap() });

        let before = disk_reads();
        let first = execute_action("std/file-read@v1", &params, &ctx, "step").await;
        let second = execute_action("std/file-read@v1", &params, &ctx, "step").await;
        assert_eq!(first.value["content"], "version-one");
        assert_eq!(second.value["content"], "version-one");
        assert_eq!(
            disk_reads() - before,
            1,
            "second access must be served from the cache"
        );

        // Different length → (mtime, len) validation forces a re-read even
        // if the filesystem's mtime granularity hides the update.
        std::fs::write(&path, "version-two-longer").unwrap();
        let third = execute_action("std/file-read@v1", &params, &ctx, "step").await;
        assert_eq!(third.value["content"], "version-two-longer");
        assert_eq!(disk_reads() - before, 2, "changed file must be re-read");
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_base64_encodes_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob.bin");
        std::fs::write(&path, [0xFFu8, 0x00, 0x7F]).unwrap();

        let ctx = file_ctx();
        let params = json!({ "path": path.to_str().unwrap(), "encoding": "base64" });
        let out = execute_action("std/file-read@v1", &params, &ctx, "step").await;
        assert!(out.success);
        assert_eq!(out.value["content"], "/wB/");
        assert_eq!(out.value["size"], 3);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_non_utf8_text_suggests_base64() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binary.bin");
        std::fs::write(&path, [0xFFu8, 0xFE]).unwrap();

        let ctx = file_ctx();
        let params = json!({ "path": path.to_str().unwrap() });
        let out = execute_action("std/file-read@v1", &params, &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("base64"), "{:?}", out.logs);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_missing_path_and_missing_file_error() {
        let ctx = file_ctx();

        let out = execute_action("std/file-read@v1", &json!({}), &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("'path' is required"));

        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": "/nonexistent/nope.txt" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("cannot read file"));

        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": "x", "encoding": "hex" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("invalid encoding"));
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_alias_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alias.txt");
        std::fs::write(&path, "x").unwrap();
        let ctx = file_ctx();
        let out = execute_action(
            "file-read",
            &json!({ "path": path.to_str().unwrap() }),
            &ctx,
            "s",
        )
        .await;
        assert!(out.success);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_writes_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");
        let ctx = file_ctx();

        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": path.to_str().unwrap(), "content": "first" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["size"], 5);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");

        // Default mode overwrites.
        execute_action(
            "std/file-write@v1",
            &json!({ "path": path.to_str().unwrap(), "content": "second" }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_append_mode_accumulates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.txt");
        let ctx = file_ctx();
        for line in ["one\n", "two\n"] {
            execute_action(
                "std/file-write@v1",
                &json!({ "path": path.to_str().unwrap(), "content": line, "append": true }),
                &ctx,
                "step",
            )
            .await;
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_base64_decodes_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob.bin");
        let ctx = file_ctx();
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": path.to_str().unwrap(), "content": "/wB/", "encoding": "base64" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert_eq!(std::fs::read(&path).unwrap(), vec![0xFFu8, 0x00, 0x7F]);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_interpolates_content_from_previous_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resp.json");
        let mut ctx = file_ctx();
        ctx.set("resp", json!({ "body": "{\"ok\":true}" }));

        // The killer use case: persist a previous step's response body.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": path.to_str().unwrap(), "content": "${{ resp.body }}" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"ok\":true}");
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_then_read_revalidates_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roundtrip.txt");
        let ctx = file_ctx();
        let p = path.to_str().unwrap();

        std::fs::write(&path, "old-content").unwrap();
        let read1 = execute_action("std/file-read@v1", &json!({ "path": p }), &ctx, "r").await;
        assert_eq!(read1.value["content"], "old-content");

        // A write changes (mtime, len) → the read cache must not serve stale.
        execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "content": "new-content!" }),
            &ctx,
            "w",
        )
        .await;
        let read2 = execute_action("std/file-read@v1", &json!({ "path": p }), &ctx, "r").await;
        assert_eq!(read2.value["content"], "new-content!");
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_expands_generator_tokens_in_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gen.txt");
        let ctx = file_ctx();
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": path.to_str().unwrap(), "content": "run-${seq}" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "run-1");
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_rejects_bad_params() {
        let ctx = file_ctx();
        for (params, needle) in [
            (json!({ "content": "x" }), "'path' is required"),
            (json!({ "path": "/tmp/x" }), "'content' is required"),
            (
                json!({ "path": "/tmp/x", "content": "x", "encoding": "hex" }),
                "invalid encoding",
            ),
            (
                json!({ "path": "/tmp/x", "content": "not base64!!!", "encoding": "base64" }),
                "invalid base64",
            ),
            (
                json!({ "path": "/nonexistent-dir/x", "content": "x" }),
                "cannot write file",
            ),
        ] {
            let out = execute_action("std/file-write@v1", &params, &ctx, "step").await;
            assert!(!out.success, "params should fail: {params}");
            assert!(out.logs[0].1.contains(needle), "{:?}", out.logs);
        }
    }

    // -----------------------------------------------------------------
    // Filesystem confinement (allow_file_actions / fs_root)
    // -----------------------------------------------------------------

    /// `fs_root`-confined context used by the confinement tests.
    fn confined_ctx(root: &std::path::Path) -> Context {
        let mut ctx = file_ctx();
        ctx.fs_root = Some(root.to_path_buf());
        ctx
    }

    /// Fail-closed default: without `allow_file_actions` the file actions
    /// must refuse even a perfectly readable file.
    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_rejected_when_file_actions_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, "top secret").unwrap();

        let ctx = Context::new();
        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": path.to_str().unwrap() }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("file actions disabled"),
            "{:?}",
            out.logs
        );

        // Same gate for writes and multipart file parts.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": path.to_str().unwrap(), "content": "x" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("file actions disabled"),
            "{:?}",
            out.logs
        );

        let out = execute_action(
            "std/http@v1",
            &json!({ "url": "http://127.0.0.1:1/upload",
                      "multipart": [ { "name": "f", "file": path.to_str().unwrap() } ] }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("file actions disabled"),
            "{:?}",
            out.logs
        );
        assert!(out.http_sample.is_none(), "no request must be attempted");
    }

    /// A `../` escape out of `fs_root` is rejected: the candidate is
    /// canonicalized before comparison, so traversal never resolves.
    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_rejects_path_traversal_escape_when_confined() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("jail");
        std::fs::create_dir(&root).unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "top secret").unwrap();

        let ctx = confined_ctx(&root);
        let escape = root.join("..").join("secret.txt");
        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": escape.to_str().unwrap() }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("escapes fs_root"), "{:?}", out.logs);
    }

    /// Writes canonicalize the *parent* directory (the target may not exist
    /// yet) — an escaping write is rejected before anything is created.
    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_rejects_path_traversal_escape_when_confined() {
        let dir = tempfile::tempdir().unwrap();
        let escape = dir
            .path()
            .join("..")
            .join(format!("perfscale-escape-{}.txt", uuid::Uuid::new_v4()));

        let ctx = confined_ctx(dir.path());
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": escape.to_str().unwrap(), "content": "pwned" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("escapes fs_root"), "{:?}", out.logs);
        assert!(!escape.exists(), "nothing must be written outside fs_root");
    }

    /// Inside `fs_root` the actions work normally (and the read path is
    /// canonicalized to the real location).
    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_actions_allowed_inside_fs_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.txt");
        std::fs::write(&path, "inside").unwrap();

        let ctx = confined_ctx(dir.path());
        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": path.to_str().unwrap() }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["content"], "inside");

        let new_path = dir.path().join("subdir").join("new.txt");
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": new_path.to_str().unwrap(), "content": "written" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(std::fs::read_to_string(&new_path).unwrap(), "written");
    }

    // -----------------------------------------------------------------
    // std/read-json@v1, and `query` on the file actions
    // -----------------------------------------------------------------

    fn json_disk_reads() -> u64 {
        super::super::json_doc::JSON_DISK_READS.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn read_json_parses_and_caches_by_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.json");
        std::fs::write(&path, r#"{"posts":[{"id":7},{"id":9}]}"#).unwrap();

        let ctx = file_ctx();
        let params = json!({ "file": path.to_str().unwrap() });
        let before = json_disk_reads();
        let first = execute_action("std/read-json@v1", &params, &ctx, "step").await;
        let second = execute_action("std/read-json@v1", &params, &ctx, "step").await;
        assert!(first.success && second.success, "{:?}", first.logs);
        assert_eq!(first.value, json!({ "posts": [{ "id": 7 }, { "id": 9 }] }));
        assert_eq!(
            json_disk_reads() - before,
            1,
            "the second call must be a cache hit"
        );

        // Touching the file (mtime/size change) revalidates the cache.
        std::fs::write(&path, r#"{"posts":[]}"#).unwrap();
        let third = execute_action("std/read-json@v1", &params, &ctx, "step").await;
        assert_eq!(third.value, json!({ "posts": [] }));
        assert_eq!(json_disk_reads() - before, 2);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn read_json_query_extracts_and_tolerates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feed.json");
        std::fs::write(&path, r#"{"posts":[{"id":7},{"id":9}]}"#).unwrap();

        let ctx = file_ctx();
        let file = path.to_str().unwrap();
        // Dot-number and bracket syntax are the same path.
        for query in [".posts[1].id", "posts.1.id"] {
            let out = execute_action(
                "std/read-json@v1",
                &json!({ "file": file, "query": query }),
                &ctx,
                "step",
            )
            .await;
            assert!(out.success, "{query}: {:?}", out.logs);
            assert_eq!(out.value, json!(9), "{query}");
        }
        // A mandatory miss names the failing segment and fails the step.
        let out = execute_action(
            "std/read-json@v1",
            &json!({ "file": file, "query": ".users[0].id" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains(".users"), "{:?}", out.logs);
        // A tolerant miss is a null output, still a success.
        let out = execute_action(
            "std/read-json@v1",
            &json!({ "file": file, "query": ".users?[0].id" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        assert_eq!(out.value, Value::Null);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn read_json_rejects_invalid_json_and_requires_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, "{not json").unwrap();

        let ctx = file_ctx();
        let out = execute_action(
            "std/read-json@v1",
            &json!({ "file": path.to_str().unwrap() }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("not valid JSON"), "{:?}", out.logs);

        let out = execute_action("std/read-json@v1", &json!({}), &ctx, "step").await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("'file' is required"),
            "{:?}",
            out.logs
        );

        // Fail-closed without allow_file_actions, like the other file actions.
        let out = execute_action(
            "std/read-json@v1",
            &json!({ "file": path.to_str().unwrap() }),
            &Context::new(),
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("file actions disabled"),
            "{:?}",
            out.logs
        );
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_read_query_extracts_from_json_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.json");
        std::fs::write(&path, r#"{"meta":{"total":3},"items":["a","b"]}"#).unwrap();

        let ctx = file_ctx();
        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": path.to_str().unwrap(), "query": ".meta.total" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        assert_eq!(out.value, json!(3));
        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": path.to_str().unwrap(), "query": ".items[1]" }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!("b"));
        // Missing mandatory path fails and names the segment.
        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": path.to_str().unwrap(), "query": ".items[9]" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("[9]"), "{:?}", out.logs);

        // Content that is not JSON fails the step when `query` is set.
        let text = dir.path().join("plain.txt");
        std::fs::write(&text, "not json").unwrap();
        let out = execute_action(
            "std/file-read@v1",
            &json!({ "path": text.to_str().unwrap(), "query": ".x" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("not valid JSON"), "{:?}", out.logs);
    }

    #[tokio::test]
    #[serial_test::file_serial(file_actions)]
    async fn file_write_query_sets_at_path_read_modify_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, r#"{"users":[{"name":"ann"}],"count":1}"#).unwrap();

        let ctx = file_ctx();
        let p = path.to_str().unwrap();
        // Overwrite a leaf in place; JSON content is stored as JSON.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "query": ".users[0].name", "content": "\"bob\"" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        // Create intermediate objects like jq.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "query": ".meta.tags[0]", "content": "fast" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        // Append at index == len.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "query": ".users[1]", "content": "{\"name\":\"cat\"}" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            doc,
            json!({
                "users": [{ "name": "bob" }, { "name": "cat" }],
                "count": 1,
                "meta": { "tags": ["fast"] },
            })
        );
        // Non-JSON content is stored as a string.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "query": ".count", "content": "two" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["count"], json!("two"));

        // Out of bounds beyond len errors; append/base64 combos are rejected.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "query": ".users[5]", "content": "1" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("out of bounds"), "{:?}", out.logs);
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "query": ".count", "content": "1", "append": true }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);

        // A missing file starts from an empty document.
        let fresh = dir.path().join("fresh.json");
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": fresh.to_str().unwrap(), "query": ".a.b", "content": "1" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&fresh).unwrap()).unwrap();
        assert_eq!(doc, json!({ "a": { "b": 1 } }));

        // Without `query` the write behavior is unchanged.
        let out = execute_action(
            "std/file-write@v1",
            &json!({ "path": p, "content": "plain overwrite" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "plain overwrite");
    }

    // -----------------------------------------------------------------
    // std/sleep@v1
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn sleep_action_uses_ms_param() {
        let ctx = Context::new();
        let start = crate::rt::Instant::now();
        let out = execute_action("std/sleep@v1", &json!({ "ms": 10 }), &ctx, "step").await;
        assert!(start.elapsed() >= StdDuration::from_millis(10));
        assert!(out.success);
        assert!(out.logs[0].1.contains("sleep 10ms"));
    }

    #[tokio::test]
    async fn sleep_action_uses_seconds_param() {
        let ctx = Context::new();
        let out = execute_action("std/sleep@v1", &json!({ "seconds": 0.01 }), &ctx, "step").await;
        assert!(out.logs[0].1.contains("sleep 10ms"));
    }

    #[tokio::test]
    async fn sleep_action_expands_tokens_in_string_params() {
        let ctx = Context::new();
        let out = execute_action(
            "std/sleep@v1",
            &json!({ "ms": "${rand(5,5)}" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert!(out.logs[0].1.contains("sleep 5ms"), "{:?}", out.logs);
        let out =
            execute_action("std/sleep@v1", &json!({ "seconds": "0.005" }), &ctx, "step").await;
        assert!(out.logs[0].1.contains("sleep 5ms"), "{:?}", out.logs);
    }

    #[tokio::test]
    async fn sleep_action_rejects_non_numeric_strings() {
        let ctx = Context::new();
        let out = execute_action("std/sleep@v1", &json!({ "ms": "soon" }), &ctx, "step").await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("`ms` must be a number"),
            "{:?}",
            out.logs
        );
        let out = execute_action("std/sleep@v1", &json!({ "ms": -5 }), &ctx, "step").await;
        assert!(!out.success);
    }

    // -----------------------------------------------------------------
    // std/random@v1
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn random_action_returns_numbers_in_bounds() {
        let ctx = Context::new();
        for _ in 0..50 {
            let out = execute_action(
                "std/random@v1",
                &json!({ "type": "integer", "min": -2, "max": 2 }),
                &ctx,
                "step",
            )
            .await;
            assert!(out.success, "{:?}", out.logs);
            let value = out.value.as_i64().unwrap();
            assert!((-2..=2).contains(&value));

            let out = execute_action(
                "std/random@v1",
                &json!({ "type": "float", "min": -1, "max": 1 }),
                &ctx,
                "step",
            )
            .await;
            assert!(out.success, "{:?}", out.logs);
            let value = out.value.as_f64().unwrap();
            assert!((-1.0..1.0).contains(&value));
        }
        let out = execute_action(
            "std/random@v1",
            &json!({ "type": "float", "min": 1, "max": 1 }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!(1.0));
    }

    #[tokio::test]
    async fn random_action_is_deterministic_under_seed() {
        let params = json!({ "type": "float", "min": 0, "max": 1 });
        let mut left = Context::new();
        left.run_seed = Some(42);
        left.vu_id = 7;
        let mut right = Context::new();
        right.run_seed = Some(42);
        right.vu_id = 7;
        for _ in 0..4 {
            let a = execute_action("std/random@v1", &params, &left, "step").await;
            let b = execute_action("std/random@v1", &params, &right, "step").await;
            assert_eq!(a.value, b.value);
        }
    }

    #[tokio::test]
    async fn random_action_rejects_invalid_type_and_bounds() {
        let ctx = Context::new();
        for params in [
            json!({}),
            json!({ "type": "decimal", "min": 0, "max": 1 }),
            json!({ "type": "integer", "min": 0.5, "max": 2 }),
            json!({ "type": "integer", "min": 2, "max": 1 }),
            json!({ "type": "float", "min": 2, "max": 1 }),
        ] {
            let out = execute_action("std/random@v1", &params, &ctx, "step").await;
            assert!(!out.success, "{params} should fail");
        }
    }

    // -----------------------------------------------------------------
    // std/pick@v1
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn pick_by_index_wraps_and_random_stays_in_range() {
        let ctx = Context::new();
        let from = json!([{ "id": 1 }, { "id": 2 }, { "id": 3 }]);
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": from, "index": 4 }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert_eq!(out.value, json!({ "id": 2 }));

        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": from, "index": 4, "index_offset": -1 }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!({ "id": 1 }));
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": from, "index": 0, "index_offset": -1 }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!({ "id": 3 }));

        // A JSON string source (an interpolated response body) and a string index.
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": "[10,20]", "index": "3" }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!(20));
        for _ in 0..20 {
            let out = execute_action("std/pick@v1", &json!({ "from": from }), &ctx, "step").await;
            let id = out.value["id"].as_u64().unwrap();
            assert!((1..=3).contains(&id));
        }
    }

    #[tokio::test]
    async fn pick_rejects_bad_sources() {
        let ctx = Context::new();
        for params in [
            json!({}),
            json!({ "from": [] }),
            json!({ "from": "not json" }),
            json!({ "from": [1], "file": "x.json" }),
            json!({ "from": [1], "index": "-1" }),
        ] {
            let out = execute_action("std/pick@v1", &params, &ctx, "step").await;
            assert!(!out.success, "{params} should fail");
        }
    }

    #[tokio::test]
    async fn pick_from_file_needs_file_actions_and_caches_parsed_array() {
        let dir = std::env::temp_dir().join(format!("perfscale-pick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tokens.json");
        std::fs::write(&path, r#"[{"token":"a"},{"token":"b"}]"#).unwrap();
        let params = json!({ "file": path.to_string_lossy(), "index": 1 });

        let denied = execute_action("std/pick@v1", &params, &Context::new(), "step").await;
        assert!(!denied.success);

        let mut ctx = Context::new();
        ctx.allow_file_actions = true;
        let out = execute_action("std/pick@v1", &params, &ctx, "step").await;
        assert!(out.success, "{:?}", out.logs);
        assert_eq!(out.value, json!({ "token": "b" }));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn pick_by_key_selects_from_object() {
        let ctx = Context::new();
        let from =
            json!({ "dev": "https://dev.example.com", "stage": "https://stage.example.com" });
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": from, "key": "stage" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert_eq!(out.value, json!("https://stage.example.com"));

        // A JSON string source and a numeric key (canonicalised to a string).
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": "{\"1\":\"one\"}", "key": 1 }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!("one"));
    }

    #[tokio::test]
    async fn pick_rejects_key_and_index_misuse() {
        let ctx = Context::new();
        for params in [
            json!({ "from": { "a": 1 }, "key": "missing" }),
            json!({ "from": { "a": 1 } }),
            json!({ "from": { "a": 1 }, "index": 0 }),
            json!({ "from": { "a": 1 }, "key": "a", "index": 0 }),
            json!({ "from": [1, 2], "key": "a" }),
            json!({ "from": { "a": 1 }, "key": true }),
        ] {
            let out = execute_action("std/pick@v1", &params, &ctx, "step").await;
            assert!(!out.success, "{params} should fail");
        }
    }

    #[tokio::test]
    async fn pick_remap_renames_fields_of_picked_object() {
        let ctx = Context::new();
        // After an array pick: unmapped fields stay, sources are removed.
        let out = execute_action(
            "std/pick@v1",
            &json!({
                "from": [{ "id": 1, "name": "ann", "age": 30 }],
                "index": 0,
                "remap": { "id": "user_id", "name": "username" },
            }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert_eq!(
            out.value,
            json!({ "user_id": 1, "username": "ann", "age": 30 })
        );

        // After a key selection from an object source.
        let out = execute_action(
            "std/pick@v1",
            &json!({
                "from": { "u1": { "id": 7, "tag": "x" } },
                "key": "u1",
                "remap": { "id": "user_id" },
            }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!({ "user_id": 7, "tag": "x" }));
    }

    #[tokio::test]
    async fn pick_remap_whole_object_without_selection() {
        let ctx = Context::new();
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": { "id": 1, "keep": true }, "remap": { "id": "uid" } }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert_eq!(out.value, json!({ "uid": 1, "keep": true }));

        // Same from a JSON string source.
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": "{\"id\":1}", "remap": { "id": "uid" } }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!({ "uid": 1 }));

        // A swap of two field names.
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": { "a": 1, "b": 2 }, "remap": { "a": "b", "b": "a" } }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!({ "a": 2, "b": 1 }));

        // source == destination is a no-op.
        let out = execute_action(
            "std/pick@v1",
            &json!({ "from": { "a": 1 }, "remap": { "a": "a" } }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!({ "a": 1 }));
    }

    #[tokio::test]
    async fn pick_remap_rejects_bad_remaps() {
        let ctx = Context::new();
        for params in [
            // Missing source field.
            json!({ "from": { "a": 1 }, "remap": { "nope": "x" } }),
            // Non-string / empty destinations.
            json!({ "from": { "a": 1 }, "remap": { "a": 1 } }),
            json!({ "from": { "a": 1 }, "remap": { "a": "" } }),
            // Duplicate destinations.
            json!({ "from": { "a": 1, "b": 2 }, "remap": { "a": "x", "b": "x" } }),
            // Destination collides with a field that is not renamed.
            json!({ "from": { "a": 1, "b": 2 }, "remap": { "a": "b" } }),
            // A no-op rename stays in place and cannot mask a collision.
            json!({ "from": { "a": 1, "b": 2 }, "remap": { "a": "a", "b": "a" } }),
            json!({ "from": { "a": 1, "b": 2 }, "remap": { "a": "b", "b": "b" } }),
            // remap on a non-object picked value.
            json!({ "from": [1, 2], "index": 0, "remap": { "a": "b" } }),
            json!({ "from": { "k": "v" }, "key": "k", "remap": { "a": "b" } }),
            // remap itself is not an object.
            json!({ "from": { "a": 1 }, "remap": "a:b" }),
        ] {
            let out = execute_action("std/pick@v1", &params, &ctx, "step").await;
            assert!(!out.success, "{params} should fail");
        }
    }

    #[tokio::test]
    async fn pick_from_file_object_supports_key_and_direct_remap() {
        let dir = std::env::temp_dir().join(format!("perfscale-pick-obj-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("envs.json");
        std::fs::write(
            &path,
            r#"{"dev":{"url":"https://dev"},"stage":{"url":"https://stage"}}"#,
        )
        .unwrap();
        let mut ctx = Context::new();
        ctx.allow_file_actions = true;

        let out = execute_action(
            "std/pick@v1",
            &json!({ "file": path.to_string_lossy(), "key": "dev" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success, "{:?}", out.logs);
        assert_eq!(out.value, json!({ "url": "https://dev" }));

        let out = execute_action(
            "std/pick@v1",
            &json!({ "file": path.to_string_lossy(), "key": "stage", "remap": { "url": "base_url" } }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.value, json!({ "base_url": "https://stage" }));

        let out = execute_action(
            "std/pick@v1",
            &json!({ "file": path.to_string_lossy(), "remap": { "dev": "development" } }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(
            out.value,
            json!({ "development": { "url": "https://dev" }, "stage": { "url": "https://stage" } })
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // -----------------------------------------------------------------
    // std/log@v1
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn log_action_emits_message() {
        let ctx = Context::new();
        let out = execute_action(
            "std/log@v1",
            &json!({ "message": "hi there" }),
            &ctx,
            "step",
        )
        .await;
        assert!(out.success);
        assert_eq!(out.logs[0].1, "hi there");
    }

    #[tokio::test]
    async fn log_action_defaults_to_empty_message() {
        let ctx = Context::new();
        let out = execute_action("std/log@v1", &json!({}), &ctx, "step").await;
        assert_eq!(out.logs[0].1, "");
    }

    // -----------------------------------------------------------------
    // Dispatch
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn execute_action_supports_short_aliases() {
        let ctx = Context::new();
        let out = execute_action("log", &json!({ "message": "via alias" }), &ctx, "step").await;
        assert_eq!(out.logs[0].1, "via alias");
    }

    #[tokio::test]
    async fn execute_action_unknown_action_fails() {
        let ctx = Context::new();
        let out = execute_action("does/not@exist", &json!({}), &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("unknown action"));
    }

    #[tokio::test]
    async fn execute_action_interpolates_params_before_dispatch() {
        let mut ctx = Context::new();
        ctx.set("name", json!("world"));
        let out = execute_action(
            "std/log@v1",
            &json!({ "message": "hello ${{ name }}" }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.logs[0].1, "hello world");
    }

    #[tokio::test]
    async fn execute_action_interpolates_nested_objects_and_arrays() {
        let mut ctx = Context::new();
        ctx.set("resp", json!({ "status": 201, "body": "tok-42" }));
        // GitHub-Actions-style placeholders anywhere in the value tree —
        // nested objects (headers) and array elements alike.
        let out = execute_action(
            "std/log@v1",
            &json!({
                "message": "status=${{ resp.status }}",
                "extra": { "auth": "Bearer ${{ resp.body }}" },
                "list": ["${{ resp.status }}", "plain"],
            }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.logs[0].1, "status=201");
    }

    // -----------------------------------------------------------------
    // has_placeholder — the hot-path gate that skips interpolation
    // -----------------------------------------------------------------

    #[test]
    fn has_placeholder_finds_placeholders_at_any_depth() {
        assert!(has_placeholder(&json!("${{ x }}")));
        assert!(has_placeholder(&json!({ "a": { "b": "${{ x.y }}" } })));
        assert!(has_placeholder(&json!({ "a": ["plain", "${{ x }}"] })));
        // Unterminated opener still counts — interpolate() decides what to
        // do with it; the gate must never skip a candidate.
        assert!(has_placeholder(&json!("broken ${{ oops")));
    }

    #[test]
    fn has_placeholder_false_for_plain_params() {
        assert!(!has_placeholder(&json!({
            "method": "POST",
            "url": "https://api.example.com/items?x=1",
            "headers": { "x-api-key": "secret" },
            "body": { "n": 3, "flag": true, "note": "no vars here, ${ not enough }" },
            "list": [1, "two", null],
        })));
    }

    #[tokio::test]
    async fn plain_params_pass_through_unchanged() {
        // No placeholders → the borrow-only fast path; output must be
        // byte-identical to what interpolation would have produced.
        let ctx = Context::new();
        let out = execute_action(
            "std/log@v1",
            &json!({ "message": "plain text with $ and { braces }" }),
            &ctx,
            "step",
        )
        .await;
        assert_eq!(out.logs[0].1, "plain text with $ and { braces }");
    }

    // -----------------------------------------------------------------
    // std/child_process@v1 / std/kill_process@v1
    // -----------------------------------------------------------------

    /// Process actions are fail-closed without `allow_process_actions`; the
    /// tests below exercise the actions themselves, so they opt in and share
    /// a real registry (like the runner seeds it).
    #[cfg(unix)]
    fn process_ctx() -> (
        Context,
        std::sync::Arc<crate::step::process::ProcessRegistry>,
    ) {
        let registry = std::sync::Arc::new(crate::step::process::ProcessRegistry::new());
        let mut ctx = Context::new();
        ctx.allow_process_actions = true;
        ctx.processes = Some(std::sync::Arc::clone(&registry));
        (ctx, registry)
    }

    #[tokio::test]
    async fn child_process_rejected_when_process_actions_disabled() {
        let ctx = Context::new();
        let out = execute_action(
            "std/child_process@v1",
            &json!({ "command": "sh", "args": ["-c", "sleep 1"] }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("allow_process_actions"),
            "{:?}",
            out.logs
        );
    }

    #[tokio::test]
    async fn kill_process_rejected_when_process_actions_disabled() {
        let ctx = Context::new();
        let out = execute_action(
            "std/kill_process@v1",
            &json!({ "name": "anything" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("allow_process_actions"),
            "{:?}",
            out.logs
        );
    }

    #[tokio::test]
    async fn child_process_rejected_without_a_registry() {
        // Opted in, but no native run seeded a registry into this context.
        let mut ctx = Context::new();
        ctx.allow_process_actions = true;
        let out = execute_action(
            "std/child_process@v1",
            &json!({ "command": "sh", "args": ["-c", "sleep 1"] }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(
            out.logs[0].1.contains("no process registry"),
            "{:?}",
            out.logs
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_process_reports_output_shape_and_registers_by_step_name() {
        let (ctx, registry) = process_ctx();
        let out = execute_action(
            "std/child_process@v1",
            &json!({
                "command": "sh",
                "args": ["-c", "echo ready; sleep 60"],
                "waitUntil": { "stdout_contains": "ready", "timeout": "5s" },
            }),
            &ctx,
            "keeper",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);

        let pid = out.value["pid"].as_u64().unwrap() as u32;
        assert!(pid > 0);
        assert_eq!(out.value["ppid"], json!(std::process::id()));
        assert_eq!(out.value["pgid"], out.value["pid"]);
        assert!(out.value["stdout"].as_str().unwrap().contains("ready"));
        assert_eq!(out.value["restart_count"], 0);
        assert!(registry.get("keeper").is_some());

        registry.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_process_wait_until_timeout_continue_still_succeeds() {
        let (ctx, registry) = process_ctx();
        let out = execute_action(
            "std/child_process@v1",
            &json!({
                "command": "sh",
                "args": ["-c", "sleep 60"],
                "waitUntil": {
                    "stdout_contains": "never printed",
                    "timeout": "1s",
                    "on_timeout": "continue",
                },
            }),
            &ctx,
            "slow",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert!(out
            .logs
            .iter()
            .any(|(_, t)| t.contains("on_timeout: continue")));

        registry.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_process_wait_until_failure_fails_the_step() {
        let (ctx, registry) = process_ctx();
        let out = execute_action(
            "std/child_process@v1",
            &json!({
                "command": "sh",
                "args": ["-c", "echo boom >&2; exit 3"],
                "waitUntil": { "stdout_contains": "never", "timeout": "10s" },
            }),
            &ctx,
            "early",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("waitUntil"), "{:?}", out.logs);
        assert!(out.logs[0].1.contains("exited"), "{:?}", out.logs);

        registry.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_process_validates_params_before_spawning() {
        let (ctx, registry) = process_ctx();
        for (params, needle) in [
            (
                json!({ "args": ["-c", "sleep 1"] }),
                "'command' is required",
            ),
            (
                json!({ "command": "sh", "restart": "sometimes" }),
                "invalid restart",
            ),
            (json!({ "command": "sh", "port": 70000 }), "'port' must be"),
            (
                json!({ "command": "sh", "waitUntil": "nonsense" }),
                "invalid waitUntil",
            ),
            (
                json!({ "command": "perfscale-no-such-binary-xyz" }),
                "failed to spawn",
            ),
        ] {
            let out = execute_action("std/child_process@v1", &params, &ctx, "step").await;
            assert!(!out.success, "params should fail: {params}");
            assert!(out.logs[0].1.contains(needle), "{:?}", out.logs);
        }
        // None of the failures may have registered a process.
        assert!(registry.get("step").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_process_by_name_stops_the_registered_process() {
        let (ctx, registry) = process_ctx();
        let spawned = execute_action(
            "std/child_process@v1",
            &json!({ "command": "sleep", "args": ["300"] }),
            &ctx,
            "svc",
        )
        .await;
        assert!(spawned.success, "logs: {:?}", spawned.logs);
        let pid = spawned.value["pid"].as_u64().unwrap();

        let out = execute_action(
            "std/kill_process@v1",
            &json!({ "name": "svc", "grace_ms": 5000 }),
            &ctx,
            "stop-svc",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["pid"], json!(pid));
        assert_eq!(out.value["signal"], "TERM");
        // SIGTERM kills → no exit code to collect.
        assert!(out.value["exit_code"].is_null());

        registry.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_process_by_name_targets_the_current_pid_after_restart() {
        let (ctx, registry) = process_ctx();
        let spawned = execute_action(
            "std/child_process@v1",
            &json!({
                "command": "sh",
                "args": ["-c", "sleep 1"],
                "restart": "always",
                "max_restarts": 100,
                "backoff_ms": 20,
            }),
            &ctx,
            "svc",
        )
        .await;
        assert!(spawned.success, "logs: {:?}", spawned.logs);
        let first_pid = spawned.value["pid"].as_u64().unwrap();

        // Wait for a restart so the registry pid differs from the snapshot's.
        // The count flips before the backoff, the pid after the respawn —
        // wait for both so we never sample the stale pid mid-restart.
        let mp = registry.get("svc").unwrap();
        let deadline = crate::rt::Instant::now() + StdDuration::from_secs(10);
        loop {
            let snap = mp.snapshot();
            let count = snap["restart_count"].as_u64().unwrap();
            let pid = snap["pid"].as_u64().unwrap();
            if count >= 1 && pid != first_pid {
                break;
            }
            assert!(crate::rt::Instant::now() < deadline, "never restarted");
            crate::rt::time::sleep(StdDuration::from_millis(25)).await;
        }
        let current_pid = mp.snapshot()["pid"].as_u64().unwrap();
        assert_ne!(current_pid, first_pid);

        let out = execute_action(
            "std/kill_process@v1",
            &json!({ "name": "svc", "signal": "KILL" }),
            &ctx,
            "stop-svc",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        // The kill hit the *current* pid, not the one captured at spawn time.
        assert_eq!(out.value["pid"], json!(current_pid));

        registry.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_process_by_raw_pid_is_best_effort() {
        let (ctx, registry) = process_ctx();
        let spawned = execute_action(
            "std/child_process@v1",
            &json!({ "command": "sleep", "args": ["300"] }),
            &ctx,
            "svc",
        )
        .await;
        let pid = spawned.value["pid"].as_u64().unwrap();

        let out = execute_action(
            "std/kill_process@v1",
            &json!({ "pid": pid, "tree": false }),
            &ctx,
            "stop-raw",
        )
        .await;
        assert!(out.success, "logs: {:?}", out.logs);
        assert_eq!(out.value["pid"], json!(pid));
        assert!(out.value["exit_code"].is_null());

        registry.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_process_validates_params() {
        let (ctx, registry) = process_ctx();
        // Neither name nor pid.
        let out = execute_action("std/kill_process@v1", &json!({}), &ctx, "step").await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("'name' or 'pid' is required"));
        // Unknown registry name.
        let out = execute_action(
            "std/kill_process@v1",
            &json!({ "name": "ghost" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("no managed process named 'ghost'"));
        // Unknown signal name.
        let spawned = execute_action(
            "std/child_process@v1",
            &json!({ "command": "sleep", "args": ["300"] }),
            &ctx,
            "svc",
        )
        .await;
        assert!(spawned.success);
        let out = execute_action(
            "std/kill_process@v1",
            &json!({ "name": "svc", "signal": "WAT" }),
            &ctx,
            "step",
        )
        .await;
        assert!(!out.success);
        assert!(out.logs[0].1.contains("unknown signal"), "{:?}", out.logs);

        registry.shutdown_all().await;
    }
}
