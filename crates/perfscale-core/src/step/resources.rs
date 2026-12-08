//! Live-connection registry — stateful resources that span steps.
//!
//! `Context.vars` holds only JSON, so an open WebSocket or gRPC channel
//! cannot live there. Instead, `std/ws-connect@v1` / `std/grpc-connect@v1`
//! park the socket/channel here and return a JSON-safe **Connection ID**
//! (`"ws-1"`, `"grpc-1"`, …); later steps look it up by that id. The gRPC
//! family additionally parks open streams (`"grpcs-1"`, …) and caches
//! reflection-fetched schemas per URL. The DB family parks connection pools
//! (`"db-1"`, …) — or, in `per-query` mode, just the parsed connect config
//! (no live connection; each `std/db-query@v1` connects fresh).
//!
//! The parking itself — id minting, take/put_back, iteration-end drain — is
//! generic over the handle type and lives in the [`perfscale-connection`]
//! crate ([`ConnectionRegistry`]); this module keeps the family handle
//! types, their [`Connection`] glue (labels for log lines), and the
//! reflection schema cache, which is not connection state and must survive
//! the drain.
//!
//! Scope: one VU iteration. The runner drains the registry after every
//! iteration, dropping whatever a scenario left open — an abrupt TCP drop, no
//! Close handshake (use `std/ws-close@v1` for a graceful shutdown). A Live
//! Connection therefore never outlives its iteration, and ids never leak
//! across iterations or VUs. **Exception:** DB and raw-socket connections with
//! `scope: vu` survive the iteration drain (see [`Resources::drain`] /
//! [`Resources::drain_vu`]) and are dropped when the VU exits.
//!
//! Steps within a VU run strictly sequentially, so the registry hands a
//! connection out by *removing* it (`take`) and expects it back (`put_back`)
//! — no lock is ever held across an `.await`, and a scenario that somehow
//! references one id twice concurrently gets a clean "unknown id" error
//! instead of a deadlock.

use crate::rt::Instant;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Mutex};

use perfscale_connection::ExtensionRegistries;
use perfscale_connection::{Connection, ConnectionRegistry};
#[cfg(not(target_arch = "wasm32"))]
use prost_reflect::{DescriptorPool, DynamicMessage, MethodDescriptor};
#[cfg(not(target_arch = "wasm32"))]
use tokio::net::TcpStream;
#[cfg(not(target_arch = "wasm32"))]
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
#[cfg(not(target_arch = "wasm32"))]
use tonic::transport::Channel;

use crate::generate::Gen;

#[cfg(not(target_arch = "wasm32"))]
/// A connected WebSocket, plain or TLS.
pub(crate) type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
/// wasm32: the host's WebSocket behind the same Stream/Sink of messages.
#[cfg(target_arch = "wasm32")]
pub(crate) type WsStream = super::wasm::ws::JsWs;

/// One live WebSocket plus the per-connection state that must survive between
/// steps.
pub(crate) struct WsConn {
    pub stream: WsStream,
    /// Target URL, kept for log lines.
    pub url: String,
    /// `${…}` generator — `${seq}` keeps counting across send steps on the
    /// same connection.
    pub generator: Gen,
    /// When the last `ws-send` finished writing, so a following `ws-recv`
    /// with an until-condition can report the send→match Message RTT.
    pub last_send: Option<Instant>,
    /// Data messages consumed incidentally by `ws-ping` while it waited for
    /// the pong. A later `ws-recv` drains these first, so nothing is lost.
    pub pending: std::collections::VecDeque<serde_json::Value>,
}

