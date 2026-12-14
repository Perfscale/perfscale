# Library SDKs

SDKs for authoring **perfscale libraries** — WASM components that provide
value-generating functions to `${alias.fn(...)}` tokens in test payloads
(RFC 005). If you want to *use* libraries in a test, start with the
[libraries guide](core/libraries.md); this page is for writing your own.

One ABI contract (`perfscale:library`, WASI Preview 2 component model), with
high-level SDKs and direct WIT bindings for three languages:

| Language | Package | Status |
|---|---|---|
| **Rust** | [`perfscale-library-sdk`](../crates/perfscale-library-sdk) (this repo) | Stable, versioned with the engine |
| **TypeScript / JavaScript** | [`@perfscale/library-sdk`](https://www.npmjs.com/package/@perfscale/library-sdk) ([sdk-libraries](https://github.com/Perfscale/sdk-libraries)) | Stable (v0.3.x) |
| **Go** | [`github.com/Perfscale/sdk-libraries/go`](https://github.com/Perfscale/sdk-libraries/tree/main/go) | WIT/TinyGo example; full high-level SDK still in progress |

## What the high-level SDKs give you

The SDK hides all WIT plumbing. You declare a library name and its
functions; the SDK provides:

- **`Ctx`** — the per-call context: `message_seq`, `iteration_seq`,
  `vu_id`, `seed`, `time_ms`, plus the run's frozen `settings_json` on ABI
  0.2+ (including library config `extensions` on 0.3).
- **`memo(key, fn)`** — keyed reuse of a generated value within one
  message: `${fix.id(new)}` appearing twice in one message yields one id.
- **A seeded PRNG bit-identical across all SDKs and the engine's built-in
  generator** (xorshift64, same draw order) — a `seed:` run reproduces
  regardless of the language the library is written in. `wasi:random` is
  never provided to guests; draw all randomness from the SDK's PRNG.
- **Argument helpers** with author-friendly errors, and a **runtime-free
  test harness** — unit-test your library on the host, no wasm runtime
  needed.

## Rust

The Rust SDK lives in this repository at
[`crates/perfscale-library-sdk`](../crates/perfscale-library-sdk) and
publishes to crates.io. Rust ≥ 1.82 emits WASI Preview 2 components
natively — no cargo-component needed:

```rust
#[perfscale::library(name = "fixer-ids", version = "1.0.0")]
impl Library for FixerIds {
    fn functions(&self) -> Vec<FunctionInfo> { /* … */ }
    fn init(&mut self, config: &Value, ctx: InitContext) -> Result<(), Error> { /* … */ }
    fn call(&mut self, ctx: &Ctx, f: &str, args: &Value) -> Result<String, Error> {
        ctx.memo("new", || self.next_clordid())
    }
}
```

```console
$ rustup target add wasm32-wasip2
$ cargo build --release --target wasm32-wasip2   # → target/wasm32-wasip2/release/<name>.wasm
```

The [library-random](https://github.com/Perfscale/library-random) repo —
the WASM port of the engine's `@std/random` built-in — doubles as the
reference implementation and author template.

## TypeScript / JavaScript

```console
$ npm install @perfscale/library-sdk     # requires Node.js ≥ 24
```

```ts
import { args, defineLibrary } from "@perfscale/library-sdk";

export default defineLibrary({
  name: "mylib",
  functions: {
    token: {
      description: "Deterministic per-instance token; memo key reuses it within one message",
      call(argv, ctx) {
        const mint = () => `tok-${ctx.rng().nextU64().toString(16)}`;
        const key = args.optionalString(argv, 0);
        return key === undefined ? mint() : ctx.memo(key, mint);
      },
    },
  },
});
```

Build to a component with the bundled CLI (ComponentizeJS embeds a JS
engine — that is how TS becomes WASM):

```console
$ npx perfscale-library-build mylib.ts -o mylib.wasm
```

Unit-test without any WASM runtime:

```ts
import assert from "node:assert/strict";
import { Ctx, testCall } from "@perfscale/library-sdk";
import lib from "./mylib.ts";

const ctx = new Ctx(42);
assert.equal(testCall(lib, ctx, "token", []), testCall(lib, ctx, "token", []));
```

Note: jco components always import `wasi:filesystem/*` and
`wasi:clocks/wall-clock`. A TS library that never touches files or the wall
clock declares `"pure": true` in its `info()` JSON (the TS SDK does this for
you when the library opts in) and then needs **no** `capabilities:` grant and
no `allow_library_capabilities: true`: the engine links those interfaces so
the component instantiates, but attaches no preopens — any actual file
access fails at runtime. (The `capabilities:` **key** is still required on
every `libraries:` entry — write `capabilities: []` for a grant-less
library; omitting the key is a validation error.) A TS library that really
reads files still declares
`capabilities: [fs]` (a read-only preopen of the run's `fs_root`) plus
`allow_library_capabilities: true`. The build already strips `wasi:random`,
`wasi:http` and timers.

### Config extensions (WIT 0.3)

A TS library can claim one top-level `config.yaml` key and its JSON Schema
through `configSchema`. This example exports the `{ "key", "schema" }` JSON
contract shown in the [YAML reference](yaml-reference.md), then reads the
validated block back from the run settings:

```ts
import { defineLibrary } from "@perfscale/library-sdk";

export default defineLibrary({
  name: "configlib",
  configSchema: {
    key: "configlib",
    schema: {
      type: "object",
      properties: {
        endpoint: { type: "string" },
        pool_size: { type: "integer", minimum: 1 },
      },
      required: ["endpoint"],
      additionalProperties: false,
    },
  },
  functions: {
    endpoint: {
      description: "The configured endpoint",
      call(_argv, ctx) {
        const block = (ctx.settings.extensions ?? {})["configlib"] as
          | { endpoint?: string; pool_size?: number }
          | undefined;
        return block?.endpoint ?? "https://localhost";
      },
    },
  },
});
```

```yaml
libraries:
  - use: ./configlib.wasm
    capabilities: []
configlib:
  endpoint: https://api.test
  pool_size: 16
```

The extension block is optional; when omitted, `extensions` has no
`configlib` entry and the library can apply its own fallback. When present,
the block is validated at lint and run start — here `endpoint` is required,
`pool_size` must be at least 1, and unknown fields are rejected. The key must
match `[a-z][a-z0-9_]*` and be unique across built-in keys and loaded
libraries. `perfscale-library-build` selects the `perfscale-library-config`
world automatically when `configSchema` is present.

The Rust `export_library!` macro currently exports the base
`perfscale-library` world. To declare a schema from Rust, use direct WIT
bindings for `perfscale-library-config`, as in the complete
[`configlib` example](../crates/perfscale-library-sdk/examples/configlib/src/lib.rs).

## Go

The [`github.com/Perfscale/sdk-libraries/go`](https://github.com/Perfscale/sdk-libraries/tree/main/go)
module demonstrates a TinyGo component and its build pipeline. Go uses
`wit-bindgen-go` directly for the current WIT contracts; the repository does
not yet provide the same high-level `Library`/`Ctx` helpers as the TypeScript
SDK. The same WIT approach works for custom steps and reporters as well as
value generators.

## The ABI contract

Every library component exports `library`; a component declaring a config
extension additionally exports `config-schema` through the 0.3
`perfscale-library-config` world (`wit/library.wit` in this repo, vendored
into each SDK repo):

```wit
// interface library
info: func() -> string;   // JSON: { name, version, functions: […] }
init: func(config-json: string) -> result<_, string>;
call: func(ctx: context, func-name: string, args-json: string)
    -> result<string, string>;

// interface config-schema, additionally exported by the 0.3 config world
config-schema: func() -> string; // JSON: { key, schema }
```

Arguments and results are JSON strings (every language has JSON; the
destination is always a payload slot). The engine accepts components built
against WIT `perfscale:library@0.1.x`, `@0.2.x`, and `@0.3.x`. ABI 0.2 added
`settings-json`; 0.3 added the config world for declaring extensions. Older
components keep loading: 0.1 has no settings field, while declaring
`config-schema` requires rebuilding against 0.3. Minors are additive-only;
an unsupported major fails to load with both versions named in the error.

### Custom steps (RFC 009, `perfscale:step@0.1.0`)

For a complete action example with build commands, YAML, outputs, metrics,
and capabilities, see the [custom steps guide](core/custom-steps.md). For
end-of-run output, see the [custom reporters guide](core/custom-reporters.md).

A component may also export **steps** — actions dispatchable from `use:` as
`lib/<alias>/<step>`. The additive `perfscale:step@0.1.0` package
(`wit/step/step.wit` in this repo, resolved against a byte-pinned vendored
copy of `library.wit` in `wit/step/deps/`) defines the worlds:

```wit
// world perfscale-steps = perfscale-library (0.3) plus:
run: func(ctx: step-context, step-id: string, params-json: string)
    -> result<string, string>;
```

`info()` stays the single manifest: it gains `steps: [{name, description}]`
(a steps-only component sets `functions: []`), and the manifest must agree
with the exported ABI or the component fails to load. The `Ok` payload is
the serialized action result: `success` (required), `output`, `logs`
(`out`/`err`/`sys`), `metrics` (counters / duration-sample arrays — folded
like a native step's), optional `http_sample`, and optional
`secret_output_paths` (output keys the engine masks in logs). The
`perfscale-steps-exec` world adds the `host-exec` import — host-mediated
one-shot process execution, granted by `capabilities: [process]` plus
`allow_process_actions: true`. The engine fixtures
(`crates/perfscale-library-sdk/examples/steps`, `stepexec`) show both
shapes with raw `wit-bindgen`; SDK-level helpers ride the SDK repos.

### Run settings delivery

The `info()` manifest may also declare `"settings_once": true`. The Rust SDK
emits this flag and retains the run's frozen settings when later calls carry
an empty settings string. A current engine sends full settings to such a
component on its first completed call and an empty string on subsequent
calls, avoiding a fresh host-side allocation and copy per call. Components
without the flag keep receiving full settings on every call.

Compatibility is bidirectional: an older engine ignores the unknown manifest
field and continues sending full settings on every call, while a current SDK
replaces its stored settings whenever it receives a nonempty payload. The WIT
contract and the meaning of `Ctx.settings()` / `ctx.settings_json` do not
change.

Functions marked `secret: true` in `info()` have every result masked
(`***`) in the run log — minted credentials never leak into logs. Declare
it on the outermost producing function; never derive-and-return partial
secrets.

## Running and distributing your library

- **Local iteration**: declare `use: ./mylib.wasm` (path relative to the
  declaring YAML) and run — nothing else needed.
- **Distribution**: HTTPS or
  `git+<repo>@<ref>#<path>` sources, fetched once by `perfscale install`
  into the content-addressed cache and pinned in `perfscale.lock`; `run`
  and `lint` then work fully offline. A `sha256:` pin is recommended
  (verified on install) — without it the computed digest is pinned with a
  warning.
- **Performance**: `perfscale install` also *burns* each library — AOT
  precompiles it to a native artifact, so runs deserialize instead of
  recompiling per run. `perfscale burn -f test.yaml -o ./perfscale+libs`
  goes further and embeds the libraries into a standalone binary copy —
  one file to ship to load generators.
- **Capabilities**: libraries run in a fail-closed wasmtime sandbox — see
  the [libraries guide](core/libraries.md) for the capability model.
- **Docker**: the sdk-libraries repo carries a hermetic authoring image
  (`ts/docker/Dockerfile` — Node 24 + the published SDK; `docker build -t
  perfscale-library-build ts/docker`, then `docker run --rm -v "$PWD:/src"
  -w /src perfscale-library-build mylib.ts -o mylib.wasm`). Running
  libraries in the engine's Docker images — mount layout, the install
  cache, burned standalone binaries — is covered in
  [Running perfscale in Docker](core/docker.md#wasm-libraries).

## Links

- [Libraries guide](core/libraries.md) — using libraries in tests
- [YAML reference](yaml-reference.md#libraries-libraries) — the full
  `libraries:` config surface
- [RFC 005](../rfcs/005-libraries.md) — design rationale
- [Perfscale/sdk-libraries](https://github.com/Perfscale/sdk-libraries) —
  TS/JS SDK + Go recipe ·
  [library-random](https://github.com/Perfscale/library-random) — author
  template ·
  [@perfscale/library-sdk on npm](https://www.npmjs.com/package/@perfscale/library-sdk)
