# Built-in actions

Actions are the units a native test's `steps` are made of. Each step names an
action in `use`, passes parameters in `with`, and may assert on the result in
`check`.

Full IDs carry a namespace and version (`std/http@v1`); the short aliases
(`http`, `graphql`, `tcp`, `udp`, `pubsub`, `llm`, `ws`, `ws-connect`, `ws-send`, `ws-recv`, `ws-ping`,
`ws-close`, `grpc`, `grpc-connect`, `grpc-call`, `grpc-stream-open`,
`grpc-stream-send`, `grpc-stream-recv`, `grpc-stream-close`, `db-connect`,
`db-query`, `db-tx-begin`, `db-tx-commit`, `db-tx-rollback`, `db-close`,
`db-tpcab-init`, `db-tpcab`, `check`, `random`, `sleep`,
`log`, `file-read`, `read-json`, `pick`, `file-write`, `child_process`, `kill_process`,
`set_shared_variable`, `get_shared_variable`) resolve to the
same implementations.

Two further namespaces sit outside the built-ins: `pro/*` actions are
proprietary modules registered by the agent build, and `lib/<alias>/<step>`
(RFC 009) invokes a **custom step exported by a WASM library** declared in
`libraries:` — the component receives the interpolated `with:` params and
returns the same success/output/logs/metrics shape built-ins produce. See
[Libraries](libraries.md#custom-steps-libaliasstep).

## `std/http@v1`

Perform one HTTP request per iteration. Timing feeds the run's metrics.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `url` | string | **required** | Absolute URL |
| `method` | string | `GET` | Any HTTP method, including extension methods like `QUERY` (safe method with a body, [draft-ietf-httpbis-safe-method-w-body](https://datatracker.ietf.org/doc/draft-ietf-httpbis-safe-method-w-body/)) |
| `version` | string | `http1` | `http1` / `http1.1`, `http2` (TLS ALPN), `http2-prior` (plaintext HTTP/2 prior knowledge), or `http3` (QUIC, HTTPS only). With the default `per-vu` pool (and `dedicated`) each VU holds **its own HTTP/2 connection per origin**, as a real client would; `shared` multiplexes every VU onto one. HTTP/3 multiplexes a shard's VUs onto one QUIC connection on `per-vu` and gives each VU its own on `dedicated`. An `http2` origin that does not negotiate `h2` falls back to HTTP/1.1. Composes with `source_ips`. HTTP/3 requires the native build |
| `headers` | object | — | `{ "Name": "Value" }`, string values only |
| `body` | string \| object | — | String → `text/plain`; object → serialized JSON with `application/json`. Mutually exclusive with `multipart` |
| `multipart` | array | — | Send `multipart/form-data` — see [Multipart uploads](#multipart-uploads). Mutually exclusive with `body` |
| `timeout` | integer (ms) | `10000` | Per-request timeout |
| `insecure` | boolean | `false` | Skip TLS certificate verification — for self-signed targets like `perfscale serve --tls`. Never use against hosts you don't control |
| `pool` | string | `per-vu` | `per-vu` pins the step to the VU's HTTP client shard; `shared` puts every VU on one process-global client; `dedicated` gives every VU its own client, held until the VU exits — see [Dedicated per-VU connections](#dedicated-per-vu-connections) |
| `source_ips` | string \| array | — | Local source addresses to bind outgoing connections to — see [Source IPs](#source-ips). VU `i` is pinned to `ips[(i-1) % n]` |

**Output** (available via `outputs` / `__last__`):

```json
{
  "status": 200,
  "body": "...",
  "duration_ms": 42.37,
  "headers": { "content-type": "application/json", "x-request-id": "abc-123" }
}
```

Header names are lowercase; repeated headers are joined with `", "`. Reuse
them in later steps via `${{ resp.headers.x-request-id }}`.

Responses with a textual content type (`text/*`, `application/json`,
`application/*+json`, `application/*+xml`, …) arrive in `body` as before.
Binary payloads (e.g. `application/octet-stream`) instead return an empty
`body` plus a `body_base64` field — which is how a fetched protobuf
FileDescriptorSet flows into a gRPC step:
`descriptor_set: "${{ fetch.body_base64 }}"`. A missing content type is
sniffed: valid UTF-8 behaves as text, anything else as binary.

Responses the server compresses (`Content-Encoding: gzip`) are transparently
decoded before any of this, so `body` and `${{ feed.body.posts }}` paths see
the plain payload — request `Accept-Encoding: gzip` explicitly via `headers`
to opt in. Decoding is response-only: request bodies are never compressed.

Statuses ≥ 400, transport errors, and timeouts count as failed requests in
`http_req_failed`. A timeout is logged distinctly (`→ TIMEOUT after ...ms`).

### Dedicated per-VU connections

`pool: dedicated` gives every VU its own HTTP client, created on the VU's
first request and held until the VU exits — think time (`std/sleep@v1`)
between steps does not close the connection. This is the mode for "N virtual
users = N standing keep-alive connections" scenarios: the default shard
pools cap idle connections at 64 per host per shard, so past
~`shards × 64` VUs a VU's idle connection is evicted between its requests
and every request reconnects (connect churn, TIME_WAIT buildup). Dedicated
mode removes that ceiling.

```yaml
with:
  url: http://target:8080/api
  pool: dedicated
```

Semantics and costs:

- Each VU's client lives in a run-scoped registry keyed
  `(vu_id, insecure, source_ip, version)` and is dropped when the VU exits (fixed,
  staged ramp-down, and arrival-rate workers alike) — connections close at
  VU exit, not at iteration end and not at process exit.
- Composes with `source_ips`: the VU's client is bound to its pinned source
  address, so both pinnings hold simultaneously.
- `http_req_duration` semantics are unchanged; note that with a dedicated
  client the TCP/TLS connect happens once per VU — the VU's first request
  includes it, subsequent ones don't (same as the other modes, but the
  warm-up happens exactly once per VU now).
- Connections idle longer than 60 s are recycled, like every pool mode — a
  target that drops idle sockets sooner will surface as reconnects.
- Memory: a client with one idle socket costs well under 100 KB; 5 000 VUs
  in dedicated mode add a few hundred MB of process RSS total. The first
  request of a run logs `pool: dedicated — one HTTP client per VU`.
- `pool: dedicated` is an `std/http@v1` mode; `std/graphql@v1` accepts only
  `per-vu` / `shared`.

### Source IPs

`source_ips` binds outgoing connections to local source addresses — the
multiplier for the ~64k-concurrent-connections-per-endpoint budget: the
ephemeral source-port space is per (source IP, destination IP, destination
port) tuple, so one machine talking to one endpoint over one address caps
out below 64k sockets. Entries are bare IPs or CIDR prefixes, IPv4 and IPv6:

```yaml
with:
  url: http://target:8080/api
  source_ips: ["10.0.0.2", "10.0.0.16/28", "fd00::/120"]
```

A CIDR expands to every address of the prefix (including network/broadcast —
a non-bindable address fails loudly at connect time); the expanded list is
capped at 4096 addresses, over which lint and run validation fail with a
"narrow the prefix" error. Virtual user `i` is pinned to `ips[(i-1) % n]`,
stable across iterations, so each VU keeps one warm keep-alive pool per its
(shard, source IP) client. Clients are built lazily — a large list does not
pre-allocate thousands of connection pools; a run creates at most as many
source-IP clients as distinct (shard, address) pairs its VUs actually use.

The addresses must exist on the load generator's interfaces (e.g. extra
loopback aliases: `sudo ifconfig lo0 alias 127.0.0.2 up` on macOS; Linux
routes all of 127/8 by default). The first request of a run logs how many
source addresses are active. `source_ips` takes no `${{ … }}` interpolation —
the list is validated at lint and cached. With `pool: dedicated` the VU's
own client is bound to its pinned address — the key becomes
(vu_id, address) instead of (shard, address).

The effect is measured by the bench `sourceips` suite (see
[Benchmarks](../benchmarks.md#suites)): VUs holding standing keep-alive
connections against a narrowed ephemeral port range, from one source IP
vs several loopback addresses — one IP tops out at the port budget and the
remaining VUs fail to connect (`EADDRNOTAVAIL`), several IPs hold them all.

### Multipart uploads

`multipart` sends `multipart/form-data` (file uploads, HTML-form-style
endpoints). Each array element is one part:

| Part field | Required | Description |
|---|---|---|
| `name` | yes | Form field name |
| `value` | one of value/file | Text field content |
| `file` | one of value/file | Path to a file on disk (relative to the working directory) |
| `filename` | no | Filename sent to the server; defaults to the file's basename |
| `content_type` | no | MIME type of the part (e.g. `application/octet-stream`) |

```yaml
steps:
  - name: upload report
    use: std/http@v1
    with:
      method: POST
      url: "https://api.example.com/upload"
      multipart:
        - name: file
          file: ./fixtures/report.csv
          content_type: text/csv
        - name: description
          value: "uploaded by ${{ __last__.status }} check run"
    check:
      status: 201
```

Notes:

- The `Content-Type: multipart/form-data; boundary=…` header is set
  automatically — don't add it to `headers`.
- `${{ ... }}` placeholders work in part values and paths, like everywhere
  else in `with:`.
- Files are read from disk on every iteration: the OS page cache makes
  repeats cheap, and a file changed between runs is picked up. Under high
  RPS prefer small fixture files.
- A missing/unreadable file fails the step before any request is sent.

### Redirects

Every `version` follows redirects automatically, up to 10 hops: `303` becomes
a body-less `GET` (except for `HEAD`), `301` / `302` turn a `POST` into a
`GET`, `307` / `308` keep the method and body. A redirect to another host or
port drops `Authorization`, `Cookie`, `Proxy-Authorization` and
`WWW-Authenticate`. The step's `duration_ms` covers the whole chain.

### Compression

Every version (`http1`, `http2`, `http2-prior`, and `http3`) sends
`accept-encoding: gzip` unless the request already sets `accept-encoding` or
`range`. Gzip responses are transparently decompressed, and `content-encoding`
and `content-length` are removed from the returned headers.
`max_response_body_bytes` applies to the decompressed body as well as the
compressed stream.

## `std/graphql@v1`

Send one GraphQL operation (query or mutation) per iteration over HTTP, with
optional schema validation against the endpoint's introspected schema. See the
full walkthrough in [GraphQL load testing](graphql.md).

| Parameter | Type | Default | Description |
|---|---|---|---|
| `url` | string | **required** | GraphQL endpoint, e.g. `https://api.example.com/graphql` |
| `query` | string | one of query/query_file | Inline GraphQL document |
| `query_file` | string (path) | one of query/query_file | Read the document from a `.graphql` file. Filesystem access: requires `allow_file_actions`, honours `fs_root` |
| `variables` | object | — | Query variables. `${{ … }}` interpolation applies, and single-brace `${…}` generator tokens (`${uuid}`, `${rand}`, `${now}`) expand per execution |
| `operation` | string | — | `operationName` to execute. Required when the document holds several operations; also the per-operation metrics tag |
| `method` | string | `POST` | `POST` (JSON body) or `GET` (URL query parameters, for CDN-cacheable reads) |
| `headers` | object | — | `{ "Name": "Value" }`, string values only |
| `timeout` | integer (ms) | `10000` | Per-request timeout |
| `insecure` | boolean | `false` | Skip TLS certificate verification |
| `introspection` | boolean | `true` | Fetch the endpoint's schema once per run and validate every query before sending. Fetch failure degrades to unvalidated runs (logged once) |
| `schema_file` | string (path) | — | Validate against a local SDL file instead of introspection (fallback for endpoints with introspection disabled). Same filesystem rules as `query_file` |
| `pool` | string | `per-vu` | `per-vu` pins the step to the VU's HTTP client shard (the `std/http@v1` behaviour); `shared` puts every VU on one process-global client |

**Output** (available via `outputs` / `__last__`):

```json
{
  "status": 200,
  "data": { "viewer": { "id": "u-1" } },
  "errors": [ { "message": "widgets timed out" } ],
  "body": "{\"data\":…}",
  "duration_ms": 12.31,
  "headers": { "content-type": "application/json" }
}
```

`data` and `errors` are the decoded GraphQL payload (`errors` only present
when the server sent it); `body` keeps the raw text for `body_contains`
checks. Extraction reads the structured payload:
`${{ create.data.createWidget.id }}`.

Response semantics follow the GraphQL-over-HTTP reality: statuses ≥ 400 fail
the step; a `200` with `errors` and no `data` fails; partial `data` plus
`errors` passes (the server resolved what it could) and the errors are
counted in the `graphql_errors` metric.

A syntax error, a schema-validation failure, or an unreadable `query_file`
fails the step **before** any request is made — the target never sees a
malformed query.

```yaml
steps:
  - name: fetch viewer
    use: std/graphql@v1
    with:
      url: https://api.example.com/graphql
      query: |
        query GetViewer($id: ID!) {
          viewer(id: $id) { id name }
        }
      variables: { "id": "${{ vars.viewer_id }}" }
    check:
      status: 200
    outputs: viewer

  - name: rename widget
    use: std/graphql@v1
    with:
      url: https://api.example.com/graphql
      query_file: ./queries/rename-widget.graphql
      variables: { "id": "${{ viewer.data.viewer.id }}", "name": "w-${seq}" }
```

Metrics: `graphql_req_duration` (histogram, with the derived
`graphql_req_failed` rate), `graphql_errors` (counter), and
`graphql_op_<operationName>_duration` when the operation is named — plus the
standard `http_req_*` aggregates every HTTP step feeds.

## `std/tcp@v1`

Open a raw TCP connection, optionally send a payload, optionally read a
response, and time the whole exchange. No protocol framing — the building block
for probing arbitrary line/binary services (Redis, SMTP, custom gateways).

| Parameter | Type | Default | Description |
|---|---|---|---|
| `host` | string | **required*** | Target host (with `port`) |
| `port` | integer | **required*** | Target port |
| `address` | string | — | `host:port` shorthand, instead of `host`+`port` |
| `send` | string | — | Text payload to write after connecting |
| `send_base64` | string | — | Base64 payload for binary protocols. Mutually exclusive with `send` |
| `read` | boolean | `true` if `expect` is set, else `false` | Read one response chunk |
| `read_bytes` | integer | `65536` | Cap on bytes read |
| `expect` | string | — | Substring the response must contain (implies `read`) |
| `timeout` | integer (ms) | `10000` | Timeout for connect + exchange |

\* Provide either `address` **or** `host` + `port`.

**Output** (available via `outputs` / `__last__`):

```json
{ "connected": true, "sent": 4, "received": 4, "response": "pong", "duration_ms": 0.63 }
```

`response` is UTF-8 lossy — for binary services assert on `received` rather than
the string. Connection failures, timeouts, and an `expect` mismatch mark the
step failed and count toward `http_req_failed`; timing lands in
`http_req_duration` alongside HTTP and UDP, so percentiles are comparable across
transports.

## `std/udp@v1`

Send a UDP datagram to the target and optionally wait for a reply. Round-trip
latency is measured from send to the reply datagram (or just the send when no
reply is expected). Same `with` fields as `std/tcp@v1`, except `send`
(or `send_base64`) is **required**.

UDP is connectionless: a "successful" send only means the datagram left the
host. Set `read` (or `expect`) to actually validate a response.

**Output:**

```json
{ "sent": 4, "received": 4, "response": "pong", "duration_ms": 0.21 }
```

## `std/tcp-connect@v1` / `std/udp-connect@v1`

Open and park a raw socket for multiple exchanges. Use `std/tcp-send@v1`, `std/tcp-recv@v1`, `std/tcp-close@v1` (and the corresponding `udp-*` actions) with the returned `id`. `send` accepts text or `send_base64`; receive accepts `read_bytes`, `expect`, and `timeout`. `std/tcp-exchange@v1` and `std/udp-exchange@v1` perform send→receive in one step and one latency sample, the preferred shape for request/response benchmarks.

```yaml
- use: std/tcp-connect@v1
  with: { address: 127.0.0.1:50052, scope: vu }
  outputs: socket
- use: std/tcp-send@v1
  with: { id: "${{ socket.id }}", send: "ping-${seq}" }
- use: std/tcp-recv@v1
  with: { id: "${{ socket.id }}", expect: ping, timeout: 1000 }
- use: std/tcp-close@v1
  with: { id: "${{ socket.id }}" }
```

`scope: iteration` (default) closes unclosed sockets at iteration end. `scope: vu` keeps the socket across iterations and reuses a later connect to the same protocol and address, returning `reused: true`; VU exit closes it. UDP keeps its bound source port and filters replies with the connected peer address. Raw sockets have no message framing: each TCP receive returns one available chunk, and each UDP receive returns one datagram.

## `std/pubsub@v1`

> Concept-level walkthrough (drivers, producer/consumer patterns, metrics,
> thresholds): [Pub/Sub guide](pubsub.md).

Publish messages to a subject and/or wait for messages on it — a one-shot
pub/sub exchange measuring publish and end-to-end latency. The transport is
pluggable behind a **driver**:

| Driver | Transport |
|---|---|
| `memory` (default) | In-process broadcast bus — no broker needed. The bus is process-global: one channel per subject shared by all VUs, so one VU's publish is delivered to every VU subscribed to that subject (cross-VU fan-out is a feature) |
| `nats` | A real NATS server (core NATS, no JetStream) via `async-nats` |

Proprietary drivers (Kafka, Redis, …) register through the same seam in the
pro build; an unknown `driver` value fails the step listing the registered
drivers, which is how you learn your build lacks them.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `driver` | string | `memory` | `memory`, `nats`, or a downstream-registered driver |
| `subject` | string | **required** | NATS subject / in-memory topic name |
| `url` | string | — | Broker URL; required by `nats`, ignored by `memory` |
| `publish` | string \| array | — | One message or a list; non-strings are serialized to JSON text |
| `subscribe` | object | — | `{ count, until_contains, timeout_ms }` — wait for `count` messages (default `1`) that each contain `until_contains` (optional), within `timeout_ms` (default `5000`) |
| `options` | object | — | Driver-specific tuning passed through verbatim — ignored by the built-in drivers; pro drivers (Kafka, Redis, MQTT) use it for QoS, consumer groups, auth, … |
| `scope` | string | `exchange` | Connection lifetime: `exchange` opens a fresh broker connection per exchange (connect cost included, see `pubsub_connect_ms`); `vu` keeps one connection per VU and reuses it across exchanges. Broker drivers only; `memory` ignores it |
| `flush` | string | `message` | Publish ack mode: `message` flushes and awaits the broker ack after publishing (`pubsub_publish_ms` = round trip); `none` is fire-and-forget (`pubsub_publish_ms` = enqueue). Pairs with `scope: vu`; with `scope: exchange` one unsampled flush still runs before the connection drops |

At least one of `publish` / `subscribe` is required. When both are given the
subscription is established **first**, so a same-subject roundtrip sees its
own messages. Publish-only is a pure producer step (success = all publishes
accepted); subscribe-only is a pure consumer step. The step fails on connect
failure, publish error, or a subscribe timeout — the error reports how many
of `count` arrived and how many the `until_contains` matcher rejected.

**Output:**

```json
{ "driver": "memory", "subject": "orders.created", "published": 2,
  "received": 1, "duration_ms": 3.21,
  "body": "<joined received payloads>",
  "metrics": { "pubsub_msgs_published": 2, "pubsub_msgs_received": 1,
               "pubsub_connect_ms": [2.1], "pubsub_publish_ms": [0.8],
               "pubsub_errors": 0, "pubsub_e2e_ms": [1.2] } }
```

`received` / `body` and the `pubsub_msgs_received` / `pubsub_e2e_ms` metrics
appear only when `subscribe` is given. `pubsub_e2e_ms` holds one sample per
matched message: start of the publish phase → consumed. `pubsub_connect_ms`
holds one sample per exchange that opened a broker connection — every
exchange under `scope: exchange`, only the first of each VU under
`scope: vu`. `pubsub_publish_ms`
holds one sample per published message — the transport's publish-call
latency (for `nats` with `flush: message` the last message's sample
includes the batch flush + ack).
`pubsub_errors` is emitted on every exchange and adds the synchronous failure
flag to driver-reported asynchronous failures (Kafka delivery errors, MQTT ack
timeouts, Redis pipeline error replies), so it can exceed 1 per exchange;
asynchronous errors do not fail the step. It is 0 on success — the `db_errors`
convention. `${…}` generator tokens expand per
execution in `subject`, `publish`, and `subscribe.until_contains`; one
execution is one message, so the payload and the matcher share one
`${seq}` / `${vu}`. `body` is the
newline-joined matched payloads, so `check: { body_contains: … }` works.

**Examples.** In-memory roundtrip (no broker — both sides in one step):

```yaml
steps:
  - name: order events roundtrip
    use: std/pubsub@v1
    with:
      subject: orders.created
      publish: ["order-1 created", "order-2 created"]
      subscribe: { count: 2, until_contains: created, timeout_ms: 2000 }
    check:
      body_contains: order-2
```

NATS publish-only producer:

```yaml
steps:
  - name: produce order events
    use: std/pubsub@v1
    with:
      driver: nats
      url: nats://127.0.0.1:4222
      subject: orders.created
      publish:
        - '{"id":"ord-1","total":42.50}'
        - '{"id":"ord-2","total":17.00}'
```

NATS consumer with matcher, timeout, and a check block:

```yaml
steps:
  - name: await shipment event
    use: std/pubsub@v1
    with:
      driver: nats
      url: nats://127.0.0.1:4222
      subject: orders.shipped
      subscribe: { count: 1, until_contains: '"id":"ord-1"', timeout_ms: 3000 }
    check:
      body_contains: ord-1
    outputs: shipment
```

## `std/set_shared_variable@v1`

> Concept-level walkthrough (declaration, patterns, drivers):
> [Shared variables guide](shared-variables.md).

Atomically mutate a shared variable — one run-scoped key/value store shared
by every VU in the process, for cross-VU coordination (shared counters,
producer/consumer queues, barriers) that immutable per-VU `variables` cannot
express. Names must be **declared** in the config file's
[`shared_variables:`](../yaml-reference.md#config--c-configyaml) block; a step
referencing an undeclared name, or an `op` incompatible with the declared
type (`increment` on a list), fails configuration validation before any VU
starts.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `driver` | string | `memory` | `memory` (process-global store) or a downstream-registered driver (pro builds: Redis, …). An unknown value fails the step listing the registered drivers |
| `name` | string | **required** | Declared shared-variable name |
| `op` | string | `set` | `set` (any type), `increment` (number — `value` is the delta), `append` (list — `value` is the element) |
| `value` | any | **required** | New value / increment delta / appended element |

`increment` returns the new value, `append` the new list length, `set` the
stored value. Every op is a single atomic acquisition — there is no
read-modify-write pair to race.

**Output:**

```json
{ "driver": "memory", "name": "approved_count", "op": "increment",
  "value": 3, "duration_ms": 0.03 }
```

## `std/get_shared_variable@v1`

Atomically read a shared variable, optionally blocking until a condition
holds.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `driver` | string | `memory` | `memory` or a downstream-registered driver |
| `name` | string | **required** | Declared shared-variable name |
| `op` | string | `get` | `get` (any type) or `pop` (list: remove and return the first element FIFO; `null` when empty) |
| `wait_for` | object | — | `{ exists \| equals: <json> \| length_gte: <int>, timeout_ms }` — block until the condition holds; exactly one condition key, `timeout_ms` default `5000` |
| `extract` | object | — | `{ key: dotted-path }` — pull fields out of the value; same `$.a.b[0]` syntax as [`std/llm@v1`'s extract](#stdllmv1) |

`wait_for` polls with a small async sleep (no spinning). On timeout the step
**fails** (`[err]` line, the same contract as `std/pubsub@v1`'s subscribe),
reporting the last observed value — a slow producer is an assertion failure,
not a silent `null`.

**Output:**

```json
{ "driver": "memory", "name": "pending_orders", "op": "pop",
  "value": {"id": "ord-1"}, "duration_ms": 0.05 }
```

With `extract`, each extracted key is added at the top level instead of
`value` (unresolvable paths map to `null`). A `wait_for` wait adds
`waited_ms` to the output and a `shared_variable_wait_ms` metric sample.

**Examples.** Producer/consumer queue over a shared list:

```yaml
# config.yaml
shared_variables:
  pending_orders: []      # type inferred: list
```

```yaml
# producer step
- name: enqueue order
  use: std/set_shared_variable@v1
  with: { name: pending_orders, op: append, value: { id: "ord-${seq}" } }

# consumer step — block until something is there, then take it
- name: dequeue order
  use: std/get_shared_variable@v1
  with:
    name: pending_orders
    op: pop
    wait_for: { length_gte: 1, timeout_ms: 10000 }
    extract: { order_id: $.id }
```

Shared counter:

```yaml
# config.yaml
shared_variables:
  approved_count: 0       # type inferred: number
```

```yaml
- name: count approval
  use: std/set_shared_variable@v1
  with: { name: approved_count, op: increment, value: 1 }
```

## `std/llm@v1`

> Concept-level walkthrough (endpoints, examples, metrics, thresholds):
> [LLM guide](llm.md).

Send one LLM chat-completion request per iteration, streaming by default,
measuring time-to-first-token (TTFT), generation throughput, and token usage.
Three endpoint wire formats:

| Endpoint | Wire format |
|---|---|
| `openai` (default) | OpenAI chat completions — also OpenAI-compatible servers (Ollama, vLLM, LM Studio, …). Sends `stream_options: { include_usage: true }` when streaming |
| `anthropic` | Anthropic messages API; sends `anthropic-version: 2023-06-01`, key as `x-api-key` |
| `generic` | Body is the `params` object verbatim; response fields pulled out via `extract` |

| Parameter | Type | Default | Description |
|---|---|---|---|
| `endpoint` | string | `openai` | `openai`, `anthropic`, or `generic` |
| `url` | string | **required** | Completion endpoint URL |
| `model` | string | — | Model name; required for `openai` / `anthropic` |
| `prompt` | string | one of prompt/prompts/messages | Sugar for a single `user` message (mutually exclusive with `messages`) |
| `prompts` | array of strings | one of prompt/prompts/messages | Prompt pool: each request sends one entry, chosen at random, as its single `user` message |
| `messages` | array | one of prompt/prompts/messages | `[{ role, content }]` chat messages |
| `max_tokens` | integer | `256` | Completion token cap |
| `stream` | boolean | `true` (`openai`/`anthropic`), `false` (`generic`) | Stream the response as SSE |
| `api_key` | string | — | `Authorization: Bearer` (`openai`/`generic`) or `x-api-key` (`anthropic`) |
| `headers` | object | — | Extra request headers, string values |
| `params` | object | — | Passthrough body fields (`temperature`, …); for `generic` it IS the body |
| `extract` | object | — | `generic` only: `{ text, prompt_tokens, completion_tokens }` — each a dotted path (`$.usage.completion_tokens`, `$.choices[0].text`) or a regex with one capture group |
| `timeout_ms` | integer (ms) | `120000` | Whole-request timeout (connect → last chunk) |

A non-2xx status fails the step with the status and the first ~500 characters
of the error body.

**Output:**

```json
{ "endpoint": "openai", "model": "gpt-4o-mini", "status": 200,
  "ttft_ms": 120.31, "duration_ms": 850.02,
  "prompt_tokens": 12, "completion_tokens": 96,
  "tokens_per_sec": 131.5, "chunks": 34, "text": "…",
  "metrics": { "llm_ttft_ms": [120.31], "llm_tokens_per_sec": [131.5],
               "llm_prompt_tokens": 12, "llm_completion_tokens": 96,
               "llm_chunks": 34 } }
```

`ttft_ms` appears only for streamed responses (TTFT = request start → first
content chunk); `tokens_per_sec` divides completion tokens by the generation
time after the first token, falling back to the whole request time when no
TTFT was measured. `text` is truncated to ~4 KiB. `llm_ttft_ms` /
`llm_tokens_per_sec` are trends (percentile-able in `std/thresholds@v1`);
`llm_prompt_tokens` / `llm_completion_tokens` / `llm_chunks` are counters.

**Examples.** Local Ollama (OpenAI-compatible, no key):

```yaml
steps:
  - name: llama completion
    use: std/llm@v1
    with:
      url: http://127.0.0.1:11434/v1/chat/completions
      model: llama3.1
      prompt: "Summarize the CAP theorem in two sentences."
      max_tokens: 128
    check:
      status: 200
```

Anthropic streaming with a key from the environment:

```yaml
steps:
  - name: claude completion
    use: std/llm@v1
    with:
      endpoint: anthropic
      url: https://api.anthropic.com/v1/messages
      model: claude-sonnet-4-5
      api_key: ${{ env.ANTHROPIC_API_KEY }}
      prompt: "Explain backpressure in one paragraph."
```

Generic endpoint with field extraction:

```yaml
steps:
  - name: tgi generate
    use: std/llm@v1
    with:
      endpoint: generic
      url: http://127.0.0.1:8080/generate
      params:
        inputs: "Tell me a joke."
        parameters: { max_new_tokens: 64 }
      extract:
        text: "$.generated_text"
        completion_tokens: '"generated_tokens": (\d+)'
```

## WebSocket: `std/ws@v1` and the `std/ws-*@v1` family

> Concept-level walkthrough (styles, dynamic messages, assertions, metrics):
> [WebSocket guide](websocket.md).

Two ways to load-test a WebSocket endpoint:

- **One-shot session** — `std/ws@v1` opens a connection, exchanges messages,
  and closes, all in one step (like a FIX session). Simplest; the whole
  session is timed as one `http_req_duration` sample.
- **Live connection** — `std/ws-connect@v1` opens a connection that stays up
  across steps within the iteration; `ws-send` / `ws-recv` / `ws-ping` /
  `ws-close` address it by the **id** the connect step returned. Use this to
  interleave WS traffic with other steps (e.g. subscribe over WS, trigger via
  HTTP, assert the push arrives).

A connection left open at the end of an iteration is dropped abruptly (no
Close handshake) — call `std/ws-close@v1` for a graceful shutdown. Live
connections never survive into the next iteration, and `ws-connect` inside
`before:` setup is not useful (the setup context is gone before VUs start).

### Connection profile

All connect-capable steps (`std/ws@v1`, `std/ws-connect@v1`) accept the same
target parameters, inline or bundled as a profile object under `connection`
(inline fields win). A profile defined in a config `before:` step travels as
`connection: "${{ config.<name> }}"`.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `url` | string | **required** | `ws://` or `wss://` target |
| `headers` | object | — | Extra handshake headers (auth tokens etc.) |
| `subprotocols` | array \| string | — | Offered `Sec-WebSocket-Protocol` values (e.g. `graphql-ws`) |
| `skipTLSVerify` | boolean | `false` | Accept any server certificate (self-signed staging only) |
| `connection` | object \| string | — | A profile supplying defaults for any field above |

`timeout` (integer ms, default `10000`) is accepted inline by both steps but
is **not** part of the profile — a `timeout` inside `connection` is ignored.
For `std/ws-connect@v1` it bounds the handshake; for `std/ws@v1` the whole
session.

### `std/ws-connect@v1`

Opens a live connection. Output:

```json
{ "id": "ws-1", "connected": true, "subprotocol": "graphql-ws", "duration_ms": 3.1 }
```

`subprotocol` is the server-negotiated protocol, or `null` when the server
picked none. The handshake feeds `http_req_duration`; a failed handshake
counts in `http_req_failed` and the output is
`{ "connected": false, "error": "…", "duration_ms": … }`.

Store the output (`outputs: feed`) and pass `id: "${{ feed.id }}"` to the
other `ws-*` steps. Ids are minted per VU (`ws-1`, `ws-2`, …) and are valid
only inside that VU's current iteration.

### `std/ws-send@v1`

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Connection id from `std/ws-connect@v1` |
| `send` | string | one of send/send_base64 | Text payload; `${…}` tokens expand per send (see below) |
| `send_base64` | string | one of send/send_base64 | Binary payload |
| `repeat` | integer | `1` | Emit N messages from the one template |
| `interval_ms` | integer | `0` | Gap between repeated sends |
| `timeout` | integer (ms) | `10000` | For the whole send loop |

**Output**: `{ "sent": N, "bytes": B, "duration_ms": …, "metrics": { "ws_msgs_sent": N } }`.
Counts toward the `ws_msgs_sent` rate. A transport error fails the step and
drops the connection — later steps on that id get an "unknown connection id"
error. A parameter error (e.g. both `send` and `send_base64`) leaves the
connection usable.

Text payloads may embed single-brace `${…}` tokens, expanded anew per send —
distinct from the engine's `${{ … }}`, which resolves once before the action
runs:

| Token | Expands to |
|---|---|
| `${seq}` | Monotonic counter, unique per message (keeps counting across sends on the same connection) |
| `${uuid}` | Random 32-hex id |
| `${now}` | UTC `YYYYMMDD-HH:MM:SS.sss` (FIX SendingTime shape) |
| `${now_ms}` | Unix milliseconds |
| `${now_iso}` | UTC RFC 3339 `YYYY-MM-DDTHH:MM:SS.sssZ` |
| `${rand(a,b)}` | Random integer in `[a,b]` |
| `${randf(a,b[,dp])}` | Random float, `dp` decimals (default 2) |
| `${choice(x\|y\|z)}` | Random pick |

Unknown tokens are left verbatim. `send_base64` payloads are decoded once and
sent as-is — no token expansion.

### `std/ws-recv@v1`

Reads until a **stopping rule** is satisfied — not reaching it within
`timeout` fails the step:

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Connection id |
| `until_contains` | string | — | Stop when a message contains this substring (mutually exclusive with `until_json`) |
| `until_json` | object | — | Stop when a message JSON-subset-matches (pattern fields must equal; extra fields ignored) |
| `count` | integer | `1` | Without an `until_*` rule: stop after N data messages |
| `timeout` | integer (ms) | `10000` | Deadline for the stopping rule |

**Output**:

```json
{ "messages": ["…"], "body": "…", "count": 2, "matched": true, "duration_ms": 8.4,
  "metrics": { "ws_msgs_received": 2, "ws_msg_rtt": [7.9] } }
```

`matched` reports whether the stopping rule was reached (in `count` mode: the
count was reached). Text frames arrive as strings, binary frames as base64
strings; `body` is the newline-joined text form (so
`check: { body_contains: … }` works). Received messages count toward the
`ws_msgs_received` rate. When an `until_*` rule matches and a `ws-send`
preceded it on this connection, the send→match time is recorded as a
`ws_msg_rtt` histogram sample — the application-level message round trip.

Every message read along the way stays in `messages`, whatever the outcome.
If the peer closes or the transport dies before the rule is reached, the step
fails, the output gains an `error` field, and the connection is dropped; a
plain timeout fails the step too but leaves the connection usable for later
steps. Ping/pong frames arriving during the read are ignored as transport
noise.

The step's own `duration_ms` deliberately does **not** feed
`http_req_duration`: how long a server chooses to wait before pushing is not
target latency and would poison the shared percentiles.

### `std/ws-ping@v1`

Transport-level ping→pong round trip: `{ "pong": true, "duration_ms": 0.4 }`.
Takes `id` and `timeout`. The RTT is not aggregated into any histogram —
bound it with `check: { duration_ms_lt: … }` when needed. Data messages
arriving while waiting for the pong are buffered for the next `ws-recv`. No
pong within `timeout` (or a closed connection) fails the step and drops the
connection.

### `std/ws-close@v1`

Graceful close handshake. Takes `id`, `code` (default `1000`, normal
closure), `reason` (default empty) — both sent in the Close frame — and
`timeout`. Output: `{ "closed": true, "duration_ms": … }`, reported even when
the peer does not acknowledge within `timeout`: the socket is gone either way
and the id is released.

### `std/ws@v1` — one-shot session

Profile parameters as above, plus `messages` — a list where each entry is a
string (a `${…}` template to send) or an object:

| Entry field | Description |
|---|---|
| `send` / `send_base64` | Payload, as in `ws-send` |
| `repeat` / `interval_ms` | Stream expansion, as in `ws-send` |
| `until_contains` / `until_json` | Wait for a matching reply before the next entry; yields a `ws_msg_rtt` sample |

```yaml
steps:
  - name: subscribe and await first trade
    use: std/ws@v1
    with:
      url: wss://stream.example.com/feed
      messages:
        - send: '{"op":"subscribe","channel":"trades","id":"sub-${seq}"}'
          until_json: { type: trade }
    check:
      message_matches: { type: trade }
    outputs: feed
```

**Output**: `{ "connected": true, "sent": N, "received": M, "messages": […],
"body": "…", "subprotocol": …, "duration_ms": …, "metrics": { "ws_msgs_sent": N, "ws_msgs_received": M, "ws_msg_rtt": […] } }`.
The whole session is one `http_req_duration` sample; the step fails on
handshake/transport errors or any entry whose `until_*` rule did not match in
time. A mid-session failure still reports everything exchanged up to that
point, plus an `error` field naming the failing entry (`message[i]: …`); a
handshake failure yields `{ "connected": false, "error": "…", "duration_ms": … }`
and counts in `http_req_failed`.

### Limits

Inbound protocol limits come from the WebSocket library defaults: messages up
to 64 MiB, single frames up to 16 MiB — a larger inbound message errors the
connection (and therefore the step reading it). Timeout values, `repeat`
counts, and the `messages` list have no built-in caps.

## gRPC: `std/grpc@v1` and the `std/grpc-*@v1` family

> Concept-level walkthrough (schema sources, streams, assertions, metrics):
> [gRPC guide](grpc.md).

Two ways to load-test a gRPC endpoint:

- **One-shot call** — `std/grpc@v1` opens a channel, loads the schema, makes
  one unary call, and closes, all in one step. Simplest for occasional probes.
- **Live channel** — `std/grpc-connect@v1` opens an HTTP/2 channel that stays
  up across steps within the iteration; `grpc-call` (unary) and the
  `grpc-stream-*` family address it by the **id** the connect step returned.
  Use this for any serious load: the connection and the schema load are paid
  once per iteration, not per call.

Calls are **dynamic**: no protobuf codegen — the schema arrives at run time
and requests/responses are JSON (protobuf-JSON rules: field names accept both
the proto name and its camelCase `json_name`; 64-bit ints are strings; enums
are names).

A channel left open at the end of an iteration is dropped — Live Channels and
streams never survive into the next iteration, and `grpc-connect` inside
`before:` setup is not useful (the setup context is gone before VUs start).

### Channel profile

`std/grpc@v1` and `std/grpc-connect@v1` accept the same target parameters,
inline or bundled as a profile object under `connection` (inline fields win).
A profile defined in a config `before:` step travels as
`connection: "${{ config.<name> }}"`.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `url` | string | **required** | `grpc://` (plaintext) or `grpcs://` (TLS) target; a scheme-less host means `grpcs://` |
| `metadata` | object | — | Default call metadata (auth tokens etc.); per-call `metadata` overrides per key |
| `skipTLSVerify` | boolean | `false` | Accept any server certificate (self-signed staging only) |
| `descriptor_set` | string | one schema source | Base64 of a serialized `FileDescriptorSet` (mutually exclusive with `reflection`) |
| `reflection` | boolean | one schema source | `true`: fetch the schema via the server reflection service (v1) |
| `max_recv_size` | integer (bytes) | `16777216` | Inbound message cap (16 MiB) |
| `connection` | object \| string | — | A profile supplying defaults for any field above |

Exactly one schema source is required. `descriptor_set` is a base64
`FileDescriptorSet` — produce one with `protoc --descriptor_set_out`, or fetch
it over HTTP and reference `${{ fetch.body_base64 }}`. With `reflection: true`
the server must enable gRPC reflection; the fetched pool is cached per URL for
the rest of the run, so repeated connects to one server pay one round trip.

`timeout` (integer ms, default `10000`) is accepted inline by both steps but
is **not** part of the profile. For `std/grpc-connect@v1` it bounds connect +
schema load; for `std/grpc@v1` the whole step (connect → schema → call; the
call's `grpc-timeout` header is the remaining budget).

Methods are named `"package.Service/Method"`. A typo fails with a did-you-mean
suggestion when a known method is within edit distance 2.

### Payloads

Requests take `payload` (JSON → dynamic protobuf message) or `payload_base64`
(base64 of the serialized protobuf bytes) — mutually exclusive. String leaves
of `payload` may embed the single-brace `${…}` tokens documented under
[`std/ws-send@v1`](#stdws-sendv1), expanded per call/send (`${seq}` keeps
counting per channel/stream). Responses appear in `body` as JSON under the
same mapping rules.

### `std/grpc-connect@v1`

Opens a live channel and loads the schema. Output:

```json
{ "id": "grpc-1", "connected": true, "duration_ms": 4.8 }
```

Store the output (`outputs: conn`) and pass `id: "${{ conn.id }}"` to the
other `grpc-*` steps. Ids are minted per VU (`grpc-1`, `grpc-2`, …) and are
valid only inside that VU's current iteration. A failed connect or schema
load yields `{ "connected": false, "error": "…", "duration_ms": … }`.

### `std/grpc-call@v1`

One unary call on a live channel.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Channel id from `std/grpc-connect@v1` |
| `method` | string | **required** | `"package.Service/Method"` (unary methods only) |
| `payload` | object \| array \| string | one of payload/payload_base64 | JSON request message; `${…}` tokens expand per call |
| `payload_base64` | string | one of payload/payload_base64 | Serialized protobuf bytes |
| `metadata` | object | — | Per-call metadata (overrides channel defaults per key) |
| `expect_status` | integer | `0` | Expected gRPC status code — the step fails on any other |
| `timeout` | integer (ms) | `10000` | Sent as `grpc-timeout` and enforced locally |

**Output**:

```json
{ "status": 0, "body": { "message": "hello" }, "duration_ms": 2.4,
  "metrics": { "grpc_req_duration": [2.4], "grpc_msgs_sent": 1,
               "grpc_msgs_received": 1, "grpc_msg_rtt": [2.3], "grpc_req_failed": 0 } }
```

On a non-zero status the output carries `error` (the status message) instead
of `body`. `expect_status` makes error-path tests read naturally:
`expect_status: 5` passes when the server returns NOT_FOUND and fails on OK.
A failed RPC fails the step but the channel stays usable (HTTP/2 channels
recover; a dead WebSocket does not). Unary metrics: `grpc_req_duration` and
`grpc_msg_rtt` histograms, `grpc_msgs_sent` / `grpc_msgs_received` counters,
`grpc_req_failed` for RPCs that did not meet `expect_status`.

### `std/grpc@v1` — one-shot call

Channel-profile and call parameters in one step; connects, loads the schema,
calls, closes. Same output as `std/grpc-call@v1`.

```yaml
steps:
  - name: fetch schema
    use: std/http@v1
    with: { url: "https://schema.example.com/echo.pb" }
    outputs: fetch

  - name: unary probe
    use: std/grpc@v1
    with:
      url: grpcs://api.example.com:443
      descriptor_set: "${{ fetch.body_base64 }}"
      method: "echo.v1.Echo/Unary"
      payload: { message: "ping ${seq}" }
    check:
      duration_ms_lt: 500
```

### `std/grpc-stream-open@v1`

Starts a client-streaming, bidi, or server-streaming call on a live channel
and returns a **stream id** (`grpcs-1`, …).

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Channel id |
| `method` | string | **required** | `"package.Service/Method"` (streaming methods only) |
| `payload` | object | server-streaming: required | The single request message for server-streaming methods |
| `payload_base64` | string | — | Serialized form of the above |
| `metadata` | object | — | Per-call metadata |

**Output**: `{ "id": "grpcs-1", "kind": "server"|"client"|"bidi",
"open": true, "duration_ms": … }`.

For server-streaming, the one request goes out at open; for
client-streaming/bidi, messages go out via `std/grpc-stream-send@v1` (passing
`payload` at open is an error). Open returns immediately — the call runs in a
relay task, because a client-streaming server sends its initial metadata only
after the client half-closes. A server-side failure (UNIMPLEMENTED, auth,
…) therefore surfaces at the first recv/close, not at open.

### `std/grpc-stream-send@v1`

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Stream id |
| `payload` | object | one of payload/payload_base64 | JSON message; `${…}` tokens expand per send |
| `payload_base64` | string | one of payload/payload_base64 | Serialized protobuf bytes |
| `repeat` | integer | `1` | Emit N messages from the one template |
| `interval_ms` | integer | `0` | Gap between repeated sends |
| `timeout` | integer (ms) | `10000` | For the whole send loop |

**Output**: `{ "sent": N, "duration_ms": …, "metrics": { "grpc_msgs_sent": N } }`.
Sending on a server-streaming stream is a parameter error (the stream stays
usable). A send that fails because the peer ended the call fails the step and
drops the stream id.

### `std/grpc-stream-recv@v1`

Reads until a **stopping rule** is satisfied — not reaching it within
`timeout` fails the step:

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Stream id |
| `until_contains` | string | — | Stop when a message contains this substring (objects: compact-JSON form) |
| `until_json` | object | — | Stop when a message JSON-subset-matches (mutually exclusive with `until_contains`) |
| `count` | integer | `1` | Without an `until_*` rule: stop after N messages |
| `timeout` | integer (ms) | `10000` | Deadline for the stopping rule |

**Output**:

```json
{ "messages": [ { "message": "hello" } ], "count": 1, "matched": true,
  "duration_ms": 3.1,
  "metrics": { "grpc_msgs_received": 1, "grpc_msg_rtt": [2.9] } }
```

`grpc_msg_rtt` appears only when an `until_*` rule matched and a
`grpc-stream-send` preceded it on this stream — the send→match application
RTT. A plain timeout fails the step but leaves the stream usable; the stream
ending (cleanly or with a status) before the rule is reached fails the step
and drops the stream.

### `std/grpc-stream-close@v1`

Half-closes the request side (client-streaming/bidi: the server sees
end-of-input) and drains remaining server messages until the final status,
bounded by `timeout`.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Stream id |
| `expect_status` | integer | `0` | Expected final gRPC status code |
| `timeout` | integer (ms) | `10000` | Drain deadline |

**Output**: `{ "closed": true, "status": 0, "received": N, "messages": […],
"duration_ms": …, "metrics": { "grpc_msgs_received": N, "grpc_req_failed": 0|1 } }`.
For a client-streaming method the drained single message is the call's
response. The stream id is released either way.

```yaml
steps:
  - name: open channel
    use: std/grpc-connect@v1
    with:
      url: grpcs://api.example.com:443
      reflection: true
      metadata: { authorization: "Bearer ${{ vars.token }}" }
    outputs: conn

  - name: open bidi stream
    use: std/grpc-stream-open@v1
    with:
      id: "${{ conn.id }}"
      method: "echo.v1.Echo/Bidi"
    outputs: stream

  - name: send events
    use: std/grpc-stream-send@v1
    with:
      id: "${{ stream.id }}"
      payload: { message: "evt-${seq}" }
      repeat: 5
      interval_ms: 20

  - name: await echoes
    use: std/grpc-stream-recv@v1
    with:
      id: "${{ stream.id }}"
      until_contains: "evt-5"
      timeout: 5000
    outputs: got

  - name: close stream
    use: std/grpc-stream-close@v1
    with: { id: "${{ stream.id }}" }
```

### gRPC limits

Inbound messages are capped by `max_recv_size` (default 16 MiB); an oversized
message fails the call with RESOURCE_EXCEEDED. Binary (`-bin`) metadata keys
are not supported — metadata values are strings. Stream lifetimes span user
steps, so streams deliberately do not feed `grpc_req_duration` (only unary
calls do); `grpc-stream-close` is what turns a stream's final status into
`grpc_req_failed`. Timeouts, `repeat` counts, and drain lengths have no
built-in caps.

## Database: the `std/db-*@v1` family

SQL load tests against **PostgreSQL**, **MySQL/MariaDB**, and **SQLite**.
Two styles, mirroring the WebSocket family: a live connection held across
steps (`db-connect` → `db-query` / transactions → `db-close`), and a
`per-query` mode where every query pays connect + query (see
[Connection modes](#db-connection-modes)).

```yaml
steps:
  - name: open db
    use: std/db-connect@v1
    with:
      driver: postgres
      dsn: "${{ vars.db_dsn }}"      # keep the password out of the file
    outputs: db

  - name: begin tx
    use: std/db-tx-begin@v1
    with: { id: "${{ db.id }}" }

  - name: write
    use: std/db-query@v1
    with:
      id: "${{ db.id }}"
      query: INSERT INTO hits (path, status) VALUES ($1, $2)
      params: ["/api/checkout", 200]

  - name: commit
    use: std/db-tx-commit@v1
    with: { id: "${{ db.id }}" }

  - name: hang up
    use: std/db-close@v1
    with: { id: "${{ db.id }}" }
```

### `std/db-connect@v1`

Opens a connection pool (persistent mode) or stores the parsed connect
config (per-query mode), and returns the Connection ID.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `driver` | string | **required** | `postgres`, `mysql` (covers MariaDB), or `sqlite` |
| `dsn` | string | **required** | Driver-native connection string, e.g. `postgres://user:pass@host:5432/db`, `mysql://user:pass@host:3306/db`, `sqlite://data.db?mode=rwc`, `sqlite::memory:`. May use `${{ … }}` interpolation for secrets |
| `tls` | bool \| string | `true` | `true` verifies certificate + hostname; `false` is plaintext; `"skip-verify"` encrypts without verification. Ignored for sqlite |
| `mode` | string | `persistent` | `persistent` (pool held across steps) or `per-query` (config only — each query connects fresh) |
| `scope` | string | `iteration` | `iteration` (dropped at iteration end) or `vu` (kept until the VU exits; an identical later `db-connect` in the same VU reuses the parked connection — one warm connection per VU) |
| `prepared` | bool | `false` | Cache named statements on the parked connection — repeat queries skip the Parse round trip (PostgreSQL: one RTT instead of two). **Incompatible with transaction-mode poolers** (PgBouncer/Supavisor); no effect in per-query mode |
| `pool_size` | integer | `1` | Persistent-mode pool size (max 1024) |
| `timeout_ms` | integer | `30000` | Connect timeout |

**Output**: `{ "id": "db-1", "driver": "postgres", "mode": "persistent", "prepared": false, "scope": "iteration", "connected": true, "duration_ms": …, "metrics": … }`.
A reused vu-scoped connect also carries `"reused": true`.
In per-query mode `connected` is `false` — nothing is opened yet. The DSN
and its password are never logged; log lines use a sanitized
`host:port/database` label.

### `std/db-query@v1`

Runs one parameterized statement. INSERT/UPDATE/DELETE/DDL are allowed by
default.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Connection ID from `std/db-connect@v1` (`id: "${{ db.id }}"`) |
| `query` | string | **required** | SQL with driver-native placeholders (`$1`, `$2`, … for postgres; `?` for mysql/sqlite). **Never interpolated** — a `${{` in the SQL reaches the database verbatim. 64 KiB hard limit (`max_query_bytes`) |
| `params` | array | `[]` | Positional bind values; each entry *is* interpolated. Strings → text, numbers → i64/f64, booleans → bool, null → typed NULL (text-typed on postgres — cast in SQL, e.g. `$1::int`). Arrays/objects cannot be bound |
| `max_rows` | integer | `10000` | Hard cap on rows read into memory; extra rows only set `truncated: true` |
| `store_rows` | bool | `true` | `false` counts rows (`rows`) without materializing them: `data` is empty and no per-row JSON decode runs — for scenarios that never read `data`. `truncated` still reflects `max_rows` |
| `timeout_ms` | integer | `30000` | Query timeout (per-query mode: connect + query) |

**Output**: `{ "rows": <u64>, "rows_affected": <u64>, "truncated": <bool>, "data": [ … ], "duration_ms": …, "metrics": … }`.
Row cells decode as booleans/integers/floats/text/JSON/base64 (binary);
unmapped types (NUMERIC, temporal, UUID, arrays) surface as `null` — the
row still counts. With a transaction open on the connection the query runs
inside it. A failed query fails the step but leaves the connection — and
any open transaction — parked.

### `std/db-tx-begin@v1`, `std/db-tx-commit@v1`, `std/db-tx-rollback@v1`

Transaction context on a persistent connection (`id` parameter;
`timeout_ms` applies). Each step is timed as one unit (`duration_ms` +
`db_query_duration`). One open transaction per connection — begin while one
is open, or commit/rollback with none, fails the step. Transactions are
rejected on per-query ids.

### `std/db-close@v1`

Closes the connection and releases its id (`id` parameter). An open
transaction rolls back as it drops. Connections left open are closed
implicitly at iteration end — or, with `scope: vu`, when the VU exits.

### `std/db-tpcab-init@v1` and `std/db-tpcab@v1`

A spec-shaped **TPC-B** workload and the database transaction core of **TPC-A**
(the terminal/network emulation and audited TPC reporting are out of scope).
`db-tpcab-init` creates the `tpc_branch`, `tpc_teller`, `tpc_account`, and
`tpc_history` tables and loads deterministic initial data. Run it once in
`before:`, not in every VU iteration. `db-tpcab` then updates the three balances,
inserts a history row, and returns the account balance in one atomic transaction.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `id` | string | **required** | Persistent connection ID; per-query connections and an already-open transaction are rejected |
| `branches` | integer | `1` | Scale factor and number of home branches |
| `accounts_per_branch` | integer | `100000` | Accounts per branch; use the same value at init and run time |
| `tellers_per_branch` | integer | `10` | Tellers per branch; use the same value at init and run time |
| `drop_existing` | bool | `false` | Init only: drop existing TPC tables before creating them; destructive |
| `timeout_ms` | integer | `300000` init / `30000` transaction | Timeout for the whole operation (all retries included) |
| `max_retries` | integer | `3` | Transaction only: retries after a lock-contention failure — SQLite `BUSY`/`LOCKED`, Postgres `40001`/`40P01`, MySQL `1213` (`pgbench --max-tries`); `0` fails fast |

Each VU selects its home branch for 85% of transactions and a random branch for
the rest. A run-level `seed:` makes ID selection reproducible. IDs are contiguous:
account and teller IDs include their owning branch offset.

```yaml
# config.before: one shared file-backed database for all VUs
before:
  - use: std/db-connect@v1
    with: { driver: sqlite, dsn: "sqlite://tpcab.db?mode=rwc" }
    outputs: setup_db
  - use: std/db-tpcab-init@v1
    with:
      id: "${{ setup_db.id }}"
      branches: 1
      accounts_per_branch: 1000
      tellers_per_branch: 10
      drop_existing: true

# test.steps: each VU has its own warm connection
steps:
  - use: std/db-connect@v1
    with: { driver: sqlite, dsn: "sqlite://tpcab.db?mode=rwc", scope: vu }
    outputs: db
  - use: std/db-tpcab@v1
    with:
      id: "${{ db.id }}"
      branches: 1
      accounts_per_branch: 1000
      tellers_per_branch: 10
```

Successful transactions emit `db_tpcab_transactions: 1`,
`db_tpcab_duration`, and the usual `db_query_duration`, `db_rows`, and
`db_errors`. The transaction counter's rate is TPS. Failures additionally emit
`db_tpcab_errors` and the classified `db_errors_*` counters. Every transaction
reports `db_tpcab_retries`: how many lock-contention retries it took (counted
whether it finally committed or failed). SQLite allows one writer per file and
its busy handler is not fair, so under sustained concurrent writes a
transaction can wait out the whole `busy_timeout` (5s) even with a few VUs —
the retry turns that into latency instead of an error. Initialization has
its own `db_tpcab_init_duration` histogram. See
`examples/db-tpcab-sqlite.test.yaml` and `examples/db-tpcab-sqlite.config.yaml`.

### DB connection modes

**persistent** (default): `db-connect` opens a pool (`pool_size`, default
1 — steps within a VU run strictly sequentially) held across the VU's
steps; `db_query_duration` measures the query alone.

**per-query**: the connect step only validates and stores the config; every
`db-query` opens a fresh connection, queries, and closes, so
`db_query_duration` measures connect + query as one unit — the shape of
serverless drivers and connect-time benchmarking. Transactions are
unavailable. `sqlite::memory:` is pointless here (each fresh connection is
an empty database) — use a file DSN; conversely an in-memory pool must
stay at `pool_size: 1`.

**Scope** (`scope` on `db-connect`): by default a parked connection is
dropped at iteration end. With `scope: vu` it survives until the VU exits,
and an identical `db-connect` later in the same VU reuses it (same
Connection ID returned, `"reused": true` in the output) instead of opening
a new one — one warm connection per VU across iterations, the shape
k6/locust use. `db-close` releases the id early; the next connect then
opens fresh. Ids never leak across VUs.

### Connection poolers (PgBouncer, Supabase)

Queries are executed with **unnamed statements**, so transaction-mode
poolers (PgBouncer, Supabase's Supavisor on port 6543) are supported — a
cached named statement would collide on the shared backend
(`prepared statement "sqlx_s_1" already exists`). If such a pooler splits a
query's protocol exchange across backends under concurrency, the step
transparently retries inside a transaction (which pins the backend) and the
connection keeps wrapping from then on; direct connections never pay for
this. For Supabase: use the pooler DSN (port 6543, IPv4) with
`tls: "skip-verify"` (their CA chain is not in webpki-roots) or install
their CA. With `prepared: true` on `db-connect` queries run as cached named
statements instead — faster on direct connections (no per-query Parse), but
**incompatible with transaction-mode poolers**: the cached statement
collides on the shared backend, which is exactly why the default is
`false`.

### DB metrics

| Name | Type | Emitted by | Meaning |
|---|---|---|---|
| `db_connect_duration` | histogram | `std/db-connect@v1` (success) | Connect + pool setup latency |
| `db_query_duration` | histogram | `std/db-query@v1`, tx steps | Query latency; includes the fresh connect in per-query mode |
| `db_rows` | counter | `std/db-query@v1` | Rows returned, or rows affected when the statement returned none |
| `db_errors` | counter | all DB steps (failure) | Failed DB steps, total |
| `db_errors_{connection,constraint,deadlock,timeout,other}` | counter | all DB steps (failure) | Same, split by class (SQLSTATE / errno / SQLite result code; also in the step output's `error_kind`) |
| `db_tpcab_transactions` | counter | `std/db-tpcab@v1` | Committed bank-debit transactions; its rate is TPS |
| `db_tpcab_duration` / `db_tpcab_init_duration` | histogram | TPC-A/B steps | Whole transaction / one-time initialization latency |
| `db_tpcab_errors` | counter | `std/db-tpcab@v1` | Failed bank-debit transactions |
| `db_tpcab_retries` | counter | `std/db-tpcab@v1` | Lock-contention retries (`max_retries`) |

Metric labels carry the step name only — never raw SQL.

## `std/file-read@v1`

Read a file into the process-wide cache and expose its content to later
steps. The first access pays the disk read; every following iteration —
across all VUs — is served from RAM. The cache revalidates against the
file's `(mtime, size)` on each access, so a file edited between runs of a
long-lived agent is picked up automatically.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `path` | string | **required** | File to read |
| `encoding` | string | `text` | `text` (file must be valid UTF-8) or `base64` (binary content) |
| `query` | string | — | jq-style path (see [`std/read-json@v1`](#stdread-jsonv1)); the content is parsed as JSON and the subvalue at the path becomes the whole step output |

**Output** (available via `outputs` / `__last__`):

```json
{ "content": "...", "size": 1024, "path": "./fixtures/payload.json" }
```

With `query` set, the output is the extracted JSON subvalue directly (e.g.
`${{ payload }}` *is* the value at the path).

```yaml
steps:
  - name: load payload
    use: std/file-read@v1
    with: { path: ./fixtures/payload.json }
    outputs: payload

  - name: send it
    use: std/http@v1
    with:
      method: POST
      url: "https://api.example.com/items"
      headers: { content-type: application/json }
      body: "${{ payload.content }}"
    check:
      status: 201
```

Notes:

- A non-UTF-8 file with `encoding: text` fails the step — use
  `encoding: base64` for binary content.
- With `query`, content that is not valid JSON fails the step; a missing path
  fails it too and names the failing segment — unless the segment carries a
  `?` suffix, which resolves a miss to `null`.
- Emits no per-iteration log lines: cache hits are the hot path.
- Referencing `${{ payload.content }}` copies the content into the request —
  the cache saves disk reads, not the per-request copy. Keep fixtures small
  under high RPS.
- For file *uploads*, prefer `std/http@v1`'s [`multipart`](#multipart-uploads)
  parameter, which sends proper `multipart/form-data`.

## `std/file-write@v1`

Write content to a file — typically to persist a previous step's response.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `path` | string | **required** | File to write (parent directory must exist) |
| `content` | string | **required** | Data to write; `${{ ... }}` placeholders make `${{ resp.body }}` the typical payload |
| `encoding` | string | `text` | `text` writes the string as-is; `base64` decodes it first (the inverse of `file-read`'s base64) |
| `append` | boolean | `false` | Append instead of overwrite |
| `query` | string | — | jq-style path (see [`std/read-json@v1`](#stdread-jsonv1)): read-modify-write — load the JSON file, set `content` at the path, write the document back |

**Output**: `{ "path": <string>, "size": <bytes written> }`

```yaml
steps:
  - name: fetch report
    use: std/http@v1
    with: { url: "https://api.example.com/report" }
    outputs: resp

  - name: save it
    use: std/file-write@v1
    with:
      path: ./out/report.json
      content: "${{ resp.body }}"
```

Notes:

- Writing a path that `std/file-read@v1` has cached invalidates that cache
  entry automatically — the read cache revalidates by `(mtime, size)`.
- With `append: true` each call is a single `O_APPEND` write, so concurrent
  VUs do not interleave mid-content; ordering between VUs is unspecified.
- With `query`, `content` that parses as JSON is stored as JSON (anything
  else as a string); intermediate objects/arrays are created like jq, an
  array index must be within bounds or exactly the array length (append), a
  missing file starts from an empty document, and non-JSON existing content
  fails the step. `query` does not combine with `append` or
  `encoding: base64`.
- Emits no per-iteration log lines.

## `std/read-json@v1`

Read and parse a JSON file — the structured sibling of `std/file-read@v1`.
The **parsed document** is cached process-wide and revalidated against the
file's `(mtime, size)` on every access, so iterations past the first skip
both the disk read and the parse. Fail-closed like the other file actions:
the run must opt in with `allow_file_actions: true`.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `file` | string | **required** | JSON file to read |
| `query` | string | — | jq-style path selecting a subvalue (see below) |

**Output**: the parsed JSON document, or the subvalue at `query`.

The `query` grammar is a jq *path* subset (no pipes/filters/functions): an
optional leading `.`, then segments of `.key`, `["key"]`, or `[0]`; a dot
segment that is all digits also indexes an array, so `posts.0.id` ≡
`.posts[0].id`. A `?` suffix on a segment makes it tolerant — a miss resolves
to `null` instead of failing the step. The same grammar drives the `query`
parameter of `std/file-read@v1` / `std/file-write@v1` and the paths inside
`${{ ... }}` interpolation.

```yaml
steps:
  - name: users fixture
    use: std/read-json@v1
    with: { file: ./fixtures/users.json, query: ".users[0]" }
    outputs: user

  - name: log in
    use: std/http@v1
    with:
      method: POST
      url: "https://api.example.com/login"
      body: '{"token": "${{ user.token }}"}'
```

Notes:

- Invalid JSON fails the step with a clear message; so does a missing
  `query` path (the error names the failing segment) unless the segment
  carries `?`.
- Emits no per-iteration log lines: cache hits are the hot path.

## `std/child_process@v1`

Spawn a local OS process and keep it alive across the run — a mock server, a
fixture database, a sidecar the system under test needs. Typical home is the
config's `before:` block (start) paired with `after:` (stop); usable in test
steps too. **Fail-closed**: the run must opt in with
`allow_process_actions: true` in the config.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `command` | string | **required** | Executable to spawn |
| `args` | array of strings | `[]` | Command arguments |
| `env` | object | — | Extra environment variables (`{ "NAME": "value" }`, string values only) |
| `cwd` | string | — | Working directory of the child |
| `port` | integer | — | Port the process answers on (echoed to outputs); `0` auto-assigns a free port and exports it to the child as the `PORT` env var |
| `restart` | string | `never` | Restart policy: `never`, `on-failure` (non-zero exit or signal), `always` |
| `max_restarts` | integer | `3` | Restart budget for the policy |
| `backoff_ms` | integer | `1000` | Delay before each restart |
| `buffer_kb` | integer | `64` | Captured stdout/stderr tail size per stream (KiB) |
| `waitUntil` | object \| string | — | Readiness gate — see below |

**Output** (available via `outputs` / `__last__`):

```json
{ "pid": 12345, "ppid": 12300, "pgid": 12345, "port": 8080,
  "stdout": "<tail>", "stderr": "<tail>", "restart_count": 0 }
```

`ppid` is the perfscale process itself; `pgid` is the child's process group —
every child leads its own group, so a tree kill can never hit perfscale.
`port` is present only when the step declared one. `pid`/`pgid`/
`restart_count` are a **snapshot**: they move on restarts, so stop processes
by registry name ([`std/kill_process@v1`](#stdkill_processv1)), not by a
captured pid.

The child keeps running after the step returns. Its output streams into the
run log with a `{step}: ` prefix (same shape as the k6 runner) and accumulates
in the bounded tail buffers behind `stdout`/`stderr`. A supervisor applies the
restart policy for the rest of the run and logs each restart. Whatever is
still alive when the run ends — normal finish, failed `before:`, or Ctrl-C —
is **stopped automatically** (SIGTERM, escalated to SIGKILL after a grace
period, whole process group), so a forgotten `kill_process` never leaks a
server.

### waitUntil — readiness gate

Blocks the step until the process is ready; every listed matcher must hold.
Object form:

| Field | Type | Description |
|---|---|---|
| `stdout_contains` | string | Substring in captured stdout |
| `stderr_contains` | string | Substring in captured stderr |
| `stdout_matches` | string (regex) | Regex matched against captured stdout |
| `stderr_matches` | string (regex) | Regex matched against captured stderr |
| `port_open` | integer | A TCP connect to `127.0.0.1:<port>` succeeds; `0` probes the step's own `port` |
| `timeout` | string | Duration like `30s`/`1m` (default `30s`) |
| `on_timeout` | string | `fail` (default) fails the step; `continue` logs the miss and goes on |

A process that exits before becoming ready fails the step with its exit code
and an stderr tail. The string form covers the common one-matcher case:
`waitUntil: 'contains(stdout, "Serving HTTP")'`, `'matches(stderr, "re")'`,
`'port_open(8080)'`.

```yaml
allow_process_actions: true

before:
  - name: web
    uses: std/child_process@v1
    with:
      command: python3
      args: ["-m", "http.server", "8080"]
      waitUntil:
        port_open: 8080
        timeout: 10s
      restart: on-failure
    outputs: web          # → ${{ config.web.pid }}, ${{ config.web.port }}
```

## `std/kill_process@v1`

Stop a process started with `std/child_process@v1` — the `after:` counterpart.
Same `allow_process_actions` gate.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `name` | string | one of name/pid | Registry name of a managed process (its step name or `outputs` name). Preferred: the lookup always targets the *current* pid, even across restarts |
| `pid` | integer | one of name/pid | Raw OS pid — best-effort fallback for processes outside the registry (unix only) |
| `signal` | string | `TERM` | `TERM`, `KILL`, `INT`, `HUP`, `QUIT`, `USR1`, `USR2` (a `SIG` prefix is accepted) |
| `grace_ms` | integer | `5000` | Wait this long for the process to die before escalating to SIGKILL |
| `tree` | boolean | `true` | Signal the whole process group, not just the leader |

**Output**: `{ "pid": 12345, "signal": "TERM", "exit_code": null, "waited_ms": 12 }`

`exit_code` is `null` when the process died to a signal, and always `null`
for raw pids (a non-child's exit status cannot be collected). Killing an
already-stopped process is a no-op, not an error; the run's end-of-run
auto-kill covers anything not stopped explicitly.

```yaml
after:
  - name: stop web
    uses: std/kill_process@v1
    with: { name: web, signal: TERM }
```

On non-unix platforms there are no POSIX signals or process groups:
`std/kill_process@v1` by `name` terminates the direct child only (`tree` has
no effect), and `pid:` is unsupported.

## `std/thresholds@v1`

Run-level SLO gates over the metrics a run collected — k6-style threshold
expressions evaluated **once**, after every VU has stopped. Its home is the
config's `after:` block:

```yaml
after:
  - name: slo gate
    use: std/thresholds@v1
    with:
      db_query_duration: ["p95<500", "max<2000"]
      db_query_failed: ["rate<0.05"]
      db_errors: ["count==0"]
      http_req_duration: ["avg<300"]
    severity: fail            # fail (default) | warn | info
    message: "checkout SLO"   # optional, interpolated
```

| Parameter | Type | Default | Description |
|---|---|---|---|
| `with.<metric>` | string or array of strings | **required (≥1)** | Threshold expressions for a run metric |
| `severity` | string | `fail` | Step-level field: what a violated gate becomes — `fail` (the run exits non-zero), `warn`, or `info` (both exit zero) |
| `message` | string | — | Step-level field: custom label appended to the violation summary; interpolated |

**Expressions** are `<agg><op><number>`: agg ∈ `avg`, `min`, `max`, `p50`,
`p90`, `p95`, `p99`, `count`, `rate`; op ∈ `<`, `<=`, `>`, `>=`, `==`, `!=`;
the number is a plain float (int or decimal, no units). Whitespace around the
parts is tolerated (`p95 < 500` parses), and k6's `p(95)` spelling is the
same aggregate as `p95`.

**Which aggregates apply** depends on the metric kind:

- *Sample metrics* (`db_query_duration`, `http_req_duration`, `ws_msg_rtt`, …):
  `avg`/`min`/`max`/`p50`/`p90`/`p95`/`p99` are computed over **all** samples
  emitted during the run, from the same HDR histograms the end-of-run summary
  prints — gate numbers match the summary. `count` is the number of samples.
- *Counter metrics* (`db_errors`, `db_rows`, …): only `count`, the counter's
  final value.
- *Failure metrics* (`http_req_failed`, `db_query_failed`, …): `rate` is
  failed/total invocations in `0.0..=1.0`; `count` is the invocation count.
  The runner derives these automatically — every step invocation records a
  0/1 sample under `<family>_failed` for each duration metric it emitted
  (`db_query_duration` → `db_query_failed`). See
  [metrics.md](metrics.md#failure-rate-metrics).

**Errors are hard.** An unknown metric name fails the gate — and the run —
with an error listing the metrics that *are* present; so does an empty
`with:`, an unparseable expression, or an aggregate that doesn't apply to the
metric kind. A broken gate never silently passes CI.

**Output** (available via `outputs` / `__last__`):

```json
{ "status": "fail",
  "message": "db_query_duration p95=612ms ≥ 500ms; checkout SLO",
  "violations": [{ "metric": "db_query_duration", "expr": "p95<500", "actual": 612.0 }] }
```

`status` is `pass` when every expression holds, else the `severity` value.
`message` is the violation summary joined with `; ` plus the custom message,
truncated at 200 chars with `…`. The run summary JSON
(`perfscale run --summary-export`) gains a `thresholds` field with the same
shape (several gates combine: worst status wins).

## `std/check@v1`

Assert properties of a previous step's output. Usually written as a step's
inline `check:` block, which runs this action against that step's output;
standalone usage picks its target with `on`.

| Parameter | Type | Description |
|---|---|---|
| `on` | string | What to check (defaults to the last step's output). Dots descend into the value: `on: got.messages.0` addresses one message by position |
| `status` | integer | HTTP status must equal this value |
| `duration_ms_lt` | integer | `duration_ms` must be strictly less |
| `body_contains` | string | Response body must contain this substring |
| `message_contains` | string | Some message in the `messages` list contains this substring |
| `message_matches` | object | Some message JSON-subset-matches this object |
| `messages_count_gte` | integer | The `messages` list has at least N entries |

The `message_*` asserts work over the `messages` list that message-exchanging
actions expose (`std/ws@v1`, `std/ws-recv@v1`, `pro/fix@v1`) and use the
**any** quantifier — at least one message must match, because streams carry
noise (heartbeats, unrelated events). WS text frames (strings) are parsed as
JSON for `message_matches`; FIX frames (tag→value objects) match directly, so
`message_matches: { "35": "8", "150": "F" }` asserts a filled
ExecutionReport. For deterministic exchanges, address one message by index
via `on` (`on: got.messages.0`) — brittle on unordered streams.

Each assertion logs `PASS`/`FAIL`; failures go to stderr but do not stop the
run. Output: `{ "passed": true|false }`.

## `std/random@v1`

Generate one numeric value. The output is the number itself, ready for
`${{ name }}` interpolation in later steps.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `type` | string | **required** | `integer` (inclusive `[min, max]`) or `float` (`[min, max)`) |
| `min` | number | **required** | Lower bound; must not exceed `max` |
| `max` | number | **required** | Upper bound; must not be below `min` |

Equal bounds return that constant. A run `seed:` makes the sequence
reproducible; each VU gets its own deterministic sequence.

```yaml
steps:
  - use: std/random@v1
    with: { type: float, min: 0, max: 1 }
    outputs: like_roll
  - use: std/http@v1
    when: "${{ like_roll }} < 0.15"
    with: { method: POST, url: "https://api.example.com/posts/1/like" }
  - use: std/random@v1
    with: { type: float, min: 3, max: 7 }
    outputs: think_time
  - use: std/sleep@v1
    with: { seconds: "${{ think_time }}" }
```

## `std/sleep@v1`

Pause the current VU.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `ms` | integer or string | `1000` | Milliseconds to sleep |
| `seconds` | number or string | — | Alternative to `ms` (fractions allowed) |

A string value expands `${…}` tokens first, so `ms: "${rand(3000,7000)}"` is
a random think time. Interpolated `${{ … }}` values are resolved before the
action, so `seconds: "${{ think_time }}"` can use a `std/random@v1` output.
A string that is not a number after expansion fails the step (it used to fall
back to 1000ms silently).

## `std/pick@v1`

Pick one element of a JSON array, select an object value by key, or rename
object fields — for example, choose a per-VU test user from a fixture file.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `from` | array, object, or string | one of from/file | The array/object, or a string holding one (`"${{ feed.body.posts }}"`) |
| `file` | string (path) | one of from/file | A JSON array/object file, parsed once per process and cached by (mtime, size) like `std/file-read@v1`. Requires `allow_file_actions`, honours `fs_root` |
| `index` | integer or string | random | Element index, wrapping modulo the length. Omitted → uniformly random. Array sources only |
| `index_offset` | integer or string | `0` | Signed offset applied to `index` before wrapping; negative values wrap too. Array sources only |
| `key` | string or number | — | For an object source: select the value at this key (a number is canonicalised to its string form). A missing key fails the step |
| `remap` | object | — | Rename top-level fields of the result: `source-field: destination-field`. Unmapped fields are kept; renamed sources are removed. A missing source, a non-string/empty or duplicate destination, or a destination colliding with an unrenamed field fails the step |

**Output**: the picked element itself, remapped when `remap` is given.

With an object source, `key` selects a value — or omit `key` and pass `remap`
to rename the fields of the object itself:

```yaml
steps:
  - use: std/pick@v1
    with:
      from: { dev: "https://dev.example.com", stage: "https://stage.example.com" }
      key: "${{ inputs.env }}"
    outputs: base_url
  - use: std/pick@v1
    with: { from: "${{ user_row }}", remap: { id: user_id, name: username } }
    outputs: user
```

`remap` builds the result from the original object, so swapping two names
(`remap: { a: b, b: a }`) works without ordering surprises, and
`source: source` is a no-op.

`index: "${{ __vu__ }}"` with `index_offset: -1` maps 1-based VU ids to
zero-based array entries, exactly `(VU-1) % length`. To choose a random array
element through an explicit `std/random@v1` step, use an integer `index` from
that step instead of leaving it to `pick`.

```yaml
steps:
  - use: std/pick@v1
    with: { file: fixtures/users.json, index: "${{ __vu__ }}", index_offset: -1 }
    outputs: user
  - use: std/http@v1
    with: { url: "https://api.example.com/feed" }
    outputs: feed
  - use: std/random@v1
    with: { type: integer, min: 0, max: 19 }
    outputs: post_index
  - use: std/pick@v1
    with: { from: "${{ feed.body.posts }}", index: "${{ post_index }}" }
    outputs: post
  - use: std/http@v1
    with:
      method: POST
      url: "https://api.example.com/posts/${{ post.id }}/like"
      headers: { Authorization: "Bearer ${{ user.token }}" }
```

## `std/log@v1`

Emit a line to stdout — mostly useful with interpolation:

| Parameter | Type | Description |
|---|---|---|
| `message` | string | Text to emit; `${{ var.field }}` references are resolved first |

## Interpolation rules

All string leaves in `with`/`check` are interpolated before the action runs:

- `${{ name }}` — the stored value, stringified
- `${{ name.field }}` — one field of a stored JSON object
- unknown names resolve to `""`; an unterminated `${{` is left as-is

## Adding a new action (contributors)

1. Implement it in `crates/perfscale-core/src/step/actions.rs` and add a
   dispatch arm in `execute_action`.
2. Return an `ActionOutput`: stored `value`, log lines, `success`, and an
   `http_sample` if the action performs HTTP work that should count toward
   metrics.
3. Add unit tests next to the existing ones (wiremock is available for HTTP).
4. Document it here and, if it introduces new step fields, regenerate the
   schemas (`cargo run -p perfscale-core --example gen_schema`).

## Custom actions from downstream crates

Actions that shouldn't live in this OSS crate — higher-tier or proprietary
protocols such as the FIX action `pro/fix@v1` — plug in without a fork.
Implement the `perfscale_core::step::actions::ActionHandler` trait in your own
crate and call `register_action(Arc::new(MyHandler))` once at process start
(e.g. in the agent's `main`). Registered handlers are consulted only for action
IDs no built-in `std/*` action matches, so built-ins pay no lookup cost. Params
reach the handler with `${{ }}` interpolation already applied.
