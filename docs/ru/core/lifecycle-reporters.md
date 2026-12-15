# Трассирующие репортеры (WASM)

Каждый WASM-репортер один раз получает `onReport` с каноническим документом `report@v1`. Его элементы `steps[]` содержат число вызовов и ошибок шага, rate, агрегаты длительности и опциональные сырые сэмплы, поэтому summary-репортеры не платят за события.

Lifecycle-трассировка — отдельный opt-in для диагностики, где нужен точный порядок событий. Установите `trace: true` для компонента `perfscale:reporter@0.2.0`, чтобы наблюдать прогон от старта до итогового отчёта. Только тогда он получает все события в одном экземпляре, а состояние гостя сохраняется до `onReport`. Без `trace` компонент 0.2 ведёт себя как 0.1 и получает только `onReport`.

## Порядок событий с `trace: true`

| Событие | Когда вызывается | Основные поля |
|---|---|---|
| `onStart` | Один раз до любого setup-шага | `run_id`, `environment`, `configuration`, `scenario` |
| `onBefore` | Один раз до непустого `before:` | `run_id` |
| `onIteration` | Перед каждой итерацией VU | `vu_id`, `iteration` |
| `onStep` | Перед каждым действием, включая setup и teardown | `phase`, `step`, `action`, `vu_id`, `iteration` |
| `onStdout` | Для каждой строки stdout действия, включая `std/log@v1` | `phase`, `step`, `action`, `vu_id`, `iteration`, `text` |
| `onError` | Ошибка действия, check, setup/teardown или thresholds | `phase`, `step`, `action`, `error` |
| `onAfter` | Один раз до непустого `after:`, включая ошибку setup | `run_id` |
| `onReport` | Один раз в конце с каноническим отчётом | `report@v1`, `with.config`, `emit` |

Setup-шаг идёт после `onBefore`, teardown-шаг — после `onAfter`. `onReport` всегда последнее событие для репортера.

`onStart.environment` содержит OS и архитектуру. Значения переменных окружения помечены как masked и не раскрываются. Configuration и scenario описывают исполняемую YAML-модель, а не произвольный текст логов.

## Один прогон по событиям

Предположим, в конфиге есть setup, один HTTP-шаг и teardown. Хост вызывает репортер в таком порядке:

```text
onStart                 → configuration + scenario
onBefore                → начало setup
onStep (phase=before)   → действие setup
onIteration             → VU 1 начинает итерацию 1
onStep (phase=step)     → HTTP-действие
onStdout (phase=step)   → только если действие пишет в stdout
onError (phase=check)   → только если inline check провалился
onIteration             → VU 1 начинает итерацию 2
onStep (phase=step)     → HTTP-действие повторно
onAfter                 → начало teardown
onStep (phase=after)    → действие teardown
onReport                → итоговый report@v1
```

При провале threshold приходит `onError (phase=thresholds)` после итогового вычисления метрик и перед `onReport`. Ошибка действия и ошибка inline check — отдельные события. `onBefore` и `onAfter` пропускаются, если соответствующие YAML-блоки пусты. `onError` не заменяет `onReport`: даже неудачный прогон формирует итоговый документ.

Payload — структурированные JSON-значения; `onStdout.text` содержит исходную замаскированную строку лога:

- `onStart`: идентификатор прогона, окружение, полная конфигурация нагрузки и steps/before/after сценария;
- `onBefore` / `onAfter`: только `run_id`;
- `onIteration`: `vu_id` и номер итерации с 1;
- `onStep`: `phase` жизненного цикла, имя `step`, ID `action`, а для VU-шагов `vu_id` и `iteration`;
- `onStdout`: тот же контекст действия и замаскированный `text`. Перехватывается stdout действий, но не системные сводки и stderr. Действует обычная фильтрация `quiet`, а строка по-прежнему выводится в консоль;
- `onError`: тот же контекст шага плюс `error` — строка или структурированное JSON-значение.

Хост сериализует вызовы конкурентных VU через отдельного работника репортера. Два callback на одном экземпляре никогда не выполняются одновременно. На горячем пути VU события имеют типизированное представление, группируются в batch на итерацию и преобразуются в JSON работником. До четырёх shard-очередей вместе хранят 8192 события, поэтому медленный репортер не блокирует VU: при переполнении удаляется самый старый batch. Перед `onReport` хост обрабатывает все очереди и выводит в лог число пропущенных событий.

## Пример на TypeScript

Объявляйте только нужные hooks; `onReport` остаётся обязательным. Сборка автоматически выбирает lifecycle-мир при наличии hooks.

```ts
import { defineReporter, type LifecycleReporterDefinition } from "@perfscale/library-sdk";

const events: string[] = [];

export default defineReporter({
  onStart(event) {
    events.push(`start ${event.run_id}: ${event.configuration.vus ?? "staged"}`);
  },
  onBefore() {
    events.push("before");
  },
  onIteration(event) {
    events.push(`iteration ${event.iteration}`);
  },
  onStep(event) {
    events.push(`step ${event.step} (${event.phase})`);
  },
  onStdout(event) {
    events.push(`stdout ${event.step}: ${event.text}`);
  },
  onError(event) {
    events.push(`error ${event.phase}`);
  },
  onAfter() {
    events.push("after");
  },
  onReport(report, _config, emit) {
    events.push(`report ${report.run.run_id}`);
    emit("events.txt", events.join("\n") + "\n");
    return `${events.length} events`;
  },
} as LifecycleReporterDefinition);
```

Сборка и запуск:

```sh
npx perfscale-library-build --kind reporter lifecycle.ts -o lifecycle.wasm
perfscale run -f test.yaml -c config.yaml
```

```yaml
# config.yaml
report:
  reporters:
    - use: wasm:./lifecycle.wasm
      trace: true
      with:
        output: ./artifacts/lifecycle
```

## Rust и Go

Используйте `wit/reporter-lifecycle/reporter.wit` с миром `perfscale-lifecycle-reporter`. Реализуйте `reporter.on-report` и семь методов `lifecycle`. В Rust bindings применяется `wit-bindgen`, в Go — `wit-bindgen-go` и `cm.Result`. Методы называются `on_start`, `on_before` в Rust и `OnStart`, `OnBefore` в Go.

Полный Rust fixture: [`crates/perfscale-library-sdk/examples/lifecycle-reporter`](https://github.com/Perfscale/perfscale/tree/main/crates/perfscale-library-sdk/examples/lifecycle-reporter).

## Property, fuzz и mutation-покрытие

Тесты host генерируют детерминированные последовательности событий и payload: порядок и итоговый отчёт сохраняются для каждой последовательности. Неизвестные имена событий и malformed input возвращают ошибки без паник. TypeScript SDK проверяет тот же WIT glue на malformed JSON и исключениях hooks. Mutation-покрытие `src/lifecycle.ts` через Stryker — 100%; Rust host включён в `cargo mutants` CI matrix. Эти тесты дополняют, а не заменяют интеграционный тест нативного runner.

## Состояние и ошибки

Один экземпляр обслуживает все события прогона: можно считать итерации, копить failed-шаги и использовать это состояние в `onReport`. События конкурентных VU сериализуются хостом. Ошибка репортера логируется, но не меняет exit code. Ошибка действия или threshold — входные данные `onError`, а не сбой самого репортера.

`emit` доступен во время `onReport` и пишет только безопасные относительные пути внутри `with.output`. События содержат структурированные данные, но не значения секретного окружения. Не записывайте authorization-заголовки и секретные outputs в event-файлы.
