//! Persistent raw TCP and UDP connections.
//!
//! `std/tcp-connect@v1` and `std/udp-connect@v1` park a socket in the VU's
//! resource registry. Send/receive/close steps address it by the returned id.
//! Iteration-scoped sockets drain at iteration end; `scope: vu` reuses the
//! same endpoint's socket across iterations and drains when the VU exits.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::rt::time::Duration;
use crate::rt::Instant;
use crate::step::actions::{
    resolve_address, resolve_payload, tcp_udp_err, ActionOutput, HttpSample, LogTag,
};
use crate::step::context::Context;
use crate::step::resources::{RawConn, RawSocket};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, UdpSocket};

pub(crate) async fn tcp_connect(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    connect(params, ctx, step, "TCP").await
}

pub(crate) async fn udp_connect(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    connect(params, ctx, step, "UDP").await
}

pub(crate) async fn tcp_send(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    send(params, ctx, step, "TCP").await
}

pub(crate) async fn udp_send(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    send(params, ctx, step, "UDP").await
}

pub(crate) async fn tcp_recv(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    recv(params, ctx, step, "TCP").await
}

pub(crate) async fn udp_recv(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    recv(params, ctx, step, "UDP").await
}

pub(crate) async fn tcp_exchange(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    exchange(params, ctx, step, "TCP").await
}

pub(crate) async fn udp_exchange(params: &Value, ctx: &Context, step: &str) -> ActionOutput {
    exchange(params, ctx, step, "UDP").await
}

pub(crate) fn close(params: &Value, ctx: &Context, step: &str, protocol: &str) -> ActionOutput {
    let Some(id) = params["id"].as_str() else {
        return validation_error(step, "'id' is required");
    };
    let Some(conn) = ctx.resources.take_raw(id) else {
        return validation_error(step, &format!("unknown {protocol} connection id '{id}'"));
    };
    ActionOutput {
        value: json!({"id": id, "closed": true}),
        logs: vec![(
            LogTag::Out,
            format!("{protocol} {} {id} → closed", conn.addr),
        )],
        success: true,
        http_sample: None,
    }
}

async fn connect(
    params: &Value,
    ctx: &Context,
    step: &str,
    protocol: &'static str,
) -> ActionOutput {
    let addr = match resolve_address(params) {
        Ok(addr) => addr,
        Err(message) => return validation_error(step, &message),
    };
    let scope = params["scope"].as_str().unwrap_or("iteration");
    if !matches!(scope, "iteration" | "vu") {
        return validation_error(step, "'scope' must be 'iteration' or 'vu'");
    }
    let vu_scoped = scope == "vu";
    let mut hasher = DefaultHasher::new();
    protocol.hash(&mut hasher);
    addr.hash(&mut hasher);
    let fingerprint = hasher.finish();
    if vu_scoped {
        if let Some(id) = ctx
            .resources
            .find_raw(|conn| conn.fingerprint == fingerprint && conn.vu_scoped)
        {
            return ActionOutput {
                value: json!({"id": id, "address": addr, "reused": true, "connected": true}),
                logs: vec![(LogTag::Out, format!("{protocol} {addr} {id} → reused"))],
                success: true,
                http_sample: None,
            };
        }
    }

    let timeout_ms = params["timeout"].as_u64().unwrap_or(10_000);
    let started = Instant::now();
    let socket = crate::rt::time::timeout(Duration::from_millis(timeout_ms), async {
        if protocol == "TCP" {
            TcpStream::connect(&addr).await.map(RawSocket::Tcp)
        } else {
            let socket = UdpSocket::bind("0.0.0.0:0").await?;
            socket.connect(&addr).await?;
            Ok(RawSocket::Udp(socket))
        }
    })
    .await;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    let socket = match socket {
        Ok(Ok(socket)) => socket,
        Ok(Err(error)) => {
            return tcp_udp_err(
                protocol,
                &addr,
                &super::actions::error_chain(&error),
                duration_ms,
            );
        }
        Err(_) => {
            return tcp_udp_err(
                protocol,
                &addr,
                &format!("TIMEOUT after {duration_ms:.2}ms"),
                duration_ms,
            );
        }
    };
    let id = ctx.resources.insert_raw(RawConn {
        socket,
        addr: addr.clone(),
        protocol,
        vu_scoped,
        fingerprint,
    });
    ActionOutput {
        value: json!({
            "id": id,
            "address": addr,
            "reused": false,
            "connected": true,
            "duration_ms": duration_ms,
        }),
        logs: vec![(
            LogTag::Out,
            format!("{protocol} {addr} {id} → connected ({duration_ms:.2}ms)"),
        )],
        success: true,
        http_sample: Some(HttpSample {
            duration_ms,
            status: 0,
            failed: false,
        }),
    }
}

