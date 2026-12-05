#!/usr/bin/env bash
set -euo pipefail

# SoundMaster Linux User-Space Uninstaller
# Stops & removes the systemd --user service, binaries, desktop entry, and icon.
# User profiles in ~/.config/soundmaster/profiles are preserved.

PREFIX_BIN="${XDG_BIN_HOME:-$HOME/.local/bin}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"

APP_FILE="$DATA_HOME/applications/soundmaster.desktop"
ICON_FILE="$DATA_HOME/icons/hicolor/256x256/apps/soundmaster.png"
UNIT_FILE="$CONFIG_HOME/systemd/user/soundmaster-daemon.service"

echo "==> Stopping and removing soundmaster-daemon systemd user service"
if [[ -x "$PREFIX_BIN/soundmaster-daemon" ]] && command -v systemctl >/dev/null 2>&1; then
  "$PREFIX_BIN/soundmaster-daemon" --uninstall-service || true
elif command -v systemctl >/dev/null 2>&1; then
  systemctl --user disable --now soundmaster-daemon.service >/dev/null 2>&1 || true
  rm -f "$UNIT_FILE"
  systemctl --user daemon-reload >/dev/null 2>&1 || true
else
  rm -f "$UNIT_FILE"
fi

echo "==> Removing binaries, desktop entry, and icon"
rm -f "$PREFIX_BIN/soundmaster-daemon" "$PREFIX_BIN/soundmaster-ui" "$APP_FILE" "$ICON_FILE"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || true
fi

echo "SoundMaster uninstalled. Saved profiles in $CONFIG_HOME/soundmaster/profiles were preserved."
