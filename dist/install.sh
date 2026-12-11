#!/bin/sh
# Mouse Emulator — установка в систему пользователя:
#   * бинарник         → ~/.local/bin/mouse-emulator
#   * иконка           → ~/.local/share/icons/mouse-emulator-icon.png
#   * иконка скролинга → ~/.local/share/icons/mouse-emulator-scroll.png
#   * пункт меню       → ~/.local/share/applications/mouse-emulator.desktop
#   * автозапуск       → ~/.config/autostart/mouse-emulator.desktop
# Ничего не трогает вне $HOME; повторный запуск обновляет файлы.
set -e

NAME="mouse-emulator"
HERE="$(cd "$(dirname "$0")" && pwd)"

BIN_SRC="$HERE/../target/release/$NAME"
[ -x "$BIN_SRC" ] || BIN_SRC="$HERE/$NAME"
DESKTOP_SRC="$HERE/$NAME.desktop"
ICON_SRC="$HERE/$NAME-icon.png"
SCROLL_SRC="$HERE/$NAME-scroll.png"

if [ ! -x "$BIN_SRC" ]; then
    echo "ошибка: бинарник $NAME не найден ни в target/release, ни рядом со скриптом" >&2
    echo "сначала соберите его: cargo build --release" >&2
    exit 1
fi
for f in "$DESKTOP_SRC" "$ICON_SRC" "$SCROLL_SRC"; do
    if [ ! -f "$f" ]; then
        echo "ошибка: не найден $f" >&2
        exit 1
    fi
done

BIN_DST="$HOME/.local/bin"
APPS_DST="$HOME/.local/share/applications"
ICON_DST="$HOME/.local/share/icons"
AUTOSTART_DST="$HOME/.config/autostart"

mkdir -p "$BIN_DST" "$APPS_DST" "$ICON_DST" "$AUTOSTART_DST"

install -m 0755 "$BIN_SRC" "$BIN_DST/$NAME"
install -m 0644 "$ICON_SRC" "$ICON_DST/$NAME-icon.png"
install -m 0644 "$SCROLL_SRC" "$ICON_DST/$NAME-scroll.png"
install -m 0644 "$DESKTOP_SRC" "$APPS_DST/$NAME.desktop"
install -m 0644 "$DESKTOP_SRC" "$AUTOSTART_DST/$NAME.desktop"

echo "установлено:"
echo "  $BIN_DST/$NAME"
echo "  $ICON_DST/$NAME-icon.png"
echo "  $ICON_DST/$NAME-scroll.png"
echo "  $APPS_DST/$NAME.desktop          (пункт меню)"
echo "  $AUTOSTART_DST/$NAME.desktop     (автозапуск)"
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPS_DST" || true
fi
echo "Mouse Emulator установлен; перезапустите сессию или запустите его из меню."
