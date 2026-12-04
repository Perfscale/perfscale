# WebAssembly builds

perfscale's native step engine also ships as WebAssembly, for hosts that
can't run the native binary — WebContainers (advent-of-load), plain Node,
browsers. It is the same engine (`perfscale-core`), not a port: the same
`test.yaml` / `config.yaml`, checks, thresholds, `stages:` / `arrival:`
schedules, shared variables, `before:` / `after:` and end-of-run summary as
`perfscale run -f test.yaml -c config.yaml`.

There are **two targets**. They share one engine and differ in what their
host can give it:

| | `perfscale-wasm-nodejs` | `perfscale-wasm-web` |
|---|---|---|
| Runs in | Node ≥22, WebContainers | browsers, bundlers (ES module) |
| Entry point | `perfscale-wasm` CLI (`cli.cjs`) or `require()` | `import init, { run } from "./perfscale_wasm.js"` |
| Host bridge | `host.cjs` installed by the CLI (fs, insecure HTTP, `ws` sockets) | none built in — the page may install its own |
| Files (`std/file-*`, `std/read-json`, `runFiles`, local `import:`) | ✅ `node:fs` | ❌ unless the page provides a bridge |
| `insecure: true` (HTTP) | ✅ | ❌ the browser always verifies certificates |
| `std/ws*` | ✅ | ✅ — subject to the browser's WebSocket limits |
| `std/ws-ping`, ws handshake `headers`, `skipTLSVerify` | ✅ with the `ws` npm package (optional dependency) | ❌ the browser WebSocket API does not expose them |
| Cross-origin targets | no restriction | CORS: the target must allow the page's origin |

Both targets download from each GitHub release as
`perfscale-wasm-nodejs.tar.gz` / `perfscale-wasm-web.tar.gz`.

## Install from npm

```sh
npm install @perfscale/wasm-nodejs   # or @perfscale/wasm-web
npx perfscale-wasm run -f test.yaml -c config.yaml
```

The same packages are also mirrored to the GitHub Packages npm registry as
`@perfscale/perfscale-wasm-nodejs` / `@perfscale/perfscale-wasm-web`:

```sh
# GitHub Packages needs a token with `read:packages`, even for public packages.
echo "@perfscale:registry=https://npm.pkg.github.com" >> .npmrc
echo "//npm.pkg.github.com/:_authToken=${GITHUB_TOKEN}" >> .npmrc
npm install @perfscale/perfscale-wasm-nodejs   # or @perfscale/perfscale-wasm-web
npx perfscale-wasm run -f test.yaml -c config.yaml
```

## Build

```sh
./scripts/build-wasm.sh nodejs   # → target/perfscale-wasm-nodejs/ (+ .tar.gz)
./scripts/build-wasm.sh web      # → target/perfscale-wasm-web/   (+ .tar.gz)

# or the Docker route, next to the linux binaries:
docker buildx build -f docker/release.Dockerfile --target wasm \
  --platform linux/amd64 --output type=local,dest=./dist .
```

Needs `wasm-pack` and the `wasm32-unknown-unknown` Rust target. Other
wasm-pack targets (`bundler`, `deno`, `no-modules`) build the same way and
behave like `web`.

## nodejs target

```sh
cd perfscale-wasm-nodejs
npm install                       # pulls the optional `ws` package
node cli.cjs run -f test.yaml -c config.yaml [--quiet] [-i name=value]... [--allow-remote-import]
```

Same flags and output routing as `perfscale run` (summary on stdout,
everything else on stderr); the exit code is the run's (0 ok, 1 = failed
`severity: fail` thresholds gate or invalid load profile).

From JS:

```js
require("./perfscale-wasm-nodejs/host.cjs").install(); // before the engine loads
const wasm = require("./perfscale-wasm-nodejs/perfscale_wasm.js");

const code = await wasm.runFiles("test.yaml", "config.yaml", {
  quiet: true,
  inputs: { env: "staging" },
  onLine: (source, text) => console.log(source, text), // stdout | stderr | system
});
```

`host.cjs` installs `globalThis.__perfscaleHost`:

- **files** — `readFile`, `writeFile`, `appendFile`, `removeFile`, `stat` on
  `node:fs`;
- **insecure HTTP** — requests of `insecure: true` steps go through
  `node:http(s)` with `rejectUnauthorized: false` (`fetch` has no
  per-request switch). The engine marks them with an internal header that
  the bridge strips — it never reaches the target;
- **WebSockets** — when the `ws` package is installed, sockets come from it:
  `std/ws-ping`, handshake `headers` and `skipTLSVerify` work. Without it the
  engine uses Node's global `WebSocket`, and those three fail the step with
  an error naming the missing package.

## web target

```js
import init, { run, validate } from "./perfscale-wasm-web/perfscale_wasm.js";

await init();
const code = await run(testYaml, configYaml, {
  onLine: (source, text) => console.log(source, text),
});
```

The page passes YAML strings (`run`) — `runFiles` and relative `import:`s
need a filesystem. Remote `import:`s work with `allowRemoteImport: true`
when CORS allows them.

Limits that come from the browser, not perfscale:

- **CORS** — every target (`std/http`, `std/graphql`, `std/llm`, remote
  imports) must answer the page's origin; custom headers trigger a preflight.
  Some headers (`Host`, `Cookie`, `Origin`, …) cannot be set at all.
- **TLS** — certificates are always verified; `insecure: true` changes
  nothing.
- **WebSockets** — no ping/pong (`std/ws-ping` fails), no handshake
  `headers` (the step fails), no `skipTLSVerify` (the step fails).
- **Files** — none, unless the page installs its own
  `globalThis.__perfscaleHost` (`readFile(path) → Uint8Array`,
  `writeFile(path, bytes)`, `appendFile(path, bytes)`, `removeFile(path)`,
  `stat(path) → {size, mtimeMs}`; synchronous, throw errors with a Node-style
  `code` such as `ENOENT`) — e.g. on top of an in-memory map or OPFS.
- **Throughput** — the engine shares the page's single thread with
  everything else on it.

## Not available in either target

These steps fail with "`<action>` is not available in the wasm build: `<reason>`":
`std/tcp`, `std/udp` (raw sockets), `std/grpc*` (HTTP/2 over raw TCP),
`std/db-*` (SQL drivers), `std/pubsub` (NATS client), `std/child_process`,
`std/kill_process` (subprocesses). Also native-only: git `import:`s, the
built-in GPU collectors (`gpu.source`), and the k6 / locust / JMeter runners.

Both targets run every VU on the host's single-threaded event loop, so a
wasm run delivers less load than the native binary on the same machine —
the `perfscale (wasm)` rows of the [benchmarks](benchmarks.md) price the
difference.
