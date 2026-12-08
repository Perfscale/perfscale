use serde_json::json;
use tokio::net::{TcpListener, UdpSocket};

use super::*;
use crate::step::actions::execute_action;

#[tokio::test]
async fn tcp_connection_survives_steps_and_reconnects_only_at_vu_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4];
        for _ in 0..2 {
            socket.read_exact(&mut buffer).await.unwrap();
            socket.write_all(&buffer).await.unwrap();
        }
    });
    let ctx = Context::new();
    let connected = execute_action(
        "std/tcp-connect@v1",
        &json!({"address": addr, "scope": "vu"}),
        &ctx,
        "connect",
    )
    .await;
    assert!(connected.success, "{:?}", connected.logs);
    let id = connected.value["id"].as_str().unwrap();
    for payload in ["ping", "pong"] {
        let sent = execute_action(
            "std/tcp-send@v1",
            &json!({"id": id, "send": payload}),
            &ctx,
            "send",
        )
        .await;
        assert!(sent.success, "{:?}", sent.logs);
        let received = execute_action(
            "std/tcp-recv@v1",
            &json!({"id": id, "expect": payload}),
            &ctx,
            "recv",
        )
        .await;
        assert!(received.success, "{:?}", received.logs);
        assert_eq!(received.value["response"], payload);
    }
    assert_eq!(
        ctx.resources.drain(),
        0,
        "VU-scoped socket survives iterations"
    );
    let reused = execute_action(
        "std/tcp-connect@v1",
        &json!({"address": addr, "scope": "vu"}),
        &ctx,
        "connect",
    )
    .await;
    assert_eq!(reused.value["reused"], true);
    assert_eq!(reused.value["id"], id);
    assert_eq!(ctx.resources.drain_vu(), 1);
    assert!(
        execute_action("std/tcp-close@v1", &json!({"id": id}), &ctx, "close")
            .await
            .value["closed"]
            .is_null()
    );
    server.await.unwrap();
}

#[tokio::test]
async fn udp_connection_reuses_the_bound_ephemeral_port() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut buffer = [0; 32];
        let mut first_peer = None;
        for _ in 0..2 {
            let (received, peer) = socket.recv_from(&mut buffer).await.unwrap();
            if let Some(first) = first_peer {
                assert_eq!(first, peer, "the client port must stay bound");
            } else {
                first_peer = Some(peer);
            }
            socket.send_to(&buffer[..received], peer).await.unwrap();
        }
    });
    let ctx = Context::new();
    let connected = execute_action(
        "std/udp-connect@v1",
        &json!({"address": addr}),
        &ctx,
        "connect",
    )
    .await;
    let id = connected.value["id"].as_str().unwrap();
    for payload in ["one", "two"] {
        assert!(
            execute_action(
                "std/udp-send@v1",
                &json!({"id": id, "send": payload}),
                &ctx,
                "send"
            )
            .await
            .success
        );
        let received = execute_action(
            "std/udp-recv@v1",
            &json!({"id": id, "expect": payload}),
            &ctx,
            "recv",
        )
        .await;
        assert!(received.success, "{:?}", received.logs);
    }
    let closed = execute_action("std/udp-close@v1", &json!({"id": id}), &ctx, "close").await;
    assert!(closed.success);
    server.await.unwrap();
}

#[tokio::test]
async fn tcp_exchange_is_one_timed_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 8];
        socket.read_exact(&mut buffer).await.unwrap();
        socket.write_all(&buffer).await.unwrap();
    });
    let ctx = Context::new();
    let connected = execute_action(
        "std/tcp-connect@v1",
        &json!({"address": addr}),
        &ctx,
        "connect",
    )
    .await;
    let output = execute_action(
        "std/tcp-exchange@v1",
        &json!({
            "id": connected.value["id"],
            "send": "exchange",
            "expect": "change"
        }),
        &ctx,
        "exchange",
    )
    .await;
    assert!(output.success, "{:?}", output.logs);
    assert_eq!(output.value["sent"], 8);
    assert_eq!(output.value["received"], 8);
    assert_eq!(output.value["response"], "exchange");
    assert_eq!(ctx.resources.drain(), 1);
    server.await.unwrap();
}

#[tokio::test]
async fn protocol_mismatch_and_invalid_scope_fail_before_io() {
    let ctx = Context::new();
    let invalid = execute_action(
        "std/tcp-connect@v1",
        &json!({"address": "127.0.0.1:1", "scope": "global"}),
        &ctx,
        "connect",
    )
    .await;
    assert!(!invalid.success);
    assert!(invalid.logs[0].1.contains("scope"));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connected = execute_action(
        "std/tcp-connect@v1",
        &json!({"address": addr}),
        &ctx,
        "connect",
    )
    .await;
    let id = connected.value["id"].as_str().unwrap();
    let wrong = execute_action(
        "std/udp-send@v1",
        &json!({"id": id, "send": "x"}),
        &ctx,
        "send",
    )
    .await;
    assert!(!wrong.success);
    assert!(wrong.logs[0].1.contains("not UDP"));
    assert_eq!(ctx.resources.drain(), 1);
}
