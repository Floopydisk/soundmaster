#!/usr/bin/env bash
set -euo pipefail

# SoundMaster Linux User-Space Installer
# Installs binaries, desktop entry, icon, and systemd --user daemon service
# into XDG user directories (~/.local/bin, ~/.local/share, ~/.config/systemd/user).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX_BIN="${XDG_BIN_HOME:-$HOME/.local/bin}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"

APP_DIR="$DATA_HOME/applications"
ICON_DIR="$DATA_HOME/icons/hicolor/256x256/apps"
SYSTEMD_USER_DIR="$CONFIG_HOME/systemd/user"

if [[ ! -x "$SCRIPT_DIR/soundmaster-daemon" || ! -x "$SCRIPT_DIR/soundmaster-ui" ]]; then
  echo "Error: run this script from the extracted SoundMaster Linux tarball directory containing soundmaster-daemon and soundmaster-ui." >&2
  exit 1
fi

echo "==> Installing SoundMaster binaries to $PREFIX_BIN"
mkdir -p "$PREFIX_BIN" "$APP_DIR" "$ICON_DIR" "$SYSTEMD_USER_DIR"
install -m 0755 "$SCRIPT_DIR/soundmaster-daemon" "$PREFIX_BIN/soundmaster-daemon"
install -m 0755 "$SCRIPT_DIR/soundmaster-ui" "$PREFIX_BIN/soundmaster-ui"

if [[ -f "$SCRIPT_DIR/icon.png" ]]; then
  echo "==> Installing application icon to $ICON_DIR/soundmaster.png"
  install -m 0644 "$SCRIPT_DIR/icon.png" "$ICON_DIR/soundmaster.png"
fi

if [[ -f "$SCRIPT_DIR/soundmaster.desktop" ]]; then
  echo "==> Installing desktop entry to $APP_DIR/soundmaster.desktop"
  sed "s|^Exec=soundmaster-ui|Exec=$PREFIX_BIN/soundmaster-ui|" \
    "$SCRIPT_DIR/soundmaster.desktop" > "$APP_DIR/soundmaster.desktop"
  chmod 0644 "$APP_DIR/soundmaster.desktop"
fi

echo "==> Installing systemd --user service unit"
if command -v systemctl >/dev/null 2>&1; then
  "$PREFIX_BIN/soundmaster-daemon" --install-service
else
  install -m 0644 "$SCRIPT_DIR/soundmaster-daemon.service" \
    "$SYSTEMD_USER_DIR/soundmaster-daemon.service"
  echo "Note: systemctl not found; copied unit file to $SYSTEMD_USER_DIR/soundmaster-daemon.service."
fi

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$DATA_HOME/icons/hicolor" >/dev/null 2>&1 || true
fi

cat <<EOF

SoundMaster installed successfully!

Useful commands:
  systemctl --user status soundmaster-daemon.service   # Check daemon status
  journalctl --user -u soundmaster-daemon.service -f   # Follow daemon logs
  $PREFIX_BIN/soundmaster-ui                           # Launch desktop UI

Optional real-time scheduling setup (for Low Latency / Pro Audio presets):
  See LINUX_LATENCY_GUIDE.md for /etc/security/limits.d and PipeWire quantum settings.
EOF