async fn send(params: &Value, ctx: &Context, step: &str, protocol: &str) -> ActionOutput {
    let (id, mut conn) = match take(params, ctx, step, protocol) {
        Ok(pair) => pair,
        Err(output) => return output,
    };
    let payload = match resolve_payload(params, step, ctx) {
        Ok(Some(payload)) => payload,
        Ok(None) => {
            ctx.resources.put_back_raw(&id, conn);
            return validation_error(step, "'send' or 'send_base64' is required");
        }
        Err(output) => {
            ctx.resources.put_back_raw(&id, conn);
            return output;
        }
    };
    let started = Instant::now();
    let timeout_ms = params["timeout"].as_u64().unwrap_or(10_000);
    let result = crate::rt::time::timeout(Duration::from_millis(timeout_ms), async {
        match &mut conn.socket {
            RawSocket::Tcp(stream) => {
                stream.write_all(&payload).await?;
                stream.flush().await
            }
            RawSocket::Udp(socket) => socket.send(&payload).await.map(|_| ()),
        }
    })
    .await;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    match result {
        Ok(Ok(())) => {
            let sent = payload.len();
            let addr = conn.addr.clone();
            ctx.resources.put_back_raw(&id, conn);
            ActionOutput {
                value: json!({"id": id, "sent": sent, "duration_ms": duration_ms}),
                logs: vec![(
                    LogTag::Out,
                    format!("{protocol} {addr} {id} → sent {sent}B ({duration_ms:.2}ms)"),
                )],
                success: true,
                http_sample: Some(HttpSample {
                    duration_ms,
                    status: 0,
                    failed: false,
                }),
            }
        }
        Ok(Err(error)) => tcp_udp_err(
            protocol,
            &conn.addr,
            &super::actions::error_chain(&error),
            duration_ms,
        ),
        Err(_) => tcp_udp_err(
            protocol,
            &conn.addr,
            &format!("TIMEOUT after {duration_ms:.2}ms"),
            duration_ms,
        ),
    }
}

async fn recv(params: &Value, ctx: &Context, step: &str, protocol: &str) -> ActionOutput {
    let (id, mut conn) = match take(params, ctx, step, protocol) {
        Ok(pair) => pair,
        Err(output) => return output,
    };
    let timeout_ms = params["timeout"].as_u64().unwrap_or(10_000);
    let read_cap = params["read_bytes"].as_u64().unwrap_or(65_536).min(65_536) as usize;
    let started = Instant::now();
    let result = crate::rt::time::timeout(Duration::from_millis(timeout_ms), async {
        let mut buffer = vec![0; read_cap];
        match &mut conn.socket {
            RawSocket::Tcp(stream) => stream.read(&mut buffer).await,
            RawSocket::Udp(socket) => socket.recv(&mut buffer).await,
        }
        .map(|received| (received, buffer))
    })
    .await;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    match result {
        Ok(Ok((received, buffer))) if received > 0 => {
            let response = String::from_utf8_lossy(&buffer[..received]).into_owned();
            let expect = params["expect"].as_str();
            let failed = expect.is_some_and(|expected| !response.contains(expected));
            let addr = conn.addr.clone();
            ctx.resources.put_back_raw(&id, conn);
            ActionOutput {
                value: json!({
                    "id": id,
                    "received": received,
                    "response": response,
                    "duration_ms": duration_ms,
                }),
                logs: vec![(
                    if failed { LogTag::Err } else { LogTag::Out },
                    format!("{protocol} {addr} {id} → recv {received}B ({duration_ms:.2}ms)"),
                )],
                success: !failed,
                http_sample: Some(HttpSample {
                    duration_ms,
                    status: 0,
                    failed,
                }),
            }
        }
        Ok(Ok(_)) => {
            let addr = conn.addr.clone();
            ctx.resources.put_back_raw(&id, conn);
            tcp_udp_err(protocol, &addr, "connection closed by peer", duration_ms)
        }
        Ok(Err(error)) => tcp_udp_err(
            protocol,
            &conn.addr,
            &super::actions::error_chain(&error),
            duration_ms,
        ),
        Err(_) => {
            let addr = conn.addr.clone();
            ctx.resources.put_back_raw(&id, conn);
            tcp_udp_err(
                protocol,
                &addr,
                &format!("TIMEOUT after {duration_ms:.2}ms"),
                duration_ms,
            )
        }
    }
}

