# Custom steps (WASM)

A custom step is a WASM component action that appears next to built-in steps in `test.yaml`. Use it when a scenario needs vendor-specific signing, a proprietary protocol, or reusable business logic that a `${alias.fn(...)}` value generator cannot express.

Custom steps implement `perfscale:step@0.1.0` and run as `lib/<alias>/<step>`. They receive the interpolated `with:` object and return the same success, output, logs, and metrics contract as native actions. The engine handles VU execution, checks, thresholds, and reports; your component handles only the action.

## Rust, TypeScript, or Go

The action contract is language-neutral WIT. Rust uses `wit-bindgen`, TypeScript can use generated WIT bindings, and Go uses `wit-bindgen-go` with TinyGo. The high-level SDK helpers and the action ABI are different layers: a language does not need a `defineStep` helper to export a valid step.

## 1. Declare the component

This Rust example exports a `login` step. It returns a session value, one counter, and one duration sample. A steps-only component declares `functions: []`; a component can also export generator functions through the same manifest.

```rust
mod bindings {
    wit_bindgen::generate!({
        path: "wit/step",
        world: "perfscale-steps",
    });
}

use bindings::exports::perfscale::library::library::{Context as LibCtx, Guest as LibraryGuest};
use bindings::exports::perfscale::step::step::{Guest as StepGuest, StepContext};
use serde_json::json;

struct AcmeSteps;

impl LibraryGuest for AcmeSteps {
    fn info() -> String {
        json!({
            "name": "acme",
            "version": "1.0.0",
            "pure": true,
            "functions": [],
            "steps": [
                { "name": "login", "description": "Create an Acme session" }
            ]
        }).to_string()
    }

    fn init(_config_json: String) -> Result<(), String> {
        Ok(())
    }

    fn call(_ctx: LibCtx, name: String, _args_json: String) -> Result<String, String> {
        Err(format!("unknown function '{name}'"))
    }
}

impl StepGuest for AcmeSteps {
    fn run(ctx: StepContext, step_id: String, params_json: String) -> Result<String, String> {
        let params: serde_json::Value = serde_json::from_str(&params_json)
            .map_err(|error| format!("invalid step parameters: {error}"))?;
        match step_id.as_str() {
            "login" => {
                let user = params["user"].as_str().ok_or("'user' is required")?;
                Ok(json!({
                    "success": true,
                    "output": {
                        "session": format!("session-for-{user}"),
                        "vu": ctx.vu_id,
                        "step_name": ctx.step_name
                    },
                    "logs": [{ "tag": "out", "line": "session created" }],
                    "metrics": {
                        "acme_logins_total": 1,
                        "acme_login_duration": [2.5]
                    },
                    "secret_output_paths": ["session"]
                }).to_string())
            }
            other => Err(format!("unknown step '{other}'")),
        }
    }
}

bindings::export!(AcmeSteps with_types_in bindings);
```

