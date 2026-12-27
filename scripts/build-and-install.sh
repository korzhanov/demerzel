#!/usr/bin/env bash
# Сборка debug-бандла и установка в /Applications вместе с виджетом.
# Сборка → подпись → замена /Applications/Demerzel.app → запуск.
# Только установка без сборки: bash scripts/build-and-install.sh --install-only
# Сборка без установки: NO_INSTALL=1 bun run build:install
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

APP_SRC="$ROOT/src-tauri/target/debug/bundle/macos/Demerzel.app"
APP_DST="/Applications/Demerzel.app"

# Промежуточные файлы после успешной сборки: Xcode DerivedData виджета и Siri,
# incremental-кэш и flycheck Cargo. Бандл уже содержит .appex, поэтому они не нужны.
# Кэш зависимостей (target/debug/deps, build) не трогаем: без него следующая сборка полная.
# Оставить всё: KEEP_BUILD_CACHE=1.
cleanup_build_garbage() {
  if [[ "${KEEP_BUILD_CACHE:-}" == "1" ]]; then
    return 0
  fi
  rm -rf "$ROOT/src-tauri/macos-siri/build" "$ROOT/src-tauri/macos-widget/build"
  rm -rf "$ROOT/src-tauri/target/debug/incremental" "$ROOT/src-tauri/target/flycheck0"
  echo "[cleanup] промежуточные файлы сборки удалены"
}

if [[ "${1:-}" != "--install-only" ]]; then
  # Только .app: DMG для установки не нужен, а hdiutil часто не может отмонтировать образ.
  # Без подписи обновлений: приватного ключа updater'а на Mac нет.
  bun run tauri build --debug --bundles app --config '{"bundle":{"createUpdaterArtifacts":false}}'
  # Чистим только если бандл с виджетом собрался; при ошибке логи сборки остаются для разбора.
  if [[ -d "$APP_SRC/Contents/PlugIns/TauriWidgetExtension.appex" ]]; then
    cleanup_build_garbage
  fi
fi

if [[ "${NO_INSTALL:-}" == "1" ]]; then
  echo "[install] пропущено (NO_INSTALL=1). Бандл: $APP_SRC"
  exit 0
fi

if [[ ! -d "$APP_SRC/Contents/PlugIns/TauriWidgetExtension.appex" ]]; then
  echo "В бандле нет TauriWidgetExtension.appex, виджеты не установятся: $APP_SRC" >&2
  echo "Проверьте xcodegen (brew install xcodegen) и лог сборки виджета." >&2
  exit 1
fi

# Работающую копию закрываем, иначе её файлы не заменить.
osascript -e 'tell application "Demerzel" to quit' >/dev/null 2>&1 || true
for _ in $(seq 1 20); do
  pgrep -xq Demerzel || break
  sleep 0.5
done

bash scripts/sign-macos.sh "$APP_SRC"
rm -rf "$APP_DST"
cp -R "$APP_SRC" /Applications/
bash scripts/sign-macos.sh "$APP_DST"
open "$APP_DST"
echo "[install] установлено: $APP_DST. Виджеты: Notification Center → Edit Widgets → Demerzel."