async fn exchange(params: &Value, ctx: &Context, step: &str, protocol: &str) -> ActionOutput {
    let (id, mut conn) = match take(params, ctx, step, protocol) {
        Ok(pair) => pair,
        Err(output) => return output,
    };
    let payload = match resolve_payload(params, step, ctx) {
        Ok(Some(payload)) => payload,
        Ok(None) => {
            ctx.resources.put_back_raw(&id, conn);
            return validation_error(step, "'send' or 'send_base64' is required");
        }
        Err(output) => {
            ctx.resources.put_back_raw(&id, conn);
            return output;
        }
    };
    let timeout_ms = params["timeout"].as_u64().unwrap_or(10_000);
    let read_cap = params["read_bytes"].as_u64().unwrap_or(65_536).min(65_536) as usize;
    let started = Instant::now();
    let result = crate::rt::time::timeout(Duration::from_millis(timeout_ms), async {
        let mut buffer = vec![0; read_cap];
        match &mut conn.socket {
            RawSocket::Tcp(stream) => {
                stream.write_all(&payload).await?;
                stream.flush().await?;
                stream.read(&mut buffer).await
            }
            RawSocket::Udp(socket) => {
                socket.send(&payload).await?;
                socket.recv(&mut buffer).await
            }
        }
        .map(|received| (received, buffer))
    })
    .await;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    match result {
        Ok(Ok((received, buffer))) if received > 0 => {
            let response = String::from_utf8_lossy(&buffer[..received]).into_owned();
            let expect = params["expect"].as_str();
            let failed = expect.is_some_and(|expected| !response.contains(expected));
            let addr = conn.addr.clone();
            ctx.resources.put_back_raw(&id, conn);
            ActionOutput {
                value: json!({
                    "id": id,
                    "sent": payload.len(),
                    "received": received,
                    "response": response,
                    "duration_ms": duration_ms,
                }),
                logs: vec![(
                    if failed { LogTag::Err } else { LogTag::Out },
                    format!("{protocol} {addr} {id} → {received}B ({duration_ms:.2}ms)"),
                )],
                success: !failed,
                http_sample: Some(HttpSample {
                    duration_ms,
                    status: 0,
                    failed,
                }),
            }
        }
        Ok(Ok(_)) => {
            let addr = conn.addr.clone();
            ctx.resources.put_back_raw(&id, conn);
            tcp_udp_err(protocol, &addr, "connection closed by peer", duration_ms)
        }
        Ok(Err(error)) => tcp_udp_err(
            protocol,
            &conn.addr,
            &super::actions::error_chain(&error),
            duration_ms,
        ),
        Err(_) => {
            let addr = conn.addr.clone();
            ctx.resources.put_back_raw(&id, conn);
            tcp_udp_err(
                protocol,
                &addr,
                &format!("TIMEOUT after {duration_ms:.2}ms"),
                duration_ms,
            )
        }
    }
}

fn take(
    params: &Value,
    ctx: &Context,
    step: &str,
    protocol: &str,
) -> Result<(String, RawConn), ActionOutput> {
    let Some(id) = params["id"].as_str() else {
        return Err(validation_error(step, "'id' is required"));
    };
    match ctx.resources.take_raw(id) {
        Some(conn) if conn.protocol == protocol => Ok((id.to_string(), conn)),
        Some(conn) => {
            let actual = conn.protocol;
            ctx.resources.put_back_raw(id, conn);
            Err(validation_error(
                step,
                &format!("connection '{id}' is {actual}, not {protocol}"),
            ))
        }
        None => Err(validation_error(
            step,
            &format!("unknown {protocol} connection id '{id}'"),
        )),
    }
}

fn validation_error(step: &str, message: &str) -> ActionOutput {
    ActionOutput {
        value: json!({"error": message}),
        logs: vec![(LogTag::Err, format!("{step}: {message}"))],
        success: false,
        http_sample: None,
    }
}

#[cfg(test)]
mod tests;
