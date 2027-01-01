# Эпик: план фич карты (30.12.2026)

Ветка эпика: `epic/feature-map-2026-12-30` (от main `4305f4a`).
Merge в main — только по слову Олега. Перед каждым merge: `premerge-check.sh demerzel <ветка> origin/epic/feature-map-2026-12-30`.
JobHelper не трогать.

## Состояние фич

| Фича | Статус | Issue / PR |
|---|---|---|
| 1. Badge и подсказка свободного порта (AutomationsPanel) | в main (PR #195); issue #191 открыт до QA | #191 / #195 |
| 2. Сводка summary.json в iCloud для iPhone | в работе: модуль и 7 тестов в main, доводка | #197 |
| 3. App Intents / Siri: статус и перезапуск (docs/siri-app-intents.md) | кандидат, после фичи 2 | #101 |

Карта фич (PR #196, issue #193) ведётся отдельно и в этом эпике не меняется.

## Фича 2 — #197 (summary.json в iCloud)

Ветка: `feat/197-icloud-summary` (от эпика). PR → эпик.

Коммиты:
1. `test: перезапись summary.json в iCloud при изменении сводки (Refs #197)` — тест на `Written` при изменённом содержимом (сейчас покрыты только первая запись и `Unchanged`).
2. `docs: статус проверки iCloud summary (Refs #197)` — результаты тестов в docs/icloud-summary.md.

Вне агентского объёма (нужен Олег или ручная проверка): проверка на реальном iPhone в Файлы → iCloud Drive → Demerzel; включение `icloud.enabled` на живом Mac.

Критерии приёмки:
- `cargo test icloud_sync` зелёный (≥8 тестов).
- Полный `cargo test` без новых падений.
- Premerge-check пройден.

## Фича 3 — App Intents / Siri (#101), после фичи 2

Ветка: `feat/101-siri-app-intents` (от эпика). Коммиты (план, исполнение после приёмки фичи 2):
1. `docs: уточнить контракт AskDemerzelStatus / RestartProcess (Refs #101)`.
2. `feat: интент AskDemerzelStatus через dem.sock (Refs #101)`.
3. `feat: интент RestartProcess с подтверждением (Refs #101)`.
4. `test: тесты сокет-клиента интентов (Refs #101)`.

Блокер: сборка appex требует Xcode и подпись; без этого только docs и тесты.

## Смоук-тесты (QA, в конце)

- Фича 2: `cargo test icloud_sync`; `sync_summary` при `enabled=false` не пишет файл; при отсутствии CloudDocs возвращает NotFound.
- Фича 3: план-пункты сверяются по docs; сборка appex — только при наличии Xcode.