impl Connection for WsConn {
    fn label(&self) -> &str {
        &self.url
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) enum RawSocket {
    Tcp(TcpStream),
    Udp(tokio::net::UdpSocket),
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct RawConn {
    pub socket: RawSocket,
    pub addr: String,
    pub protocol: &'static str,
    pub vu_scoped: bool,
    pub fingerprint: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Connection for RawConn {
    fn label(&self) -> &str {
        &self.addr
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// One live gRPC channel (one HTTP/2 connection) plus its message schema.
///
/// gRPC has no sub-protocol negotiation, but the channel carries the
/// [`DescriptorPool`] the calls on it are decoded with, so `grpc-call` and
/// the `grpc-stream-*` family never need the schema parameters again.
pub(crate) struct GrpcConn {
    pub channel: Channel,
    /// Target URL as given (`grpc://` / `grpcs://`), kept for log lines.
    pub url: String,
    /// Message schema resolved at connect time (`descriptor_set` or
    /// `reflection: true`).
    pub pool: DescriptorPool,
    /// `${…}` generator — `${seq}` keeps counting across sends on the same
    /// channel (payload string leaves expand per call).
    pub generator: Gen,
    /// Metadata from `grpc-connect`, applied to every call on this channel;
    /// per-call metadata wins on key conflict.
    pub metadata: Vec<(String, String)>,
    /// Inbound message cap (bytes) for calls on this channel.
    pub max_recv_size: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl Connection for GrpcConn {
    fn label(&self) -> &str {
        &self.url
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// One open gRPC stream (client-streaming, bidi, or an in-progress
/// server-streaming call) parked between steps.
///
/// The RPC itself runs in a relay task spawned at open: it owns the tonic
/// response stream and forwards decoded messages (or the terminating
/// [`tonic::Status`]) over an mpsc channel. That decouples `stream-open`
/// from the server's initial-metadata timing — a client-streaming server
/// typically sends headers only after the client half-closes, so awaiting
/// them at open would deadlock the step sequence. A closed receiver means
/// the stream ended cleanly (status OK); an `Err` item is the final status.
pub(crate) struct GrpcStream {
    /// Request side — `Some` for client-streaming and bidi methods, `None`
    /// for server-streaming (whose single request was sent at open).
    pub sender: Option<tokio::sync::mpsc::Sender<DynamicMessage>>,
    /// Response side, fed by the relay task.
    pub receiver: tokio::sync::mpsc::Receiver<Result<DynamicMessage, tonic::Status>>,
    /// The method this stream is an instance of (kind, input/output types).
    pub method: MethodDescriptor,
    /// `${…}` generator — `${seq}` keeps counting across sends on the same
    /// stream (payload string leaves expand per send).
    pub generator: Gen,
    /// Channel URL, kept for log lines.
    pub url: String,
    /// When the last `grpc-stream-send` finished, so a following
    /// `grpc-stream-recv` with an until-condition can report the
    /// send→match Message RTT.
    pub last_send: Option<Instant>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Connection for GrpcStream {
    fn label(&self) -> &str {
        &self.url
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Database driver of a parked DB connection — kept for log lines and for
/// validating that a `dsn` matches the requested `driver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DbDriver {
    Postgres,
    MySql,
    Sqlite,
}

#[cfg(not(target_arch = "wasm32"))]
impl DbDriver {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            DbDriver::Postgres => "postgres",
            DbDriver::MySql => "mysql",
            DbDriver::Sqlite => "sqlite",
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// One live DB connection pool per driver (persistent mode). A pool of one
/// suffices for the strictly sequential steps of a VU, but `pool_size` can
/// raise it; `Pool::begin` yields a `'static` transaction handle, which is
/// what makes cross-step transactions storable here.
pub(crate) enum DbPool {
    Pg(sqlx::PgPool),
    My(sqlx::MySqlPool),
    Sqlite(sqlx::SqlitePool),
}

#[cfg(not(target_arch = "wasm32"))]
/// Parsed connect config for `mode: per-query` — no live connection is
/// held; every `std/db-query@v1` connects, runs, and closes.
pub(crate) enum DbProfile {
    Pg(sqlx::postgres::PgConnectOptions),
    My(sqlx::mysql::MySqlConnectOptions),
    Sqlite(sqlx::sqlite::SqliteConnectOptions),
}

#[cfg(not(target_arch = "wasm32"))]
/// An open transaction on a persistent connection, parked between
/// `std/db-tx-begin@v1` and its commit/rollback.
pub(crate) enum DbTx {
    Pg(sqlx::Transaction<'static, sqlx::Postgres>),
    My(sqlx::Transaction<'static, sqlx::MySql>),
    Sqlite(sqlx::Transaction<'static, sqlx::Sqlite>),
}

#[cfg(not(target_arch = "wasm32"))]
/// A pool connection held checked out across autocommit queries — the
/// per-query pool acquire/release would otherwise dominate a warm query's
/// wall time (see [`DbConn::held`]).
pub(crate) enum DbHeld {
    Pg(sqlx::pool::PoolConnection<sqlx::Postgres>),
    My(sqlx::pool::PoolConnection<sqlx::MySql>),
    Sqlite(sqlx::pool::PoolConnection<sqlx::Sqlite>),
}

#[cfg(not(target_arch = "wasm32"))]
/// One parked DB connection (or per-query profile) plus the state that must
/// survive between steps.
pub(crate) struct DbConn {
    pub driver: DbDriver,
    /// Sanitized `host:port/database` (or sqlite filename) for log lines —
    /// never the raw DSN, which can carry a password. `Arc<str>` so the hot
    /// query path clones a pointer, not the string.
    pub target: std::sync::Arc<str>,
    /// True for `mode: per-query` (transactions are rejected on these).
    pub per_query: bool,
    /// The connect step's `prepared` option: queries on this connection run
    /// as cached named statements (`persistent(true)`) instead of the
    /// pooler-safe unnamed default — see the `step::db` module doc.
    pub prepared: bool,
    pub state: DbState,
    /// Active transaction (persistent mode only); `std/db-query@v1` runs
    /// inside it while set.
    pub tx: Option<DbTx>,
    /// The pool connection autocommit queries run on, held checked out of
    /// the pool between queries (lazily acquired on the first `db-query`,
    /// returned for `db-tx-begin`, `db-close`, and the pooler-wrapped
    /// Postgres path). Holding it skips a pool acquire + release per query —
    /// under load that bookkeeping (semaphore, idle queue, the spawned
    /// return task) cost more wall time than the query itself.
    pub held: Option<DbHeld>,
    /// Learned at runtime (Postgres autocommit only): the endpoint is a
    /// transaction-mode pooler (PgBouncer/Supavisor) that splits one
    /// extended-protocol exchange across backends, so autocommit queries on
    /// this connection run inside BEGIN/COMMIT to pin the backend. Set on
    /// the first pooler-split error; never set for direct connections.
    pub wrap_tx: bool,
    /// `scope: vu` on the connect step: the connection survives the
    /// iteration-end drain and lives until the VU exits (see
    /// [`Resources::drain`]). Default (`scope: iteration`) drains with the
    /// iteration like every other live connection.
    pub vu_scoped: bool,
    /// Hash of the full connect config (driver, dsn, tls, mode, pool_size,
    /// prepared) — the reuse key for `scope: vu`: a later `db-connect` in the
    /// same VU with an identical config reuses this connection instead of
    /// opening a fresh one. 0 on iteration-scoped connections (never reused).
    /// A hash, not the DSN: the registry never holds the secret in
    /// plaintext beyond the connect options themselves.
    pub fingerprint: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Connection for DbConn {
    fn label(&self) -> &str {
        &self.target
    }
}
#[cfg(not(target_arch = "wasm32"))]
/// What a parked DB id actually holds: a live pool (persistent) or just the
/// connect config (per-query). The profile is boxed — connect options are
/// ~350 bytes against a pool's 16.
pub(crate) enum DbState {
    Pool(DbPool),
    Profile(Box<DbProfile>),
}

/// Shared handle to a VU's live connections — one [`ConnectionRegistry`]
/// per family plus the gRPC reflection schema cache. Cloning shares the
/// same registries (the `Context` derives `Clone`; both copies must see one
/// pool).
#[derive(Clone)]
pub(crate) struct Resources {
    ws: ConnectionRegistry<WsConn>,
    #[cfg(not(target_arch = "wasm32"))]
    grpc: ConnectionRegistry<GrpcConn>,
    #[cfg(not(target_arch = "wasm32"))]
    grpc_streams: ConnectionRegistry<GrpcStream>,
    #[cfg(not(target_arch = "wasm32"))]
    db: ConnectionRegistry<DbConn>,
    #[cfg(not(target_arch = "wasm32"))]
    raw: ConnectionRegistry<RawConn>,
    /// Live connections of downstream pro action families (`pro/webrtc-*`,
    /// future `pro/*`), keyed by handle type — see
    /// [`ExtensionRegistries`]. Drained with the built-in families at
    /// iteration end.
    extras: ExtensionRegistries,
    #[cfg(not(target_arch = "wasm32"))]
    /// Reflection-fetched schema, per URL — repeated `grpc-connect` steps to
    /// the same server reuse it. Not connection state: deliberately survives
    /// `drain`, so the next iteration skips the round trip.
    reflection_pools: Arc<Mutex<HashMap<String, DescriptorPool>>>,
}

impl Default for Resources {
    fn default() -> Self {
        Self {
            // The prefixes are user-visible (step outputs, log lines) —
            // changing one breaks id compatibility.
            ws: ConnectionRegistry::new("ws"),
            #[cfg(not(target_arch = "wasm32"))]
            grpc: ConnectionRegistry::new("grpc"),
            #[cfg(not(target_arch = "wasm32"))]
            grpc_streams: ConnectionRegistry::new("grpcs"),
            #[cfg(not(target_arch = "wasm32"))]
            db: ConnectionRegistry::new("db"),
            #[cfg(not(target_arch = "wasm32"))]
            raw: ConnectionRegistry::new("raw"),
            extras: ExtensionRegistries::new(),
            #[cfg(not(target_arch = "wasm32"))]
            reflection_pools: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl Resources {
    /// Park a connection and mint its Connection ID.
    pub(crate) fn insert(&self, conn: WsConn) -> String {
        self.ws.insert(conn)
    }

    /// Remove a connection for exclusive use by one step. Must be returned
    /// via [`put_back`](Self::put_back) unless the step closes it.
    pub(crate) fn take(&self, id: &str) -> Option<WsConn> {
        self.ws.take(id)
    }

    /// Return a connection taken with [`take`](Self::take).
    pub(crate) fn put_back(&self, id: &str, conn: WsConn) {
        self.ws.put_back(id, conn);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Park a gRPC channel and mint its Connection ID (`grpc-1`, `grpc-2`, …).
    pub(crate) fn insert_grpc(&self, conn: GrpcConn) -> String {
        self.grpc.insert(conn)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Remove a gRPC channel for exclusive use by one step.
    pub(crate) fn take_grpc(&self, id: &str) -> Option<GrpcConn> {
        self.grpc.take(id)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Return a gRPC channel taken with [`take_grpc`](Self::take_grpc).
    pub(crate) fn put_back_grpc(&self, id: &str, conn: GrpcConn) {
        self.grpc.put_back(id, conn);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Park an open gRPC stream and mint its Stream ID (`grpcs-1`, …).
    pub(crate) fn insert_grpc_stream(&self, stream: GrpcStream) -> String {
        self.grpc_streams.insert(stream)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Remove a gRPC stream for exclusive use by one step.
    pub(crate) fn take_grpc_stream(&self, id: &str) -> Option<GrpcStream> {
        self.grpc_streams.take(id)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Return a gRPC stream taken with
    /// [`take_grpc_stream`](Self::take_grpc_stream).
    pub(crate) fn put_back_grpc_stream(&self, id: &str, stream: GrpcStream) {
        self.grpc_streams.put_back(id, stream);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Schema cached from an earlier reflection fetch to the same URL.
    pub(crate) fn reflection_pool(&self, url: &str) -> Option<DescriptorPool> {
        self.reflection_pools.lock().unwrap().get(url).cloned()
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Cache a reflection-fetched schema under its URL.
    pub(crate) fn cache_reflection_pool(&self, url: &str, pool: DescriptorPool) {
        self.reflection_pools
            .lock()
            .unwrap()
            .insert(url.to_string(), pool);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Park a DB connection/profile and mint its Connection ID (`db-1`, …).
    pub(crate) fn insert_db(&self, conn: DbConn) -> String {
        self.db.insert(conn)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Remove a DB connection for exclusive use by one step.
    pub(crate) fn take_db(&self, id: &str) -> Option<DbConn> {
        self.db.take(id)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The id of the first parked DB connection matching `pred` (read-only —
    /// the handle stays parked). Used by `std/db-connect@v1` with
    /// `scope: vu` to reuse the VU's existing connection.
    pub(crate) fn find_db(&self, pred: impl Fn(&DbConn) -> bool) -> Option<String> {
        self.db.find_id(pred)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Return a DB connection taken with [`take_db`](Self::take_db).
    pub(crate) fn put_back_db(&self, id: &str, conn: DbConn) {
        self.db.put_back(id, conn);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn insert_raw(&self, conn: RawConn) -> String {
        self.raw.insert(conn)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn take_raw(&self, id: &str) -> Option<RawConn> {
        self.raw.take(id)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn find_raw(&self, pred: impl Fn(&RawConn) -> bool) -> Option<String> {
        self.raw.find_id(pred)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn put_back_raw(&self, id: &str, conn: RawConn) {
        self.raw.put_back(id, conn);
    }

    /// Extension registries for downstream pro connection families
    /// (`pro/webrtc-*`, …): a pro action parks its live connections here via
    /// `extras.registry::<MyConn>("rtc")` and gets the same
    /// insert/take/put_back/iteration-drain semantics as the built-in
    /// families. This is THE way pro modules park per-iteration state.
    pub(crate) fn extras(&self) -> &ExtensionRegistries {
        &self.extras
    }

    /// Drop every parked connection (iteration-end auto-close). Returns how
    /// many were dropped so the caller can decide whether to log. gRPC
    /// channels close with their last handle; open streams are cancelled by
    /// dropping their request sender and receiver. DB pools close with their
    /// last handle; a parked transaction rolls back as it drops. Extension
    /// families (pro/*) are drained with the same abrupt-drop semantics.
    ///
    /// Exception: DB and raw connections parked with `scope: vu` survive — the
    /// runner calls [`drain_vu`](Self::drain_vu) when the VU exits.
    pub(crate) fn drain(&self) -> usize {
        // The reflection pool cache intentionally survives: it is not
        // connection state.
        self.native_drain(false) + self.extras.drain()
    }

    /// VU-end drain: everything [`drain`](Self::drain) drops PLUS the
    /// `scope: vu` DB and raw connections. Called once when a VU task exits,
    /// never per iteration.
    pub(crate) fn drain_vu(&self) -> usize {
        self.native_drain(true) + self.extras.drain()
    }

    /// The built-in socket families (ws/gRPC/DB). `vu_end` also drops the
    /// `scope: vu` DB connections.
    #[cfg(not(target_arch = "wasm32"))]
    fn native_drain(&self, vu_end: bool) -> usize {
        let db = if vu_end {
            self.db.drain()
        } else {
            self.db.drain_matching(|c| !c.vu_scoped)
        };
        let raw = if vu_end {
            self.raw.drain()
        } else {
            self.raw.drain_matching(|c| !c.vu_scoped)
        };
        self.ws.drain() + self.grpc.drain() + self.grpc_streams.drain() + db + raw
    }

    /// wasm32: only the WebSocket family exists (host WebSocket).
    #[cfg(target_arch = "wasm32")]
    fn native_drain(&self, _vu_end: bool) -> usize {
        self.ws.drain()
    }
}

impl std::fmt::Debug for Resources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(not(target_arch = "wasm32"))]
        return write!(
            f,
            "Resources({} ws + {} grpc + {} streams + {} db + {} raw + {} ext live)",
            self.ws.len(),
            self.grpc.len(),
            self.grpc_streams.len(),
            self.db.len(),
            self.raw.len(),
            self.extras.len()
        );
        #[cfg(target_arch = "wasm32")]
        write!(
            f,
            "Resources({} ws + {} ext live)",
            self.ws.len(),
            self.extras.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Registry bookkeeping needs a `WsConn` with a real stream type, but not
    /// a real WebSocket handshake — wrap one side of a loopback TCP pair.
    async fn loopback_conn(listener: &tokio::net::TcpListener) -> WsConn {
        let addr = listener.local_addr().unwrap();
        let (client, _server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let stream = WebSocketStream::from_raw_socket(
            MaybeTlsStream::Plain(client.unwrap()),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        WsConn {
            stream,
            url: "ws://test".into(),
            generator: Gen::new(1),
            last_send: None,
            pending: Default::default(),
        }
    }

    #[tokio::test]
    async fn insert_take_put_back_roundtrip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let res = Resources::default();

        let id = res.insert(loopback_conn(&listener).await);
        assert_eq!(id, "ws-1");

        let conn = res.take(&id).expect("present");
        assert!(res.take(&id).is_none(), "take removes");
        res.put_back(&id, conn);
        assert!(res.take(&id).is_some(), "put_back restores");
    }

    #[tokio::test]
    async fn ids_are_unique_and_drain_clears() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let res = Resources::default();

        assert_eq!(res.insert(loopback_conn(&listener).await), "ws-1");
        assert_eq!(res.insert(loopback_conn(&listener).await), "ws-2");

        assert_eq!(res.drain(), 2);
        assert_eq!(res.drain(), 0, "second drain finds nothing");
        assert!(res.take("ws-1").is_none());
    }

    #[tokio::test]
    async fn clones_share_one_pool() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let res = Resources::default();
        let alias = res.clone();

        let id = res.insert(loopback_conn(&listener).await);
        assert!(alias.take(&id).is_some(), "clone sees the same pool");
    }

    // -----------------------------------------------------------------
    // gRPC registry
    // -----------------------------------------------------------------

    fn lazy_grpc_conn() -> GrpcConn {
        use prost_reflect::DescriptorPool;
        use tonic::transport::Endpoint;
        let channel = Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let pool = DescriptorPool::decode(crate::testsupport::ECHO_DESCRIPTOR_SET).unwrap();
        GrpcConn {
            channel,
            url: "grpc://127.0.0.1:1".into(),
            pool,
            generator: Gen::new(1),
            metadata: Vec::new(),
            max_recv_size: 1 << 20,
        }
    }

    fn dummy_grpc_stream() -> GrpcStream {
        use prost_reflect::DescriptorPool;
        let pool = DescriptorPool::decode(crate::testsupport::ECHO_DESCRIPTOR_SET).unwrap();
        let method = pool
            .get_service_by_name("perfscale.test.v1.Echo")
            .unwrap()
            .methods()
            .find(|m| m.name() == "Bidi")
            .unwrap();
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        GrpcStream {
            sender: None,
            receiver: rx,
            method,
            generator: Gen::new(1),
            url: "grpc://127.0.0.1:1".into(),
            last_send: None,
        }
    }

    #[tokio::test]
    async fn grpc_insert_take_put_back_roundtrip() {
        let res = Resources::default();

        let id = res.insert_grpc(lazy_grpc_conn());
        assert_eq!(id, "grpc-1");

        let conn = res.take_grpc(&id).expect("present");
        assert!(res.take_grpc(&id).is_none(), "take removes");
        res.put_back_grpc(&id, conn);
        assert!(res.take_grpc(&id).is_some(), "put_back restores");
    }

    #[tokio::test]
    async fn grpc_stream_ids_and_drain_covers_everything() {
        let res = Resources::default();

        assert_eq!(res.insert_grpc_stream(dummy_grpc_stream()), "grpcs-1");
        assert_eq!(res.insert_grpc_stream(dummy_grpc_stream()), "grpcs-2");
        res.insert_grpc(lazy_grpc_conn());

        assert_eq!(res.drain(), 3, "two streams + one channel dropped");
        assert_eq!(res.drain(), 0);
        assert!(res.take_grpc_stream("grpcs-1").is_none());
        assert!(res.take_grpc("grpc-1").is_none());
    }

    #[tokio::test]
    async fn reflection_pool_cache_survives_drain() {
        use prost_reflect::DescriptorPool;
        let res = Resources::default();
        let pool = DescriptorPool::decode(crate::testsupport::ECHO_DESCRIPTOR_SET).unwrap();

        assert!(res.reflection_pool("grpc://x").is_none());
        res.cache_reflection_pool("grpc://x", pool);
        assert!(res.reflection_pool("grpc://x").is_some());
        // The schema cache is not connection state — it survives the
        // iteration-end drain so the next iteration skips the round trip.
        res.drain();
        assert!(res.reflection_pool("grpc://x").is_some());
    }

    // -----------------------------------------------------------------
    // DB registry
    // -----------------------------------------------------------------

    /// A `per-query` profile needs no live connection, so it can stand in
    /// for a `DbConn` without a database.
    fn sqlite_profile_conn() -> DbConn {
        use std::str::FromStr as _;
        DbConn {
            driver: DbDriver::Sqlite,
            target: ":memory:".into(),
            per_query: true,
            prepared: false,
            state: DbState::Profile(Box::new(DbProfile::Sqlite(
                sqlx::sqlite::SqliteConnectOptions::from_str("sqlite::memory:").unwrap(),
            ))),
            tx: None,
            held: None,
            wrap_tx: false,
            vu_scoped: false,
            fingerprint: 0,
        }
    }

    #[test]
    fn db_insert_take_put_back_roundtrip() {
        let res = Resources::default();

        let id = res.insert_db(sqlite_profile_conn());
        assert_eq!(id, "db-1");

        let conn = res.take_db(&id).expect("present");
        assert!(res.take_db(&id).is_none(), "take removes");
        res.put_back_db(&id, conn);
        assert!(res.take_db(&id).is_some(), "put_back restores");
    }

    #[test]
    fn db_ids_are_unique_and_drain_covers_them() {
        let res = Resources::default();

        assert_eq!(res.insert_db(sqlite_profile_conn()), "db-1");
        assert_eq!(res.insert_db(sqlite_profile_conn()), "db-2");

        assert_eq!(res.drain(), 2);
        assert_eq!(res.drain(), 0, "second drain finds nothing");
        assert!(res.take_db("db-1").is_none());
    }

    /// `scope: vu` connections skip the iteration-end drain; the VU-end
    /// drain takes everything.
    #[test]
    fn db_vu_scoped_survives_drain_until_drain_vu() {
        let res = Resources::default();
        res.insert_db(sqlite_profile_conn());
        let mut vu = sqlite_profile_conn();
        vu.vu_scoped = true;
        vu.fingerprint = 7;
        res.insert_db(vu);

        assert_eq!(res.drain(), 1, "only the iteration-scoped conn dropped");
        assert!(res.take_db("db-1").is_none());
        assert!(res.find_db(|c| c.vu_scoped).is_some(), "vu conn parked");
        assert_eq!(
            res.find_db(|c| c.fingerprint == 7).as_deref(),
            Some("db-2"),
            "reuse lookup finds the vu conn"
        );

        assert_eq!(res.drain_vu(), 1, "VU end drops the vu-scoped conn");
        assert!(res.take_db("db-2").is_none());
    }

    // -----------------------------------------------------------------
    // Extension registries (pro families)
    // -----------------------------------------------------------------

    struct ProConn;

    impl Connection for ProConn {
        fn label(&self) -> &str {
            "pro"
        }
    }

    #[test]
    fn extras_drain_runs_with_the_builtin_families() {
        let res = Resources::default();
        let registry = res.extras().registry::<ProConn>("rtc");
        assert_eq!(registry.insert(ProConn), "rtc-1");
        res.insert_db(sqlite_profile_conn());

        assert_eq!(res.drain(), 2, "built-in + extension handles dropped");
        assert_eq!(res.drain(), 0);
        assert!(registry.take("rtc-1").is_none());
    }

    #[test]
    fn extras_clones_share_one_pool() {
        let res = Resources::default();
        let alias = res.clone();
        let id = res.extras().registry::<ProConn>("rtc").insert(ProConn);
        assert!(
            alias
                .extras()
                .registry::<ProConn>("rtc")
                .take(&id)
                .is_some(),
            "clone sees the same extension pool"
        );
    }
}
