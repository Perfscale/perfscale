# perfscale-wasm

perfscale's native step engine (perfscale-core itself) compiled to
WebAssembly, for hosts without a native binary — WebContainers
(advent-of-load), Node, browsers. Same test/config YAML, checks,
thresholds, `stages:`/`arrival:` schedules, shared variables and end-of-run
summary as `perfscale run -f test.yaml -c config.yaml`.

```sh
./scripts/build-wasm.sh nodejs     # → target/perfscale-wasm-nodejs/ (+ .tar.gz)
node target/perfscale-wasm-nodejs/cli.cjs run -f test.yaml -c config.yaml [--quiet] [-i k=v]
```

Other wasm-pack targets build the same way (`web`, `bundler`, `deno`,
`no-modules` → `target/perfscale-wasm-<target>/`). Releases ship
`perfscale-wasm-nodejs.tar.gz` and `perfscale-wasm-web.tar.gz`; the Docker
route is `docker buildx build -f docker/release.Dockerfile --target wasm
--output type=local,dest=dist .`.

Targets, host bridge and per-target limits: [docs/wasm.md](../../docs/wasm.md)
(ru: [docs/ru/wasm.md](../../docs/ru/wasm.md)).
