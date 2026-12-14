# Пользовательские репортеры (WASM)

Пользовательский репортер превращает завершённый прогон в нужный команде формат: короткую текстовую сводку, CI-аннотацию, внутренний JSON или несколько файлов. Он вызывается один раз после остановки нагрузки и получает тот же канонический документ `report@v1`, что и встроенный JSON-репортер.

Используйте его для **итогового вывода**. Для живых метрик Prometheus и OTLP нужны [streaming-репортеры](metrics.md#streaming-репортеры-prometheus-remote-write-и-otlp). Для данных внутри шага используйте [пользовательский шаг](custom-steps.md) или [библиотеку генераторов](libraries.md).

## Жизненный цикл репортера

В текущем ABI `perfscale:reporter@0.1.0` есть **одно событие**:

| Событие | Когда вызывается | Входные данные | Результат |
|---|---|---|---|
| `onReport` | Ровно один раз за прогон, после его завершения и сборки канонического отчёта | `report@v1`, `with.config`, `emit` | Необязательная однострочная сводка или ошибка |

Загрузка и валидация компонента до прогона **не вызывает** `onReport`. Прогон с failed-запросами или failed thresholds тоже вызывает событие: эти ошибки уже отражены в отчёте. Возврат или выброс ошибки отмечает сбой доставки репортера, но не является отдельным событием и не меняет exit code.

Hooks `onStart`, `onIteration`, `onRequest`, `onError` и `onClose` в этом ABI отсутствуют. `emit` — функция записи файла через хост во время `onReport`, а не подписка на событие. Авторитетный контракт находится в [`wit/reporter/reporter.wit`](https://github.com/Perfscale/perfscale/blob/main/wit/reporter/reporter.wit).

Встроенные streaming-репортеры устроены иначе: `during_run: true` отправляет кумулятивные снапшоты метрик каждые `interval_ms` и финальный снапшот в конце. Это не callbacks в WASM-репортер; final-only WASM-репортер не принимает `during_run: true`.

## Rust, TypeScript или Go

Во всех трёх языках репортер реализует один WIT-контракт `perfscale:reporter@0.1.0`. В TypeScript есть высокоуровневый `defineReporter`; Rust и Go используют сгенерированные WIT-bindings. Все они получают `report@v1` и пишут через `emit-file` хоста.

## 1. Напишите репортер

TypeScript SDK передаёт три значения: объект `report@v1`, содержимое `with.config` и функцию `emit` для записи файлов.

```ts
import { defineReporter } from "@perfscale/library-sdk";

export default defineReporter({
  name: "team-summary",
  onReport(report, config, emit) {
    const steps = report.steps ?? [];
    const verdicts = report.verdicts ?? [];
    const lines = [
      `run ${report.run.run_id} (${report.run.engine}, ${report.run.duration_s}s)`,
      ...steps.map(
        (step) =>
          `${step.name}: ${step.count} calls, ${step.failed} failed, ` +
          `p95 ${(step.duration.p95 * 1000).toFixed(1)}ms`,
      ),
      ...verdicts.map(
        (verdict) =>
          `${verdict.pass ? "PASS" : "FAIL"} ${verdict.threshold} ` +
          `${verdict.expression} (observed ${verdict.observed})`,
      ),
    ];

    emit("summary.txt", lines.join("\n") + "\n");
    if ((config as { includeRaw?: boolean }).includeRaw === true) {
      emit("report.json", JSON.stringify(report, null, 2));
    }

    const failed = verdicts.filter((verdict) => !verdict.pass).length;
    return `${steps.length} steps, ${failed} failed thresholds`;
  },
});
```

Установите SDK и соберите компонент. TypeScript SDK требует Node.js 24 или новее:

```sh
npm install @perfscale/library-sdk
npx perfscale-library-build --kind reporter team-summary.ts -o team-summary.wasm
```

`onReport` возвращает однострочную сводку или ничего. Выброшенная ошибка считается ошибкой доставки. Репортер работает после определения результата теста, поэтому его ошибка логируется и учитывается, но **не меняет exit code прогона**.

## Репортер на Rust

Rust использует тот же мир `perfscale-reporter`. `host::emit_file` — сгенерированный binding безопасного канала записи:

```rust
mod bindings {
    wit_bindgen::generate!({
        path: "wit/reporter",
        world: "perfscale-reporter",
    });
}

use bindings::exports::perfscale::reporter::reporter::Guest;
use bindings::perfscale::reporter::host;

struct TeamSummary;

impl Guest for TeamSummary {
    fn on_report(report_json: String, _config_json: String) -> Result<String, String> {
        let report: serde_json::Value = serde_json::from_str(&report_json)
            .map_err(|error| error.to_string())?;
        if report["schemaVersion"] != "report@v1" {
            return Err("expected report@v1".into());
        }
        let steps = report["steps"].as_array().map_or(0, Vec::len);
        let run_id = report["run"]["run_id"].as_str().unwrap_or("unknown");
        let summary = format!("run {run_id}: {steps} steps");
        host::emit_file("summary.txt", &summary)?;
        Ok(summary)
    }
}

bindings::export!(TeamSummary with_types_in bindings);
```

Соберите через `cargo build --release --target wasm32-wasip2`. Полный fixture — [`crates/perfscale-library-sdk/examples/reporter`](https://github.com/Perfscale/perfscale/tree/main/crates/perfscale-library-sdk/examples/reporter).

## Репортер на Go

Сгенерируйте `perfscale-reporter` через `wit-bindgen-go`. `reporter.Exports.OnReport` возвращает сводку через `cm.Result`, а `host.EmitFile` записывает файлы:

```go
package main

import (
    "encoding/json"
    "fmt"

    "go.bytecodealliance.org/cm"
    "example.com/summary/internal/gen/perfscale/reporter/host"
    "example.com/summary/internal/gen/perfscale/reporter/reporter"
)

func init() {
    reporter.Exports.OnReport = func(
        reportJSON string,
        _ string,
    ) (result cm.Result[string, string, string]) {
        var report map[string]any
        if err := json.Unmarshal([]byte(reportJSON), &report); err != nil {
            result.SetErr("invalid report: " + err.Error())
            return result
        }
        steps, _ := report["steps"].([]any)
        summary := fmt.Sprintf("%d steps", len(steps))
        if err := host.EmitFile("summary.txt", summary); err.IsErr() {
            result.SetErr("emit failed")
            return result
        }
        result.SetOK(summary)
        return result
    }
}
```

Сгенерируйте bindings и соберите через TinyGo pipeline из Go-примеров:

```sh
go run go.bytecodealliance.org/cmd/wit-bindgen-go@latest generate \
  --world perfscale-reporter --out internal/gen "$PWD/wit/reporter"
```

Компонент должен экспортировать `perfscale:reporter/reporter@0.1.0`; проверьте его через `wasm-tools component wit summary.wasm`.

## 2. Настройте отчёт

```yaml
# config.yaml
vus: 10
duration: 30s
report:
  reporters:
    - use: wasm:./team-summary.wasm
      with:
        output: ./artifacts/perfscale
        config:
          includeRaw: true
```

Запустите обычный сценарий:

```sh
perfscale lint test.yaml config.yaml
perfscale run -f test.yaml -c config.yaml
cat artifacts/perfscale/summary.txt
```

| Параметр | Значение |
|---|---|
| `use` | `wasm:` и путь к компоненту относительно YAML-файла с объявлением |
| `with.output` | Каталог вывода; по умолчанию `./perfscale-report-<module>` |
| `with.config` | Любое JSON-значение, передаваемое в `onReport`; по умолчанию `{}` |

WASM-репортер можно указывать рядом со встроенными JSON, JUnit, HTML и streaming-репортерами. У каждого своя конфигурация и каталог вывода.

## 3. Структура `report@v1`

Документ описывает весь прогон, а не один HTTP-ответ:

- `schemaVersion` равен `report@v1`;
- `run` содержит `run_id`, движок, время, длительность и labels;
- `steps` содержит count, rate, ошибки и квантили длительности **в секундах** по каждому шагу;
- `verdicts` содержит выражения thresholds, наблюдаемые значения и pass/fail;
- `metrics` описывает зарегистрированные семейства метрик и записанные значения.

Для миллисекунд умножайте квантили на 1000. Не разбирайте текстовую сводку терминала, когда доступен канонический документ.

## Безопасность вывода

У репортера нет общего WASI-доступа к файловой системе или сети. Каждый файл проходит через `emit(name, contents)` внутрь `with.output`:

- абсолютные пути запрещены;
- компоненты `..`, пустые и `.` запрещены;
- обход каталога через backslash запрещён;
- недостающие родительские каталоги создаёт хост.

`emit("nested/summary.txt", text)` разрешён. `emit("../secret", text)` завершится ошибкой. Это позволяет запускать сторонние репортеры без произвольной записи в файловую систему хоста.

## Тестирование без WASM

SDK содержит host-side harness. `testReport` возвращает сводку и карту записанных файлов, поэтому форматирование можно проверить без компиляции и нагрузочного прогона.

```ts
import assert from "node:assert/strict";
import { testReport, type ReportV1 } from "@perfscale/library-sdk";
import reporter from "./team-summary.ts";

const report = {
  schemaVersion: "report@v1",
  run: { run_id: "smoke-1", engine: "native", duration_s: 1 },
  steps: [],
  verdicts: [],
} as ReportV1;

const { summary, files } = testReport(reporter, report, { includeRaw: true });
assert.match(summary, /0 steps/);
assert.ok(files["summary.txt"].includes("smoke-1"));
assert.ok(files["report.json"]);
```

Запустите обычные тесты языка, затем проверьте настоящий компонент через `perfscale lint` и короткий прогон. Полный пример находится в [`examples/summary`](https://github.com/Perfscale/sdk-libraries/tree/main/ts/examples/summary), а Rust-вариант — в примерах perfscale.

## Встроенный или пользовательский репортер

| Задача | Выбор |
|---|---|
| Канонический машиночитаемый отчёт | `std/report/json@v1` |
| CI test cases и ошибки thresholds | `std/report/junit@v1` |
| Офлайн-дашборд для человека | `std/report/html@v1` |
| Prometheus или OpenTelemetry во время прогона | `std/report/prometheus-rw@v1`, `std/report/otel@v1` |
| Свой текстовый/JSON-формат или несколько файлов | `wasm:./your-reporter.wasm` |

WASM-репортеры доступны только в нативной сборке, но не в WebAssembly-движке. См. [WebAssembly targets и ограничения](../wasm.md).
