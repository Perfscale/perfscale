# OSS and Pro feature matrix

Perfscale OSS provides the CLI, native engine, YAML workflows, metrics,
reporters, WASM libraries and Kubernetes Jobs. Pro adds perfscaled agents,
Controlplane, distributed execution and additional protocol modules.

## Platform

| Capability | OSS | Pro |
|---|:---:|:---:|
| CLI and native step engine | ✓ | ✓ |
| k6, JMeter and Locust runners | ✓ | ✓ |
| Fixed, ramping and arrival-rate load | ✓ | ✓ |
| Thresholds, JSON/JUnit/HTML/Arrow reporters | ✓ | ✓ |
| WASM engine and custom libraries | ✓ | ✓ |
| CronJob / scheduled CLI runs | ✓ | ✓ |
| perfscaled agent | — | ✓ |
| Controlplane UI and workspace management | — | ✓ |
| Geo load testing and coordinated workers | — | ✓ |
| Worker heartbeat, disconnect resume | — | ✓ |
| OTP/2FA, passkeys and workspace MFA | — | ✓ |
| Kubernetes and SNMP/LLDP topology graph | — | ✓ |
| Live metrics, run history and audit logs | — | ✓ |

## Protocols and actions

| Workload | OSS action | Pro action |
|---|---|---|
| HTTP/1.1, HTTP/2, HTTP/3 | `std/http@v1` | same |
| WebSocket | `std/ws-*@v1` | same |
| GraphQL query/mutation | `std/graphql@v1` | same |
| gRPC unary and streams | `std/grpc-*@v1` | same |
| TCP and UDP | `std/tcp@v1`, `std/udp@v1` | same |
| PostgreSQL, MySQL, SQLite | `std/db-*@v1` | same |
| NATS core | `std/pubsub@v1` with `driver: nats` | same |
| Shared in-memory/NATS state | `std/*shared_variable@v1` | same |
| Kafka, MQTT, Redis pub/sub | — | `std/pubsub@v1` |
| Redis shared state | — | `std/*shared_variable@v1` with `driver: redis` |
| SOAP and WSDL | — | `pro/soap@v1`, `pro/soap-config@v1` |
| FIX sessions | — | `pro/fix@v1`, `pro/fix-config@v1` |
| SignalR hubs | — | `pro/signalr-*@v1` |
| WebRTC calls and media | — | `pro/webrtc-*@v1` |
| LLM/GPU extended metrics | — | Pro LLM modules |

Planned OSS protocol work is tracked in the open issues: AMQP/RabbitMQ,
NATS JetStream, Redis commands, DNS, SMTP, ClickHouse, SSE/Socket.IO/gRPC-Web,
and native Kafka/MQTT drivers.

## Use cases

### Nightly OSS HTTP regression test

```yaml
# test.yaml
steps:
  - name: health
    use: std/http@v1
    with:
      method: GET
      url: https://api.example.com/health
      check:
        status: 200
        json:
          status: ok
config:
  vus: 20
  duration: 2m
  report:
    reporters:
      - use: std/report/html@v1
        with: { path: nightly.html }
after:
  - name: SLO
    use: std/thresholds@v1
    with:
      http_req_failed: ["rate<0.01"]
      http_req_duration: ["p95<250"]
```

```bash
perfscale run -f test.yaml -c config.yaml
# Kubernetes: helm install nightly perfscale/perfscale \
#   --set schedule="0 3 * * *" --set-file scenario.test=test.yaml
```

### Open-model arrival-rate test

```yaml
steps:
  - name: checkout
    use: std/http@v1
    with: { method: POST, url: https://api.example.com/checkout, json: { sku: "book" } }
config:
  arrival:
    max_vus: 256
    stages:
      - { duration: 30s, rate: 100 }
      - { duration: 2m, rate: 1000 }
      - { duration: 30s, rate: 0 }
```

New requests are offered at the configured rate even when the target slows
down. Watch `dropped_iterations`, `engine_arrival_queue_wait_ms` and p95/p99,
not just achieved RPS.

### Pro geo load test

Create one native test and select perfscaled agents in two or more regions.
Controlplane assigns the same `runId` and a coordinated `startAt`, streams
regional metrics, reconnects a worker after a short disconnect, and aggregates
regional results. Use the geo run page to cancel all workers together.

### Pro Kafka producer/consumer

```yaml
steps:
  - name: orders
    use: std/pubsub@v1
    with:
      driver: kafka
      url: kafka://broker-1:9092,broker-2:9092
      subject: orders
      publish:
        key: order-${uuid}
        value: { "region": "eu", "attempt": 1 }
      subscribe: { count: 100, timeout_ms: 5000 }
```

### Pro persistent SignalR workload

```yaml
steps:
  - name: connect
    use: pro/signalr-connect@v1
    with: { url: https://hub.example.com/live, id: hub }
  - name: invoke
    use: pro/signalr-invoke@v1
    with:
      id: hub
      target: SubmitOrder
      arguments: [{ "sku": "book", "quantity": 1 }]
      repeat: 20
  - name: receive
    use: pro/signalr-recv@v1
    with: { id: hub, count: 20, timeout_ms: 5000 }
  - name: close
    use: pro/signalr-close@v1
    with: { id: hub }
```

## Choosing a runner

- Use **OSS CLI** for local development, CI and scheduled Kubernetes Jobs.
- Use **Pro** when you need regional agents, centralized workspaces,
  additional protocols or infrastructure topology.
- Keep scenarios in the shared native YAML format when possible: the same
  steps run locally and on perfscaled agents.

See [runnable examples](../examples/), [YAML reference](yaml-reference.md),
and [benchmark methodology](benchmarks.md).
