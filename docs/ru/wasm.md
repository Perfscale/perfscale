# Сборки WebAssembly

Нативный step-движок perfscale поставляется и в виде WebAssembly — для
хостов, где нативный бинарь не запустить: WebContainers (advent-of-load),
обычный Node, браузеры. Это тот же движок (`perfscale-core`), а не порт:
те же `test.yaml` / `config.yaml`, проверки, пороги, расписания
`stages:` / `arrival:`, общие переменные, `before:` / `after:` и итоговая
сводка, что и у `perfscale run -f test.yaml -c config.yaml`.

Таргетов **два**. Движок у них один, а различаются они тем, что может дать
движку хост:

| | `perfscale-wasm-nodejs` | `perfscale-wasm-web` |
|---|---|---|
| Где работает | Node ≥22, WebContainers | браузеры, бандлеры (ES-модуль) |
| Точка входа | CLI `perfscale-wasm` (`cli.cjs`) или `require()` | `import init, { run } from "./perfscale_wasm.js"` |
| Мост хоста | `host.cjs`, его ставит CLI (fs, insecure HTTP, сокеты `ws`) | встроенного нет — страница может поставить свой |
| Файлы (`std/file-*`, `std/read-json`, `runFiles`, локальный `import:`) | ✅ `node:fs` | ❌ если страница не дала мост |
| `insecure: true` (HTTP) | ✅ | ❌ браузер всегда проверяет сертификаты |
| `std/ws*` | ✅ | ✅ — в рамках ограничений браузерного WebSocket |
| `std/ws-ping`, `headers` при ws-handshake, `skipTLSVerify` | ✅ с npm-пакетом `ws` (необязательная зависимость) | ❌ браузерный WebSocket API их не даёт |
| Цели на другом origin | без ограничений | CORS: цель должна разрешать origin страницы |

Оба таргета прикладываются к каждому релизу на GitHub:
`perfscale-wasm-nodejs.tar.gz` / `perfscale-wasm-web.tar.gz`.

## Установка из npm

```sh
npm install @perfscale/wasm-nodejs   # или @perfscale/wasm-web
npx perfscale-wasm run -f test.yaml -c config.yaml
```

Те же пакеты дублируются в npm-реестр GitHub Packages как
`@perfscale/perfscale-wasm-nodejs` / `@perfscale/perfscale-wasm-web`:

```sh
# GitHub Packages требует токен с `read:packages`, даже для публичных пакетов.
echo "@perfscale:registry=https://npm.pkg.github.com" >> .npmrc
echo "//npm.pkg.github.com/:_authToken=${GITHUB_TOKEN}" >> .npmrc
npm install @perfscale/perfscale-wasm-nodejs   # или @perfscale/perfscale-wasm-web
npx perfscale-wasm run -f test.yaml -c config.yaml
```

## Сборка

```sh
./scripts/build-wasm.sh nodejs   # → target/perfscale-wasm-nodejs/ (+ .tar.gz)
./scripts/build-wasm.sh web      # → target/perfscale-wasm-web/   (+ .tar.gz)

# или через Docker, рядом с linux-бинарями:
docker buildx build -f docker/release.Dockerfile --target wasm \
  --platform linux/amd64 --output type=local,dest=./dist .
```

Нужны `wasm-pack` и Rust-таргет `wasm32-unknown-unknown`. Остальные таргеты
wasm-pack (`bundler`, `deno`, `no-modules`) собираются так же и ведут себя
как `web`.

## Таргет nodejs

```sh
cd perfscale-wasm-nodejs
npm install                       # подтянет необязательный пакет `ws`
node cli.cjs run -f test.yaml -c config.yaml [--quiet] [-i name=value]... [--allow-remote-import]
```

Флаги и маршрутизация вывода — как у `perfscale run`: сводка в stdout,
всё остальное в stderr. Код выхода — код прогона: 0 — успех, 1 — провален
порог `severity: fail` или некорректный профиль нагрузки.

Из JS:

```js
require("./perfscale-wasm-nodejs/host.cjs").install(); // до загрузки движка
const wasm = require("./perfscale-wasm-nodejs/perfscale_wasm.js");

const code = await wasm.runFiles("test.yaml", "config.yaml", {
  quiet: true,
  inputs: { env: "staging" },
  onLine: (source, text) => console.log(source, text), // stdout | stderr | system
});
```

`host.cjs` ставит `globalThis.__perfscaleHost`:

- **файлы** — `readFile`, `writeFile`, `appendFile`, `removeFile`, `stat`
  поверх `node:fs`;
- **insecure HTTP** — запросы шагов с `insecure: true` идут через
  `node:http(s)` с `rejectUnauthorized: false` (у `fetch` нет такого
  переключателя на уровне запроса). Движок помечает их служебным
  заголовком, мост его срезает — до цели он не доходит;
- **WebSocket** — если установлен пакет `ws`, сокеты берутся из него:
  работают `std/ws-ping`, `headers` при handshake и `skipTLSVerify`. Без него
  движок использует глобальный `WebSocket` Node, и эти три возможности
  завершают шаг ошибкой с названием недостающего пакета.

## Таргет web

```js
import init, { run, validate } from "./perfscale-wasm-web/perfscale_wasm.js";

await init();
const code = await run(testYaml, configYaml, {
  onLine: (source, text) => console.log(source, text),
});
```

Страница передаёт YAML строками (`run`): для `runFiles` и относительных
`import:` нужна файловая система. Удалённые `import:` работают с
`allowRemoteImport: true`, если их разрешает CORS.

Ограничения задаёт браузер, а не perfscale:

- **CORS** — каждая цель (`std/http`, `std/graphql`, `std/llm`, удалённые
  импорты) должна отвечать origin страницы; нестандартные заголовки
  вызывают preflight. Некоторые заголовки (`Host`, `Cookie`, `Origin` и др.)
  выставить нельзя вообще.
- **TLS** — сертификаты проверяются всегда; `insecure: true` ничего не
  меняет.
- **WebSocket** — нет ping/pong (`std/ws-ping` падает), нет `headers` при
  handshake (шаг падает), нет `skipTLSVerify` (шаг падает).
- **Файлы** — нет, пока страница не поставит свой
  `globalThis.__perfscaleHost` (`readFile(path) → Uint8Array`,
  `writeFile(path, bytes)`, `appendFile(path, bytes)`, `removeFile(path)`,
  `stat(path) → {size, mtimeMs}`; синхронные, ошибки с Node-кодом вроде
  `ENOENT`) — например, поверх Map в памяти или OPFS.
- **Пропускная способность** — движок делит единственный поток страницы со
  всем остальным, что на ней работает.

## Недоступно в обоих таргетах

Эти шаги завершаются ошибкой «`<action>` is not available in the wasm build:
`<причина>`»: `std/tcp`, `std/udp` (сырые сокеты), `std/grpc*` (HTTP/2 поверх
сырого TCP), `std/db-*` (SQL-драйверы), `std/pubsub` (клиент NATS),
`std/child_process`, `std/kill_process` (подпроцессы). Только в нативной
сборке также: git-`import:`, встроенные GPU-коллекторы (`gpu.source`) и
раннеры k6 / locust / JMeter.

Оба таргета выполняют все VU в однопоточном event loop хоста, поэтому
wasm-прогон даёт меньше нагрузки, чем нативный бинарь на той же машине.
Разницу показывают строки `perfscale (wasm)` в [бенчмарках](benchmarks.md).