Add the WIT files from [`wit/step`](https://github.com/Perfscale/perfscale/tree/main/wit/step) and these dependencies:

```toml
[dependencies]
serde_json = "1"
wit-bindgen = "0.53"
```

The manifest matters. `name` is the default alias, `steps[].name` becomes the action suffix, and `pure: true` says the component needs no ambient filesystem or clock access. A component whose manifest disagrees with its exported ABI fails to load.

## Go with generated WIT bindings

Generate the `perfscale-steps` world and assign `step.Exports.Run`. The result uses `cm.Result[string, string, string]`: the first string is the success/error payload type, and the second is the error text type.

```go
package main

import (
    "encoding/json"
    "fmt"

    "go.bytecodealliance.org/cm"
    "example.com/acme/internal/gen/perfscale/step/step"
)

func init() {
    step.Exports.Run = func(
        ctx step.StepContext,
        stepID string,
        paramsJSON string,
    ) (result cm.Result[string, string, string]) {
        var params map[string]any
        if err := json.Unmarshal([]byte(paramsJSON), &params); err != nil {
            result.SetErr("invalid parameters: " + err.Error())
            return result
        }
        if stepID != "login" {
            result.SetErr(fmt.Sprintf("unknown step %q", stepID))
            return result
        }
        payload, _ := json.Marshal(map[string]any{
            "success": true,
            "output": map[string]any{
                "session": fmt.Sprintf("session-for-%v", params["user"]),
                "vu": ctx.VuID,
            },
            "metrics": map[string]any{"acme_logins_total": 1},
            "secret_output_paths": []string{"session"},
        })
        result.SetOK(string(payload))
        return result
    }
}
```

Generate bindings from an absolute WIT path and use the same TinyGo component pipeline as the Go library example:

```sh
go run go.bytecodealliance.org/cmd/wit-bindgen-go@latest generate \
  --world perfscale-steps --out internal/gen "$PWD/wit/step"
```

The component also exports `info`, `init`, and `call` from `perfscale:library/library`, just like the Rust example. See the [Go example build pipeline](https://github.com/Perfscale/sdk-libraries/tree/main/go/examples/hello) for TinyGo componentization and `wasm-tools` validation.

## 2. Build and lint

Rust emits a WASI Preview 2 component directly:

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/acme_steps.wasm ./acme.wasm
perfscale lint test.yaml config.yaml
```

`perfscale lint` loads the manifest and validates every `lib/` action reference. A typo such as `lib/acme/logni` fails before load generation starts.

## 3. Call the step

Declare the component once, then use its outputs in later steps and checks:

```yaml
# test.yaml
libraries:
  - use: ./acme.wasm
    as: acme
    capabilities: []

steps:
  - name: create a session
    use: lib/acme/login
    with:
      user: "trader-${{ vu }}"
    outputs: auth

  - name: require a session
    use: std/check@v1
    with:
      on: auth.session

  - name: use the session
    use: std/http@v1
    with:
      url: https://api.example.test/orders
      headers:
        x-session: "${{ auth.session }}"
```

```yaml
# config.yaml
vus: 10
duration: 30s
```

- `use` selects the component with `lib/` and its alias with `as:`.
- `with` is interpolated before the guest sees it. `${{ vu }}`, `${{ env.* }}`, and previous outputs work as they do in native steps.
- `outputs: auth` stores the returned `output` object. `${{ auth.session }}` reads it in the next step.
- `secret_output_paths` marks output keys that must appear as `***` in logs. It does not remove them from step outputs.
- `success: false` or an `Err` return fails the step, feeds error metrics, and participates in thresholds like any native failure.

## Result fields

Only `success` is required. Everything else is optional.

| Field | Purpose |
|---|---|
| `output` | Any JSON value available through `outputs:` and `__last__` |
| `logs` | `[{ tag: "out|err|sys", line: "…" }]` tagged log lines |
| `metrics` | A number for a counter or an array of duration samples in milliseconds |
| `http_sample` | Optional `{ duration_ms, status, failed }` for HTTP-compatible summaries |
| `secret_output_paths` | Output keys whose values must be masked in logs |

Metric names must be lowercase `[a-z0-9_]` and cannot collide with engine-owned series. `<name>_duration` and `<name>_rtt` histograms also mint the corresponding `<name>_failed` rate.

## Capabilities

Start with `capabilities: []`. Add only the host interfaces the component actually needs, and set `allow_library_capabilities: true` for every non-empty grant.

| Capability | What it allows |
|---|---|
| `clock` | WASI wall clock; call context already supplies Unix milliseconds |
| `fs` | Read-only files under the run's `fs_root` |
| `net: ["api.example.com:443"]` | Host-mediated HTTP to listed hosts and ports; raw sockets are never granted |
| `process` | One-shot host-mediated process execution; also requires `allow_process_actions: true` |

A process-enabled component uses the `perfscale-steps-exec` world and calls `host-exec` with an explicit executable, argv, replacement environment, stdin, and timeout. There is no shell and no inherited environment. Output is capped, and a timeout kills the process tree.

## Test without a load run

Keep action logic in ordinary Rust functions and unit-test them on the host. Use the real component for one lint and a small end-to-end run:

```sh
cargo test
perfscale lint test.yaml config.yaml
perfscale run -f test.yaml -c config.yaml --quiet
```

For the complete fixture, including failures, metrics, secrets, and process execution, see [`crates/perfscale-library-sdk/examples/steps`](https://github.com/Perfscale/perfscale/tree/main/crates/perfscale-library-sdk/examples/steps) and `stepexec`. For generator functions rather than actions, start with the [libraries guide](libraries.md).
