#!/bin/sh
# Mouse Emulator — удаление файлов, установленных install.sh.
set -e

NAME="mouse-emulator"
rm -f "$HOME/.local/bin/$NAME" \
      "$HOME/.local/share/applications/$NAME.desktop" \
      "$HOME/.local/share/icons/$NAME-icon.png" \
      "$HOME/.local/share/icons/$NAME-scroll.png" \
      "$HOME/.config/autostart/$NAME.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$HOME/.local/share/applications" || true
fi
echo "Mouse Emulator удалён."
