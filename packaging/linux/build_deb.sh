#!/usr/bin/env bash
set -euo pipefail

# Build a Debian/Ubuntu .deb package for SoundMaster from compiled release binaries.
# Usage: packaging/linux/build_deb.sh <VERSION> <BIN_DIR> <OUT_DIR> [ARCH]

if [[ $# -lt 3 ]]; then
  echo "Usage: $0 <VERSION> <BIN_DIR> <OUT_DIR> [ARCH]" >&2
  exit 2
fi

VERSION="$1"
BIN_DIR="$2"
OUT_DIR="$3"
ARCH="${4:-amd64}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

if [[ ! -f "$BIN_DIR/soundmaster-daemon" || ! -f "$BIN_DIR/soundmaster-ui" ]]; then
  echo "Error: expected soundmaster-daemon and soundmaster-ui in $BIN_DIR" >&2
  exit 1
fi

# Debian sorts '~' before release versions (e.g. 0.2.0-rc.1 -> 0.2.0~rc.1).
DEB_VERSION="${VERSION//-/\~}"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

PKG_ROOT="$WORK_DIR/soundmaster_${DEB_VERSION}_${ARCH}"
mkdir -p \
  "$PKG_ROOT/DEBIAN" \
  "$PKG_ROOT/usr/bin" \
  "$PKG_ROOT/usr/lib/systemd/user" \
  "$PKG_ROOT/usr/share/applications" \
  "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps" \
  "$PKG_ROOT/usr/share/doc/soundmaster" \
  "$PKG_ROOT/etc/security/limits.d"

install -m 0755 "$BIN_DIR/soundmaster-daemon" "$PKG_ROOT/usr/bin/soundmaster-daemon"
install -m 0755 "$BIN_DIR/soundmaster-ui" "$PKG_ROOT/usr/bin/soundmaster-ui"
install -m 0755 "$REPO_ROOT/scripts/linux-soak-test.sh" "$PKG_ROOT/usr/bin/soundmaster-soak-test"

sed 's|^ExecStart=.*|ExecStart=/usr/bin/soundmaster-daemon|' \
  "$SCRIPT_DIR/soundmaster-daemon.service" \
  > "$PKG_ROOT/usr/lib/systemd/user/soundmaster-daemon.service"
chmod 0644 "$PKG_ROOT/usr/lib/systemd/user/soundmaster-daemon.service"

sed 's|^Exec=.*|Exec=/usr/bin/soundmaster-ui|' \
  "$SCRIPT_DIR/soundmaster.desktop" \
  > "$PKG_ROOT/usr/share/applications/soundmaster.desktop"
chmod 0644 "$PKG_ROOT/usr/share/applications/soundmaster.desktop"

install -m 0644 "$REPO_ROOT/crates/assets/icon.png" \
  "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps/soundmaster.png"
install -m 0644 "$SCRIPT_DIR/99-soundmaster-realtime.conf" \
  "$PKG_ROOT/etc/security/limits.d/99-soundmaster-realtime.conf"
install -m 0644 "$SCRIPT_DIR/README.md" \
  "$PKG_ROOT/usr/share/doc/soundmaster/README-LINUX.md"
install -m 0644 "$REPO_ROOT/docs/LINUX_LATENCY_GUIDE.md" \
  "$PKG_ROOT/usr/share/doc/soundmaster/LINUX_LATENCY_GUIDE.md"
install -m 0644 "$REPO_ROOT/docs/LINUX_HARDWARE_VALIDATION.md" \
  "$PKG_ROOT/usr/share/doc/soundmaster/LINUX_HARDWARE_VALIDATION.md"

INSTALLED_KB="$(du -sk "$PKG_ROOT" | awk '{print $1}')"

cat > "$PKG_ROOT/DEBIAN/control" <<EOF
Package: soundmaster
Version: ${DEB_VERSION}
Section: sound
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_KB}
Maintainer: SoundMaster Maintainers <maintainers@soundmaster.local>
Homepage: https://github.com/Floopydisk/soundmaster
Depends: libc6, libpipewire-0.3-0 | libpipewire-0.3-0t64, libasound2 | libasound2t64, libgtk-3-0 | libgtk-3-0t64, libayatana-appindicator3-1, libxdo3, libfontconfig1, libwayland-client0, libx11-6
Recommends: pipewire-audio | pipewire, wireplumber, rtkit
Description: Low-latency PipeWire virtual audio router and real-time DSP engine
 SoundMaster provides a user-space PipeWire virtual sink (soundmaster_virtual)
 with multi-output routing, Linkwitz-Riley crossovers, 10-band parametric EQ,
 fractional drift-lock clock synchronization, and acoustic latency calibration.
EOF

cat > "$PKG_ROOT/DEBIAN/conffiles" <<EOF
/etc/security/limits.d/99-soundmaster-realtime.conf
EOF

cat > "$PKG_ROOT/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database /usr/share/applications >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
cat <<'MSG'
SoundMaster installed!
To enable and start the background audio daemon for your user session, run:
  systemctl --user daemon-reload
  systemctl --user enable --now soundmaster-daemon.service
Then launch "SoundMaster" from your application menu or run: soundmaster-ui
MSG
EOF
chmod 0755 "$PKG_ROOT/DEBIAN/postinst"

mkdir -p "$OUT_DIR"
OUT_DEB="$OUT_DIR/SoundMaster-${VERSION}-${ARCH}.deb"
dpkg-deb --root-owner-group --build "$PKG_ROOT" "$OUT_DEB"
echo "Built Debian package: $OUT_DEB"
