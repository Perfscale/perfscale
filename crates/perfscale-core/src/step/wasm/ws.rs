//! wasm32 WebSocket transport behind the same `Stream`/`Sink` of
//! `tungstenite::Message` the native `WebSocketStream` exposes, so
//! `step::ws` runs unchanged on top of it.
//!
//! Socket source, in order:
//! 1. `__perfscaleHost.createWebSocket(url, { protocols, headers, insecure })`
//!    — the Node bridge (perfscale-wasm `host.cjs`) backs it with the `ws`
//!    package: ping/pong, handshake headers, `skipTLSVerify`;
//! 2. the global `WebSocket` (Node ≥22, browsers): no ping/pong frames, no
//!    custom handshake headers, the host's own certificate verification.
//!
//! What the chosen socket can't do fails the step with a clear error rather
//! than being silently ignored.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use futures_util::{Sink, Stream};
use js_sys::{Array, ArrayBuffer, Function, Object, Reflect, Uint8Array};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::{Error, Message};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};

#[derive(Default)]
struct State {
    queue: VecDeque<Result<Message, Error>>,
    open: bool,
    /// The peer (or the host) closed: the stream ends once `queue` drains.
    ended: bool,
    /// Connect failure, reported once by the handshake future.
    failed: Option<String>,
    read_waker: Option<Waker>,
    open_waker: Option<Waker>,
}

/// One live host WebSocket. Not `Send` — the wasm runtime is
/// single-threaded (see `crate::rt`).
pub(crate) struct JsWs {
    ws: JsValue,
    state: Rc<RefCell<State>>,
    // Event handlers stay alive as long as the socket does.
    _handlers: [Closure<dyn FnMut(JsValue)>; 5],
    /// The socket exposes `ping(bytes)` (host factory) — `Message::Ping` is
    /// sendable and pongs arrive as `Message::Pong`.
    can_ping: bool,
}

fn io_err(msg: impl Into<String>) -> Error {
    Error::Io(io::Error::other(msg.into()))
}

fn call(target: &JsValue, method: &str, args: &[JsValue]) -> Result<JsValue, JsValue> {
    let f: Function = Reflect::get(target, &JsValue::from_str(method))?.dyn_into()?;
    f.apply(target, &args.iter().collect::<Array>())
}

