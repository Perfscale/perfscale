# Пользовательские шаги (WASM)

Пользовательский шаг — это действие WASM-компонента, которое стоит в `test.yaml` рядом со встроенными шагами. Он полезен для специфичной подписи запросов, проприетарного протокола или бизнес-логики, которую генератор `${alias.fn(...)}` уже не покрывает.

Шаг реализует `perfscale:step@0.1.0` и вызывается как `lib/<alias>/<step>`. Компонент получает интерполированный `with:` и возвращает success, output, логи и метрики по общему с нативными действиями контракту. Движок управляет VU, проверками, thresholds и отчётами; компонент выполняет только само действие.

## 1. Объявите компонент

Пример на Rust экспортирует шаг `login`, возвращает сессию, счётчик и измерение длительности. Компонент только с шагами объявляет `functions: []`; в том же manifest можно экспортировать и функции-генераторы.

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

Добавьте WIT-файлы из [`wit/step`](https://github.com/Perfscale/perfscale/tree/main/wit/step) и зависимости:

```toml
[dependencies]
serde_json = "1"
wit-bindgen = "0.53"
```

Manifest определяет внешний интерфейс: `name` задаёт alias по умолчанию, `steps[].name` становится суффиксом действия, `pure: true` означает отсутствие потребности в файловой системе и часах. Несоответствие manifest экспортированному ABI останавливает загрузку.

## 2. Соберите и проверьте

Rust напрямую создаёт WASI Preview 2 component:

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/acme_steps.wasm ./acme.wasm
perfscale lint test.yaml config.yaml
```

`perfscale lint` загружает manifest и проверяет все `lib/`-ссылки. Опечатка `lib/acme/logni` обнаружится до запуска нагрузки.

## 3. Вызовите шаг

Объявите компонент один раз и передайте его выход следующим шагам:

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

- `use` выбирает действие через `lib/` и alias из `as:`.
- `with` интерполируется до вызова компонента: `${{ vu }}`, `${{ env.* }}` и выходы предыдущих шагов работают как в нативных действиях.
- `outputs: auth` сохраняет объект `output`; `${{ auth.session }}` читает его дальше.
- `secret_output_paths` перечисляет ключи, которые заменяются на `***` в логах. Сами значения остаются доступны сценарию.
- `success: false` или `Err` проваливает шаг, попадает в метрики ошибок и thresholds так же, как ошибка нативного действия.

## Поля результата

Обязателен только `success`; остальные поля необязательны.

| Поле | Назначение |
|---|---|
| `output` | Любое JSON-значение для `outputs:` и `__last__` |
| `logs` | Строки `[{ tag: "out|err|sys", line: "…" }]` |
| `metrics` | Число — счётчик, массив — измерения длительности в миллисекундах |
| `http_sample` | Необязательный `{ duration_ms, status, failed }` для HTTP-совместимой сводки |
| `secret_output_paths` | Ключи выхода, значения которых маскируются в логах |

Имена метрик должны состоять из строчных `[a-z0-9_]` и не пересекаться с сериями движка. Гистограммы `<name>_duration` и `<name>_rtt` также создают rate `<name>_failed`.

## Capabilities

Начинайте с `capabilities: []`. Добавляйте только необходимые host-интерфейсы и задайте `allow_library_capabilities: true` для любого непустого разрешения.

| Capability | Что разрешает |
|---|---|
| `clock` | WASI wall clock; контекст уже содержит Unix milliseconds |
| `fs` | Чтение файлов только под `fs_root` |
| `net: ["api.example.com:443"]` | HTTP через хост к перечисленным хостам и портам; сырые сокеты не выдаются |
| `process` | Одноразовый запуск процесса через хост; дополнительно нужен `allow_process_actions: true` |

Компонент с `process` использует мир `perfscale-steps-exec` и вызывает `host-exec` с явными executable, argv, полной заменой environment, stdin и timeout. Shell и наследование окружения отсутствуют. Вывод ограничен, по timeout дерево процессов уничтожается.

## Тестирование без нагрузочного прогона

Выносите логику в обычные Rust-функции и тестируйте их на хосте. Сам компонент проверьте lint и небольшим end-to-end запуском:

```sh
cargo test
perfscale lint test.yaml config.yaml
perfscale run -f test.yaml -c config.yaml --quiet
```

Полные fixtures с ошибками, метриками, секретами и запуском процессов находятся в [`crates/perfscale-library-sdk/examples/steps`](https://github.com/Perfscale/perfscale/tree/main/crates/perfscale-library-sdk/examples/steps) и `stepexec`. Для генераторов значений начните с [руководства по библиотекам](libraries.md).
