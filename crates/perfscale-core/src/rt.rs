//! Runtime seam between the engine and its host.
//!
//! Natively everything here is tokio / std, re-exported unchanged. On
//! `wasm32` (the perfscale-wasm build — WebContainers, Node, browsers) there
//! is no tokio reactor, no clock syscall and no filesystem, so the same names
//! are backed by the JS host instead:
//!
//! - tasks: `wasm_bindgen_futures::spawn_local` on the host's event loop
//!   (single-threaded — the `Send` bounds of the native API are not required)
//! - timers: `setTimeout`; clocks: `web-time` (`performance.now()` /
//!   `Date.now()`)
//! - files: the `globalThis.__perfscaleHost` bridge the embedding installs
//!   (the nodejs CLI shim wires it to `node:fs`); without it, file actions
//!   fail with a clear error instead of panicking.
//!
//! Engine code outside native-only modules uses `crate::rt::…` for these
//! instead of `tokio::…` / `std::time::…` directly.

#[cfg(not(target_arch = "wasm32"))]
pub use std::time::{Instant, SystemTime, UNIX_EPOCH};
#[cfg(not(target_arch = "wasm32"))]
pub use tokio::{spawn, task::JoinHandle};

#[cfg(target_arch = "wasm32")]
pub use wasm::{host, spawn, JoinError, JoinHandle};
#[cfg(target_arch = "wasm32")]
pub use web_time::{Instant, SystemTime, UNIX_EPOCH};

/// `Send` where the runtime is multi-threaded (native), nothing on wasm32 —
/// host futures (fetch, timers) hold JS handles and are never `Send`, and
/// the wasm runtime has a single thread anyway.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSend: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + ?Sized> MaybeSend for T {}
#[cfg(target_arch = "wasm32")]
pub trait MaybeSend {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSend for T {}

/// `futures::future::BoxFuture` natively; the non-`Send` boxed future on
/// wasm32 (see [`MaybeSend`]).
#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = futures_util::future::BoxFuture<'a, T>;
#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = futures_util::future::LocalBoxFuture<'a, T>;

/// `tokio::time` subset.
pub mod time {
    pub use std::time::Duration;
    #[cfg(not(target_arch = "wasm32"))]
    pub use tokio::time::{
        error::Elapsed, interval, sleep, sleep_until, timeout, Instant, Interval,
    };

    #[cfg(target_arch = "wasm32")]
    pub use super::wasm::time::{
        interval, sleep, sleep_until, timeout, Elapsed, Instant, Interval,
    };
}

/// `tokio::fs` subset, plus `append` (create + append + flush).
pub mod fs {
    #[cfg(not(target_arch = "wasm32"))]
    pub use tokio::fs::{metadata, read, read_to_string, remove_file, write};

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn append(
        path: impl AsRef<std::path::Path>,
        bytes: impl AsRef<[u8]>,
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt as _;
        let mut f = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        // flush() before drop is load-bearing: tokio buffers writes and
        // closes files asynchronously on drop, so an unflushed write_all
        // can be silently lost.
        f.write_all(bytes.as_ref()).await?;
        f.flush().await
    }

    #[cfg(target_arch = "wasm32")]
    pub use super::wasm::fs::{append, metadata, read, read_to_string, remove_file, write};
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures_util::future::{AbortHandle, Abortable, Aborted};
    use tokio::sync::oneshot;

    /// The embedding's bridge object (`globalThis.__perfscaleHost`), if any.
    pub fn host() -> Option<wasm_bindgen::JsValue> {
        js_sys::Reflect::get(
            &js_sys::global(),
            &wasm_bindgen::JsValue::from_str("__perfscaleHost"),
        )
        .ok()
        .filter(|h| h.is_object())
    }

    /// Mirrors `tokio::task::JoinError` for the cases the engine inspects.
    #[derive(Debug)]
    pub struct JoinError {
        cancelled: bool,
    }