impl JsWs {
    /// Open `url` and wait for the handshake. Resolves to the socket and the
    /// server-negotiated subprotocol (empty → `None`).
    pub(crate) async fn connect(
        url: &str,
        headers: &[(String, String)],
        subprotocols: &[String],
        insecure: bool,
    ) -> Result<(JsWs, Option<String>), String> {
        let protocols: Array = subprotocols.iter().map(|p| JsValue::from_str(p)).collect();
        let factory = crate::rt::host().and_then(|h| {
            Reflect::get(&h, &"createWebSocket".into())
                .ok()
                .and_then(|f| f.dyn_into::<Function>().ok())
                .map(|f| (h, f))
        });
        let ws = match factory {
            Some((host, create)) => {
                let init = Object::new();
                let h = Object::new();
                for (k, v) in headers {
                    let _ = Reflect::set(&h, &JsValue::from_str(k), &JsValue::from_str(v));
                }
                let _ = Reflect::set(&init, &"protocols".into(), &protocols);
                let _ = Reflect::set(&init, &"headers".into(), &h);
                let _ = Reflect::set(&init, &"insecure".into(), &JsValue::from_bool(insecure));
                create
                    .call2(&host, &JsValue::from_str(url), &init)
                    .map_err(|e| format!("WebSocket: {}", describe(&e)))?
            }
            None => {
                if !headers.is_empty() {
                    return Err("custom handshake headers need a host WebSocket factory \
                         (perfscale-wasm host.cjs with the `ws` package); the global \
                         WebSocket API cannot set them"
                        .into());
                }
                if insecure {
                    return Err(
                        "skipTLSVerify needs a host WebSocket factory (perfscale-wasm \
                         host.cjs with the `ws` package); the global WebSocket always \
                         verifies certificates"
                            .into(),
                    );
                }
                let ctor: Function =
                    Reflect::get(&js_sys::global(), &JsValue::from_str("WebSocket"))
                        .ok()
                        .and_then(|c| c.dyn_into().ok())
                        .ok_or("this wasm host has no global WebSocket (Node ≥22 or a browser)")?;
                Reflect::construct(&ctor, &Array::of2(&JsValue::from_str(url), &protocols))
                    .map_err(|e| format!("WebSocket: {}", describe(&e)))?
            }
        };
        let can_ping = Reflect::get(&ws, &"ping".into())
            .ok()
            .is_some_and(|f| f.is_function());
        let _ = Reflect::set(&ws, &"binaryType".into(), &"arraybuffer".into());

        let state = Rc::new(RefCell::new(State::default()));
        let on_open = {
            let st = Rc::clone(&state);
            Closure::<dyn FnMut(JsValue)>::new(move |_| {
                let mut s = st.borrow_mut();
                s.open = true;
                if let Some(w) = s.open_waker.take() {
                    w.wake();
                }
            })
        };
        let on_message = {
            let st = Rc::clone(&state);
            Closure::<dyn FnMut(JsValue)>::new(move |ev: JsValue| {
                let data = Reflect::get(&ev, &"data".into()).unwrap_or(JsValue::UNDEFINED);
                let msg = if let Some(text) = data.as_string() {
                    Message::Text(text.into())
                } else if let Some(buf) = data.dyn_ref::<ArrayBuffer>() {
                    Message::Binary(Uint8Array::new(buf).to_vec().into())
                } else {
                    return;
                };
                let mut s = st.borrow_mut();
                s.queue.push_back(Ok(msg));
                if let Some(w) = s.read_waker.take() {
                    w.wake();
                }
            })
        };
        let on_close = {
            let st = Rc::clone(&state);
            Closure::<dyn FnMut(JsValue)>::new(move |ev: JsValue| {
                let code = Reflect::get(&ev, &"code".into())
                    .ok()
                    .and_then(|c| c.as_f64())
                    .unwrap_or(1005.0) as u16;
                let reason = Reflect::get(&ev, &"reason".into())
                    .ok()
                    .and_then(|r| r.as_string())
                    .unwrap_or_default();
                let mut s = st.borrow_mut();
                if !s.open && s.failed.is_none() {
                    s.failed = Some(format!("connection closed during handshake (code {code})"));
                }
                if s.open {
                    s.queue.push_back(Ok(Message::Close(Some(CloseFrame {
                        code: CloseCode::from(code),
                        reason: reason.into(),
                    }))));
                }
                s.ended = true;
                if let Some(w) = s.read_waker.take() {
                    w.wake();
                }
                if let Some(w) = s.open_waker.take() {
                    w.wake();
                }
            })
        };
        let on_error = {
            let st = Rc::clone(&state);
            Closure::<dyn FnMut(JsValue)>::new(move |ev: JsValue| {
                let mut s = st.borrow_mut();
                let msg = Reflect::get(&ev, &"message".into())
                    .ok()
                    .and_then(|m| m.as_string())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "WebSocket error".into());
                if s.open {
                    s.queue.push_back(Err(io_err(msg)));
                } else if s.failed.is_none() {
                    s.failed = Some(msg);
                }
                if let Some(w) = s.read_waker.take() {
                    w.wake();
                }
                if let Some(w) = s.open_waker.take() {
                    w.wake();
                }
            })
        };
        let on_pong = {
            let st = Rc::clone(&state);
            Closure::<dyn FnMut(JsValue)>::new(move |ev: JsValue| {
                let data = Reflect::get(&ev, &"data".into())
                    .ok()
                    .and_then(|d| d.dyn_into::<Uint8Array>().ok())
                    .map(|d| d.to_vec())
                    .unwrap_or_default();
                let mut s = st.borrow_mut();
                s.queue.push_back(Ok(Message::Pong(data.into())));
                if let Some(w) = s.read_waker.take() {
                    w.wake();
                }
            })
        };
        for (name, cb) in [
            ("onopen", &on_open),
            ("onmessage", &on_message),
            ("onclose", &on_close),
            ("onerror", &on_error),
            ("onpong", &on_pong),
        ] {
            let _ = Reflect::set(&ws, &JsValue::from_str(name), cb.as_ref());
        }

