# Changelog

All notable changes to **SoundMaster** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Native Windows frameless window minimize support (`WS_MINIMIZEBOX` + `ShowWindow(SW_MINIMIZE)`) and tray left-click restore.
- Bundled signed kernel-level Virtual Audio Driver integration (`drivers/mit-signed-vad`, `Virtual Audio Driver by MTT`) across WASAPI device classification, priority endpoint selection, driver scripts, and Windows installers.
- Automated GitHub Actions CI/CD workflows for formatting, Clippy, unit/integration tests, driver verification, cross-platform builds, SemVer release-please automation, and GitHub Releases.

## [0.1.0] - 2026-12-05

### Added
- Initial SoundMaster Virtual Audio Router, multi-bus mixer, 5-band parametric EQ, Linkwitz-Riley crossovers, latency alignment, and clock-drift compensation engine.