    impl JoinError {
        pub fn is_cancelled(&self) -> bool {
            self.cancelled
        }
        pub fn is_panic(&self) -> bool {
            !self.cancelled
        }
    }

    impl std::fmt::Display for JoinError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(if self.cancelled {
                "task was cancelled"
            } else {
                "task failed"
            })
        }
    }

    impl std::error::Error for JoinError {}

    pub struct JoinHandle<T> {
        rx: oneshot::Receiver<Result<T, Aborted>>,
        abort: AbortHandle,
    }

    impl<T> JoinHandle<T> {
        pub fn abort(&self) {
            self.abort.abort();
        }
        pub fn is_finished(&self) -> bool {
            self.rx.is_terminated() || self.abort.is_aborted()
        }
    }

    impl<T> Future for JoinHandle<T> {
        type Output = Result<T, JoinError>;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            match Pin::new(&mut self.rx).poll(cx) {
                Poll::Ready(Ok(Ok(v))) => Poll::Ready(Ok(v)),
                Poll::Ready(Ok(Err(Aborted))) => Poll::Ready(Err(JoinError { cancelled: true })),
                // Sender dropped without a value: the task panicked (wasm
                // panics abort the instance, so this is mostly theoretical).
                Poll::Ready(Err(_)) => Poll::Ready(Err(JoinError { cancelled: false })),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    pub fn spawn<F>(fut: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let (abort, reg) = AbortHandle::new_pair();
        let (tx, rx) = oneshot::channel();
        let task = Abortable::new(fut, reg);
        wasm_bindgen_futures::spawn_local(async move {
            let _ = tx.send(task.await);
        });
        JoinHandle { rx, abort }
    }

    pub mod time {
        use std::future::Future;
        use std::time::Duration;

        use futures_util::future::{select, Either};
        use js_sys::{Function, Promise, Reflect};
        use wasm_bindgen::{JsCast, JsValue};
        use wasm_bindgen_futures::JsFuture;

        pub use web_time::Instant;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct Elapsed(());

        impl std::fmt::Display for Elapsed {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("deadline has elapsed")
            }
        }

        impl std::error::Error for Elapsed {}

        fn set_timeout(ms: f64) -> Promise {
            Promise::new(&mut |resolve, _| {
                let global = js_sys::global();
                let st: Function = Reflect::get(&global, &JsValue::from_str("setTimeout"))
                    .expect("host has no setTimeout")
                    .unchecked_into();
                let _ = st.call2(&global, &resolve, &JsValue::from_f64(ms));
            })
        }

        pub async fn sleep(d: Duration) {
            let _ = JsFuture::from(set_timeout(d.as_secs_f64() * 1000.0)).await;
        }

        pub async fn sleep_until(deadline: Instant) {
            let now = Instant::now();
            if deadline > now {
                sleep(deadline - now).await;
            }
        }

        pub async fn timeout<F: Future>(d: Duration, fut: F) -> Result<F::Output, Elapsed> {
            let fut = std::pin::pin!(fut);
            let timer = std::pin::pin!(sleep(d));
            match select(fut, timer).await {
                Either::Left((v, _)) => Ok(v),
                Either::Right(_) => Err(Elapsed(())),
            }
        }

        /// Fixed-period ticker; the first tick completes immediately (tokio
        /// semantics). Missed ticks are skipped, not bursted.
        pub struct Interval {
            period: Duration,
            next: Instant,
        }

        pub fn interval(period: Duration) -> Interval {
            assert!(!period.is_zero(), "`period` must be non-zero.");
            Interval {
                period,
                next: Instant::now(),
            }
        }

        impl Interval {
            pub async fn tick(&mut self) -> Instant {
                sleep_until(self.next).await;
                let fired = self.next;
                let now = Instant::now();
                self.next += self.period;
                while self.next <= now {
                    self.next += self.period;
                }
                fired
            }

            pub fn period(&self) -> Duration {
                self.period
            }

            pub fn reset(&mut self) {
                self.next = Instant::now() + self.period;
            }
        }
    }

    pub mod fs {
        use std::io;
        use std::path::Path;
        use std::time::Duration;

        use web_time::{SystemTime, UNIX_EPOCH};

        use js_sys::{Function, Reflect, Uint8Array};
        use wasm_bindgen::{JsCast, JsValue};

        /// `globalThis.__perfscaleHost.<name>` — the embedding's fs bridge.
        fn host_fn(name: &str) -> io::Result<(JsValue, Function)> {
            let host = Reflect::get(&js_sys::global(), &JsValue::from_str("__perfscaleHost"))
                .ok()
                .filter(|h| h.is_object())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "no filesystem in this wasm host (globalThis.__perfscaleHost is not set)",
                    )
                })?;
            let f = Reflect::get(&host, &JsValue::from_str(name))
                .ok()
                .and_then(|f| f.dyn_into::<Function>().ok())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("wasm host fs bridge has no `{name}`"),
                    )
                })?;
            Ok((host, f))
        }

        fn js_err(e: JsValue) -> io::Error {
            let code = Reflect::get(&e, &JsValue::from_str("code"))
                .ok()
                .and_then(|c| c.as_string());
            let msg = Reflect::get(&e, &JsValue::from_str("message"))
                .ok()
                .and_then(|m| m.as_string())
                .unwrap_or_else(|| format!("{e:?}"));
            let kind = match code.as_deref() {
                Some("ENOENT") => io::ErrorKind::NotFound,
                Some("EACCES") | Some("EPERM") => io::ErrorKind::PermissionDenied,
                Some("EEXIST") => io::ErrorKind::AlreadyExists,
                _ => io::ErrorKind::Other,
            };
            io::Error::new(kind, msg)
        }

        fn path_js(p: &Path) -> JsValue {
            JsValue::from_str(&p.to_string_lossy())
        }

        pub async fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
            let (host, f) = host_fn("readFile")?;
            let v = f.call1(&host, &path_js(path.as_ref())).map_err(js_err)?;
            Ok(Uint8Array::new(&v).to_vec())
        }

        pub async fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
            String::from_utf8(read(path).await?)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }

        pub async fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
            let (host, f) = host_fn("writeFile")?;
            let data = Uint8Array::from(bytes.as_ref());
            f.call2(&host, &path_js(path.as_ref()), &data)
                .map_err(js_err)?;
            Ok(())
        }

        pub async fn append(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> io::Result<()> {
            let (host, f) = host_fn("appendFile")?;
            let data = Uint8Array::from(bytes.as_ref());
            f.call2(&host, &path_js(path.as_ref()), &data)
                .map_err(js_err)?;
            Ok(())
        }

        pub async fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
            let (host, f) = host_fn("removeFile")?;
            f.call1(&host, &path_js(path.as_ref())).map_err(js_err)?;
            Ok(())
        }

        /// The two fields the engine reads (`len`, `modified`).
        #[derive(Debug, Clone)]
        pub struct Metadata {
            len: u64,
            mtime_ms: f64,
        }

        impl Metadata {
            pub fn len(&self) -> u64 {
                self.len
            }
            pub fn is_empty(&self) -> bool {
                self.len == 0
            }
            pub fn modified(&self) -> io::Result<SystemTime> {
                Ok(UNIX_EPOCH + Duration::from_secs_f64(self.mtime_ms.max(0.0) / 1000.0))
            }
        }

        pub async fn metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
            let (host, f) = host_fn("stat")?;
            let v = f.call1(&host, &path_js(path.as_ref())).map_err(js_err)?;
            let num = |k: &str| {
                Reflect::get(&v, &JsValue::from_str(k))
                    .ok()
                    .and_then(|n| n.as_f64())
                    .unwrap_or(0.0)
            };
            Ok(Metadata {
                len: num("size") as u64,
                mtime_ms: num("mtimeMs"),
            })
        }
    }
}
