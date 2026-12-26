# SoundMaster for Linux

SoundMaster runs natively on Linux with **PipeWire** (automatic virtual sink `soundmaster_virtual`, hot-plug discovery, and low-latency `pw_stream` transport) and automatically falls back to **ALSA** on systems without PipeWire.

## Contents of This Package

- `soundmaster-daemon` — Headless background DSP engine & owner-only IPC server (`$XDG_RUNTIME_DIR/soundmaster/engine.sock`)
- `soundmaster-ui` — Native desktop UI (Wayland & X11)
- `soundmaster-daemon.service` — `systemd --user` service template
- `soundmaster.desktop` — Desktop application launcher entry
- `icon.png` — Application icon (`256x256`)
- `install_soundmaster.sh` — Per-user installer (`~/.local/bin`, `.desktop`, icon, `systemd --user`)
- `uninstall_soundmaster.sh` — Clean uninstaller
- `99-soundmaster-realtime.conf` — Optional `/etc/security/limits.d/` real-time priority config (fallback if `rtkit` is unavailable)
- `linux-soak-test.sh` — Repeatable latency / XRUN soak-test harness
- `LINUX_LATENCY_GUIDE.md` — Real-time scheduling (`limits.d`, `rtkit`) & PipeWire quantum guide
- `LINUX_HARDWARE_VALIDATION.md` — Hardware validation matrix & release sign-off checklist

## Quick Install

### Ubuntu / Debian (`.deb` package — recommended)

```bash
sudo apt install ./SoundMaster-*-amd64.deb
systemctl --user daemon-reload
systemctl --user enable --now soundmaster-daemon.service
```

### Portable Tarball (any Linux distro)

```bash
tar -xzf SoundMaster-*-linux-x64.tar.gz
cd SoundMaster-*-linux-x64
chmod +x install_soundmaster.sh uninstall_soundmaster.sh linux-soak-test.sh soundmaster-daemon soundmaster-ui
./install_soundmaster.sh
```

To run the bundled latency/XRUN soak test against the extracted release binary:

```bash
./linux-soak-test.sh --duration 60 --tone --out soak-report.json
```

Or register the `systemd --user` service directly from any directory:

```bash
./soundmaster-daemon --install-service
```

## Managing the Daemon (`systemctl --user`)

```bash
systemctl --user status soundmaster-daemon.service
systemctl --user restart soundmaster-daemon.service
systemctl --user stop soundmaster-daemon.service
journalctl --user -u soundmaster-daemon.service -f
```

## Desktop Environment & System Tray Notes

- **KDE Plasma / Wayland & X11**: StatusNotifierItem (SNI) tray works out of the box; closing the window minimizes the UI to the tray while the daemon keeps routing audio.
- **GNOME**: Stock GNOME does not expose an AppIndicator tray unless the *AppIndicator and KStatusNotifierItem Support* extension is installed. When no tray host is detected (or when launched with `--no-tray` / `SOUNDMASTER_NO_TRAY=1`), SoundMaster automatically switches to **close-exits-UI fallback**: closing the window exits `soundmaster-ui` cleanly while `soundmaster-daemon` continues running uninterrupted in the background.

## Uninstalling

```bash
./uninstall_soundmaster.sh
# or:
~/.local/bin/soundmaster-daemon --uninstall-service
```

## Packaging Note

Ubuntu/Debian `.deb` packages (`SoundMaster-*-amd64.deb`) and portable `.tar.gz` archives are published on every GitHub Release. AppImage, Flatpak, and `.rpm` packages will follow after field validation across desktop environments.
