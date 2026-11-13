# Проверка перехода на ручной запуск проекта

Дата: 13 ноября 2026. Новая схема каталога: v5.

## Выполнено

- `cargo test --workspace --lib --offline`: 85 unit-тестов прошли.
- `cargo clippy --workspace --all-targets --offline -- -D warnings`.
- `cargo fmt --all --check`, `git diff --check`, `python3 scripts/check_architecture.py`.
- `cargo build --offline`.

Отдельно выполнены реальные Docker-интеграции на одноразовых данных:

| Тест | Проверенный результат |
| --- | --- |
| `docker_restores_both_databases_preserves_old_on_failure_and_restarts` | Физические MySQL/ClickHouse бекапы восстановлены; Stop/Start сохраняет данные; новое поколение сохраняет порты; повреждённый бекап не заменяет активные БД; GUI shutdown оставляет их работающими |
| `two_sandboxes_share_archives_keep_databases_isolated_and_never_launch_projects` | Две песочницы восстанавливаются параллельно из общего набора; данные и реквизиты изолированы; отсутствующий Compose проекта не мешает; локальный env не изменяется; проект не запускается; контейнеры БД переиспользуются |
| `docker_observation_survives_recreate_and_never_mutates_projects` | Две Compose-группы обнаружены и привязаны; stats и поток logs получены; recreate меняет ID и переподключает поток; detach/shutdown не останавливают контейнеры |
| `global_shutdown_keeps_all_database_and_legacy_application_containers` | Общие owner/session/instance признаки не приводят к остановке внешних ресурсов при выходе |
| `watchdog_keeps_active_resources_when_parent_pipe_closes` | Завершение родительского процесса не останавливает активные контейнеры |
| `v4_migration_adopts_legacy_databases_and_preserves_application_resources` | БД без новых role labels и legacy mixed Compose принимаются без пересоздания, сохранены ID/секреты/чтение данных; Stop/Start не выполняет mixed Compose; Delete сохраняет application-контейнер, его volume и общую сеть |

Unit-проверки дополнительно покрывают исходный JSON-архив v4, повторное открытие
каталога, active/pending/retired, неизменность идентичности/секретов, отказ более
новой схемы, Git/worktree, отмену CLI, HTTP 200/302/500 и ограничение events.
Регрессионные проверки подтверждают сохранение wildcard/IPv6 host bindings в плане,
закрытие исключённого фильтром log source и независимый HTTP-опрос при недоступном Docker.

Независимое source review: три замечания исправлены и повторно проверены.
Визуально проверен пустой экран Connection & monitoring при 1100×720
(верх и низ после прокрутки) и верх при 640×400. Подтверждена работа прокрутки
и открытие пользовательского GPUI selector. Тестовые окна закрыты.

## Границы проверки

Это не утверждение о полном прохождении всех 31 приёмочного сценария на всех
вариантах Docker/ОС. Следующие сочетания не прошли полный отдельный fault-injection:

- подмена daemon ID на том же endpoint и настоящий restart Docker Engine;
- отказ logging driver, непрерывный предельный поток logs и длительная нагрузка UI;
- DNS/TLS ошибки и timeout пользовательского HTTP endpoint;
- занятый закреплённый порт на живом хосте;
- worktree, смонтированный остановленным контейнером;
- обрыв процесса посередине SQLite-миграции и переключения поколений;
- orphan legacy-watchdog и запуск отдельного старого бинарника на v5;
- полный визуальный/клавиатурный проход заполненных DB/container rows,
  нижней части минимального окна и модалки выхода во время восстановления.

Эти ограничения проверки не должны интерпретироваться как подтверждённые сценарии.
Реализация сохраняет консервативные проверки и сообщает ошибки, а не обходит их.

## Повторный запуск

```sh
cargo test --workspace --lib --offline
cargo test -p sandbox_sandboxes docker_restores_both --lib --offline -- --ignored
cargo test -p sandbox_sandboxes two_sandboxes_share --lib --offline -- --ignored
cargo test -p sandbox_sandboxes v4_migration_adopts --lib --offline -- --ignored
cargo test -p sandbox_runtime docker_observation_survives --lib --offline -- --ignored
cargo test -p sandbox_runtime global_shutdown_keeps --lib --offline -- --ignored
cargo test -p sandbox_sandboxes watchdog_keeps_active --lib --offline -- --ignored
```

Не запускать старую версию параллельно с новой. Резервная копия SQLite создаётся
до миграции; она сохраняет метаданные, а не Docker volumes. Проверки используют
одноразовые каталоги и собственные Docker-ресурсы; GUI-проверки должны закреплять
`SANDBOX_PREPARE_TEST_DATA_DIR` внутри launcher, а не только в окружении терминала.