        let conn = JsWs {
            ws,
            state,
            _handlers: [on_open, on_message, on_close, on_error, on_pong],
            can_ping,
        };
        Handshake { conn: &conn }.await?;
        let protocol = Reflect::get(&conn.ws, &"protocol".into())
            .ok()
            .and_then(|p| p.as_string())
            .filter(|p| !p.is_empty());
        Ok((conn, protocol))
    }

    /// `WebSocketStream::close` twin: send a close frame (default 1000).
    pub(crate) async fn close(&mut self, frame: Option<CloseFrame>) -> Result<(), Error> {
        let (code, reason) = match frame {
            Some(f) => (u16::from(f.code), f.reason.to_string()),
            None => (1000, String::new()),
        };
        // The WebSocket API only accepts 1000 or 3000-4999 from scripts.
        let code = if code == 1000 || (3000..=4999).contains(&code) {
            code
        } else {
            1000
        };
        call(
            &self.ws,
            "close",
            &[JsValue::from_f64(code as f64), JsValue::from_str(&reason)],
        )
        .map(|_| ())
        .map_err(|e| io_err(describe(&e)))
    }
}

impl Drop for JsWs {
    fn drop(&mut self) {
        // Detach handlers before they are freed, then close the socket.
        for name in ["onopen", "onmessage", "onclose", "onerror", "onpong"] {
            let _ = Reflect::set(&self.ws, &JsValue::from_str(name), &JsValue::NULL);
        }
        if !self.state.borrow().ended {
            let _ = call(&self.ws, "close", &[]);
        }
    }
}

// SAFETY: wasm32-unknown-unknown (built without the `atomics` target
// feature, as perfscale-wasm is) has exactly one thread — JS values never
// cross threads. `Connection: Send` exists for the native multi-threaded
// runtime; here the bound is vacuous.
#[cfg(not(target_feature = "atomics"))]
unsafe impl Send for JsWs {}

struct Handshake<'a> {
    conn: &'a JsWs,
}

impl std::future::Future for Handshake<'_> {
    type Output = Result<(), String>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut s = self.conn.state.borrow_mut();
        if let Some(e) = s.failed.take() {
            return Poll::Ready(Err(e));
        }
        if s.open {
            return Poll::Ready(Ok(()));
        }
        s.open_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Stream for JsWs {
    type Item = Result<Message, Error>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut s = self.state.borrow_mut();
        if let Some(m) = s.queue.pop_front() {
            return Poll::Ready(Some(m));
        }
        if s.ended {
            return Poll::Ready(None);
        }
        s.read_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Sink<Message> for JsWs {
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        if self.state.borrow().ended {
            return Poll::Ready(Err(Error::AlreadyClosed));
        }
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, msg: Message) -> Result<(), Error> {
        let arg: JsValue = match msg {
            Message::Text(t) => JsValue::from_str(t.as_str()),
            Message::Binary(b) => Uint8Array::from(&b[..]).into(),
            Message::Ping(data) if self.can_ping => {
                return call(&self.ws, "ping", &[Uint8Array::from(&data[..]).into()])
                    .map(|_| ())
                    .map_err(|e| io_err(describe(&e)));
            }
            Message::Ping(_) | Message::Pong(_) => {
                return Err(io_err(
                    "ping/pong frames need a host WebSocket factory (perfscale-wasm \
                     host.cjs with the `ws` package); the global WebSocket API does not \
                     expose them",
                ))
            }
            Message::Close(frame) => {
                let (code, reason) = match frame {
                    Some(f) => (u16::from(f.code), f.reason.to_string()),
                    None => (1000, String::new()),
                };
                return call(
                    &self.ws,
                    "close",
                    &[JsValue::from_f64(code as f64), JsValue::from_str(&reason)],
                )
                .map(|_| ())
                .map_err(|e| io_err(describe(&e)));
            }
            Message::Frame(_) => return Err(io_err("raw frames are not supported")),
        };
        call(&self.ws, "send", &[arg])
            .map(|_| ())
            .map_err(|e| io_err(describe(&e)))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        let _ = call(&self.ws, "close", &[]);
        Poll::Ready(Ok(()))
    }
}

fn describe(e: &JsValue) -> String {
    Reflect::get(e, &"message".into())
        .ok()
        .and_then(|m| m.as_string())
        .unwrap_or_else(|| format!("{e:?}"))
}
