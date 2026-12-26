# Changelog

All notable changes to **SoundMaster** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.4](https://github.com/Floopydisk/soundmaster/compare/v0.1.3...v0.1.4) (2026-12-26)


### Features

* **daemon:** handle OS shutdown signals and pipeline recovery requests ([4ae5887](https://github.com/Floopydisk/soundmaster/commit/4ae5887e786aee9b5a7fe68c26164007d146ff08))
* **daemon:** make Windows service install idempotent with audio dependencies ([e31ca0d](https://github.com/Floopydisk/soundmaster/commit/e31ca0d9f07b723fed89f26e8e3932868ed8a330))
* **linux:** add ALSA hot-plug device topology poller ([3e38105](https://github.com/Floopydisk/soundmaster/commit/3e38105723fadaa6b8412ccbeea8db501895ac51))
* **linux:** add rtkit D-Bus real-time thread elevation with unit tests ([a90dba7](https://github.com/Floopydisk/soundmaster/commit/a90dba71861f3f86d1aa98614e29e5933d091640))
* **packaging:** add Debian/Ubuntu .deb package builder script ([1b3cef9](https://github.com/Floopydisk/soundmaster/commit/1b3cef90a0624960a3beb380cec3fe9ed800c485))
* **packaging:** add Linux limits.d real-time audio scheduling config ([9d98a09](https://github.com/Floopydisk/soundmaster/commit/9d98a094a702591a4fc7c3fe658d5cb64b923354))
* **packaging:** add MSI product icon and Windows Audio service dependencies ([236a282](https://github.com/Floopydisk/soundmaster/commit/236a282729bda92278628175c06626e34841c451))
* **packaging:** install app icon and start-minimized shortcut in PowerShell installer ([d09e8e4](https://github.com/Floopydisk/soundmaster/commit/d09e8e443a614116ebf19450bc2d996822d7ce83))
* **release:** enhance release workflow with draft handling and version validation ([c87cff9](https://github.com/Floopydisk/soundmaster/commit/c87cff9772314b6c22aa349862001340d9584aa9))
* **ui:** add startup and start-minimized-to-tray toggles in settings ([95a8743](https://github.com/Floopydisk/soundmaster/commit/95a8743dafe7d072c348840c4c88418f0d175d6a))
* **ui:** implement autostart, start-minimized mode, and single-instance show signal ([e43818a](https://github.com/Floopydisk/soundmaster/commit/e43818a14fe9263c1b31f1de3ecf59acc3a79b8d))
* **ui:** wire startup and start-minimized properties into MainWindow ([6a1b206](https://github.com/Floopydisk/soundmaster/commit/6a1b20653a24851191324b6cae003cc775b12467))


### Bug Fixes

* **linux:** improve PipeWire stream lifecycle and input handling ([2207dcc](https://github.com/Floopydisk/soundmaster/commit/2207dcc4a7c33066004aa51f61d9693329b35fc1))
* **packaging:** enforce elevation, add icons, and bundle daemon, driver, and autostart in Inno Setup ([57a5502](https://github.com/Floopydisk/soundmaster/commit/57a55024b975c69d73d88b3f4c93cc31a591625a))
* removed hardcoded app versioning ([7b60bc3](https://github.com/Floopydisk/soundmaster/commit/7b60bc3f93c7d0653840c56e7d079fadf37f2fe1))


### Code Refactoring

* **daemon:** extract sink retry backoff duration helper ([2b00a0c](https://github.com/Floopydisk/soundmaster/commit/2b00a0c6b4bef8a3e2210b78d50c7e945bb6a1de))
* **ipc:** expose Unix user runtime directory helpers publicly ([bc78f9c](https://github.com/Floopydisk/soundmaster/commit/bc78f9c6ac07ffa53278768497760e0625136403))
* **linux:** wire ALSA hot-plug listener into LinuxBackend ([7dfcf8e](https://github.com/Floopydisk/soundmaster/commit/7dfcf8e781b1f4ec2f3b9d858becca25657a14a6))


### Build & Packaging

* **linux:** add zbus dependency for rtkit D-Bus scheduling ([67f0c8f](https://github.com/Floopydisk/soundmaster/commit/67f0c8fad4e14af33eee946e19ed362e732573b3))
* **windows:** add script to generate multi-resolution icon.ico ([2d1c70d](https://github.com/Floopydisk/soundmaster/commit/2d1c70df1a88609990a004c2f8bd743addb6b9e9))


### CI/CD

* generate Windows icon and verify required installer inputs ([64c42ef](https://github.com/Floopydisk/soundmaster/commit/64c42ef2cfaa6458bd4223f8a5c509489b4b7bb1))
* **release:** generate Windows icon, verify installer inputs, and package icon in zip ([c24544e](https://github.com/Floopydisk/soundmaster/commit/c24544edf4c8c2a5742b16fce6affdd73f966a00))


### Documentation

* **packaging:** document .deb package installation and limits.d config ([666440b](https://github.com/Floopydisk/soundmaster/commit/666440b676a45d93d127b47006a7ec33d8fda80e))

## [0.1.3](https://github.com/Floopydisk/soundmaster/compare/v0.1.2...v0.1.3) (2026-12-06)


### Features

* **docs:** update Linux hardware validation and soak test documentation for clarity and completeness ([322135c](https://github.com/Floopydisk/soundmaster/commit/322135c5a3b20c48605d11314093197bca2850d2))
* **ipc:** enhance Unix IPC implementation with user runtime directory management and socket permissions ([946a0fd](https://github.com/Floopydisk/soundmaster/commit/946a0fd584ddb4143ab1de0a339860e0fe49aad4))
* **pipewire:** enhance default sink tracking and event emission for better audio management ([9d7808b](https://github.com/Floopydisk/soundmaster/commit/9d7808bdbbf1e8808a71d88d31392ac1019b129f))
* **single_instance:** improve Unix single-instance lock handling with sanitized filenames ([946a0fd](https://github.com/Floopydisk/soundmaster/commit/946a0fd584ddb4143ab1de0a339860e0fe49aad4))
* **sinks:** implement bounded exponential backoff for stream recovery and enhance device failure handling ([3ad7627](https://github.com/Floopydisk/soundmaster/commit/3ad76272546b1d4d46ae55d69bce4df31116ef4b))
* **traits:** add stream failure event and extend device event structure for better error reporting ([946a0fd](https://github.com/Floopydisk/soundmaster/commit/946a0fd584ddb4143ab1de0a339860e0fe49aad4))


### Bug Fixes

* **workflows:** update release output handling and add recovery for transient API errors ([62c8b93](https://github.com/Floopydisk/soundmaster/commit/62c8b93a345a1b91408f0e4b6c319ded046cee41))


### Code Refactoring

* **ui:** rename "NEGOTIATED LATENCY" to "CALLBACK PERIOD / LATENCY" for clarity ([b473c25](https://github.com/Floopydisk/soundmaster/commit/b473c25ce162e9994642a7d08e6b47aade3882f1))

## [0.1.2](https://github.com/Floopydisk/soundmaster/compare/v0.1.1...v0.1.2) (2026-12-05)


### Code Refactoring

* **workflows:** enhance release process with workflow_call and input parameters ([cda3914](https://github.com/Floopydisk/soundmaster/commit/cda3914268d1455641272fe9bd8d87994c110c53))

## [0.1.1](https://github.com/Floopydisk/soundmaster/compare/v0.1.0...v0.1.1) (2026-12-05)


### Features

* **audio:** improve WASAPI formats and low-latency initialization ([e5600e5](https://github.com/Floopydisk/soundmaster/commit/e5600e5be4aaf41c1b0e0f157c8f4493692cde4d))
* **audio:** preserve multichannel WASAPI capture ([d51cfc4](https://github.com/Floopydisk/soundmaster/commit/d51cfc4dfaff28dd70a5586a77ad8d4801b4d026))
* **calibration:** add acoustic latency calibration primitives and estimation functions ([5b7c046](https://github.com/Floopydisk/soundmaster/commit/5b7c04636febd1f54b525cd020bc1410a16e1358))
* **ci:** enhance Linux testing and packaging verification in CI workflows ([b3bc97f](https://github.com/Floopydisk/soundmaster/commit/b3bc97f9af965139e7973a2d776a2eab5c6c42ca))
* **clock_sync:** enhance drift controller with pipeline latency tracking and hardware clock estimation ([70f864c](https://github.com/Floopydisk/soundmaster/commit/70f864c4c9c0796bd518e365c59daf013aba2094))
* **daemon:** bound input backlog and add alignment IPC ([497691e](https://github.com/Floopydisk/soundmaster/commit/497691eeb630f8e7834decd8f0fc33daf8d154eb))
* **daemon:** identify bundled virtual audio driver ([9b32986](https://github.com/Floopydisk/soundmaster/commit/9b329868a2f514765a4ab9153e8455bdec50675e))
* **daemon:** separate drift lock and latency alignment ([b449916](https://github.com/Floopydisk/soundmaster/commit/b449916f650d0f792368f8752a436da333c6560c))
* **dependencies:** add libxdo-dev to CI and release workflows ([9a7bc8c](https://github.com/Floopydisk/soundmaster/commit/9a7bc8c39ddf3716830267b9c892bb41450cdf4b))
* **dependencies:** disable default features for backend-linux ([c3fe6f5](https://github.com/Floopydisk/soundmaster/commit/c3fe6f52c49dd15472037d5cac1c0e6379fec2f5))
* **docs:** add Linux Hardware Validation Matrix and Soak Test Guide ([3b983e4](https://github.com/Floopydisk/soundmaster/commit/3b983e4e80c19e37991380bc83c2d80450ddafc9))
* **driver:** install bundled signed virtual audio driver ([8942ef6](https://github.com/Floopydisk/soundmaster/commit/8942ef6216a7a7fddab69fbd6d388960c68e3eaa))
* **driver:** uninstall bundled virtual audio driver ([07dc752](https://github.com/Floopydisk/soundmaster/commit/07dc7525ead7c9a106af9359d9d3e513d20b8b93))
* **dsp:** configure output latency alignment ([f85f37c](https://github.com/Floopydisk/soundmaster/commit/f85f37c84d8d0653617b8f9d317f7b4a449a2b95))
* **dsp:** support negative output bus delay ([dbedf43](https://github.com/Floopydisk/soundmaster/commit/dbedf434f08b331b4ec3a705302b05d336b3d299))
* **engine:** add latency auto-align profile ([6b74113](https://github.com/Floopydisk/soundmaster/commit/6b74113f320ea2ee3089b1d6c2ea69aa4f569a59))
* **engine:** trim stale capture backlog ([fbf2b7f](https://github.com/Floopydisk/soundmaster/commit/fbf2b7fe9b613e9e73bb4fb86cde546f3b2b366a))
* enhance calibration and service management with soak test functionality and systemd support ([4d3d812](https://github.com/Floopydisk/soundmaster/commit/4d3d812ee0d0e6402ab20d67d78d2f3d6d7941fe))
* **enumerator:** enhance virtual driver classification and add unit tests ([66bc338](https://github.com/Floopydisk/soundmaster/commit/66bc338e34f9457b9e3b618a2651d62e6fcbd5bf))
* **graph:** integrate peak limiter and enhance output bus configuration ([5b7c046](https://github.com/Floopydisk/soundmaster/commit/5b7c04636febd1f54b525cd020bc1410a16e1358))
* **installer:** bundle and install signed audio driver ([7c4d733](https://github.com/Floopydisk/soundmaster/commit/7c4d733901964731c6d4329e6c84ded39c529b8b))
* **installer:** install bundled virtual audio driver ([b7a97cb](https://github.com/Floopydisk/soundmaster/commit/b7a97cbde1bf0ac3fa7df87dce2acaa5c9c8502c))
* **limiter:** implement real-time brickwall peak limiter ([5b7c046](https://github.com/Floopydisk/soundmaster/commit/5b7c04636febd1f54b525cd020bc1410a16e1358))
* **linux:** add installation and uninstallation scripts, service unit, and desktop entry for SoundMaster ([c4928bd](https://github.com/Floopydisk/soundmaster/commit/c4928bd3bdd7d47ab1b3ab89f89778146b6f47e5))
* **linux:** enhance PipeWire backend with device access diagnostics and calibration input handling ([240f387](https://github.com/Floopydisk/soundmaster/commit/240f3875ca851c7c5a234abb0cd45d7d6acba18b))
* **profile:** add auto-sync and calibrated latency fields to output bus profile ([70f864c](https://github.com/Floopydisk/soundmaster/commit/70f864c4c9c0796bd518e365c59daf013aba2094))
* **profile:** add calibrated latencies for devices and persistence methods ([6b82ed7](https://github.com/Floopydisk/soundmaster/commit/6b82ed7b6305d66ab765fc72d5935a1e0d2edbd5))
* **scripts:** add Linux soak test runner for SoundMaster with telemetry reporting ([a2b4a0e](https://github.com/Floopydisk/soundmaster/commit/a2b4a0e809954f5b4ed025c45159cc3c563f2d56))
* **spectrum:** add audio waveform and log-frequency spectrum analysis ([5b7c046](https://github.com/Floopydisk/soundmaster/commit/5b7c04636febd1f54b525cd020bc1410a16e1358))
* **traits:** include virtual sink status and permission warning in engine status ([6b82ed7](https://github.com/Floopydisk/soundmaster/commit/6b82ed7b6305d66ab765fc72d5935a1e0d2edbd5))
* **traits:** introduce OutputTimingSnapshot for latency measurement and telemetry ([70f864c](https://github.com/Floopydisk/soundmaster/commit/70f864c4c9c0796bd518e365c59daf013aba2094))
* **ui-desktop:** integrate engine status and enhance UI layout ([a5c12ac](https://github.com/Floopydisk/soundmaster/commit/a5c12acdc64cd4ed2bed4a3a7ba98bfcc9562365))
* **ui:** add exclusive mode and delay controls ([b830538](https://github.com/Floopydisk/soundmaster/commit/b83053802201b4459b77a4bc77e4581d6c243f86))
* **ui:** add separate clock and latency toggles ([b6c0bca](https://github.com/Floopydisk/soundmaster/commit/b6c0bca20f33c18a688be834f413abfe33a3681f))
* **ui:** connect latency alignment controls ([9b8587b](https://github.com/Floopydisk/soundmaster/commit/9b8587b710f13056c083f64f60a40dedc05c0eb4))
* **ui:** display dynamic app version ([f960cdb](https://github.com/Floopydisk/soundmaster/commit/f960cdb6a5b4fc9401209fca98142992e5639b3c))
* **ui:** enhance dashboard and devices views with system default terminology and new properties for calibration input ([79c99f4](https://github.com/Floopydisk/soundmaster/commit/79c99f4f82325717a1152fc30bef2924d0dbdd09))
* **ui:** enhance input device handling and system tray integration ([6b82ed7](https://github.com/Floopydisk/soundmaster/commit/6b82ed7b6305d66ab765fc72d5935a1e0d2edbd5))
* **ui:** expose exclusive mode in bus data ([c9f27a0](https://github.com/Floopydisk/soundmaster/commit/c9f27a0553ad41421a4d0a84f45532b379b224b3))
* **ui:** expose latency alignment in bus data ([e059a59](https://github.com/Floopydisk/soundmaster/commit/e059a5956be21fc32af5132d96a2948d2e2dc15e))
* **ui:** support native minimize and tray restore ([0e44109](https://github.com/Floopydisk/soundmaster/commit/0e44109de226b96ca0d5342aa9f2bfb37a2b9e92))
* **ui:** support signed output delay ([182b871](https://github.com/Floopydisk/soundmaster/commit/182b871439c183626c15c3a33fbe8fc863c61d1a))
* **ui:** wire auto-align telemetry and callback ([e6e29e2](https://github.com/Floopydisk/soundmaster/commit/e6e29e26f3ed26d172d1c53706ecab6d6442bbe0))
* **ui:** wire exclusive mode and signed delay controls ([00b54b7](https://github.com/Floopydisk/soundmaster/commit/00b54b77843ac64eccdc66f8cdc8b1d1e7333c15))
* **ui:** wire exclusive mode callback ([6ebaba7](https://github.com/Floopydisk/soundmaster/commit/6ebaba7db79968724fd8e7a69cf2ff871f634559))
* **ui:** wire minimize action and app version ([ab55eac](https://github.com/Floopydisk/soundmaster/commit/ab55eacc24501e5c3350ee807cb2e9ade45a471b))
* **uninstaller:** remove bundled audio driver ([f68d83b](https://github.com/Floopydisk/soundmaster/commit/f68d83b43a86d1515e67116bc1036e2d98cf4249))
* **visualizer:** implement lock-free audio waveform and FFT spectrum snapshot ([70f864c](https://github.com/Floopydisk/soundmaster/commit/70f864c4c9c0796bd518e365c59daf013aba2094))
* **wasapi:** add input enumeration and calibration recording functionality ([3777ef4](https://github.com/Floopydisk/soundmaster/commit/3777ef4ef3be43b4073eb8720457bda508890aee))
* **wasapi:** enhance output stream with timing telemetry and sample format handling ([205debe](https://github.com/Floopydisk/soundmaster/commit/205debeae538a11b94d7f13a23074c847ba32f4d))
* **windows:** add SoundMaster installer ([59635d0](https://github.com/Floopydisk/soundmaster/commit/59635d0afb573fd0456ea81ea9d74e694fe62518))
* **windows:** add uninstaller script ([6cf5d13](https://github.com/Floopydisk/soundmaster/commit/6cf5d1379e3aab19d27ceadd6518f1335430b7b4))
* **windows:** prioritize bundled MTT virtual audio driver ([6294592](https://github.com/Floopydisk/soundmaster/commit/6294592a8ae9ff30e4829621a8c5fd57667d00db))
* **windows:** recognize MTT virtual audio endpoints ([80faee6](https://github.com/Floopydisk/soundmaster/commit/80faee6260606d69d9f147e4ef7ca8863ffebaf9))


### Bug Fixes

* **audio:** clamp virtual capture channel counts ([79edd0f](https://github.com/Floopydisk/soundmaster/commit/79edd0f221f064a743aa9e252f19218ca5684b21))
* **build:** improve ISCC path handling in CI workflows ([6d87eb9](https://github.com/Floopydisk/soundmaster/commit/6d87eb925c9f7f37b75fbb2605060d4aa813a9ff))
* **daemon:** use raw latency for calibration baseline ([e91075c](https://github.com/Floopydisk/soundmaster/commit/e91075cf97303bc7edd89353dc5a43dd3501152c))
* **linux:** update PipeWire bindings ([f9c4552](https://github.com/Floopydisk/soundmaster/commit/f9c45529961e31f14c05f9ce349366c64c010540))
* **sync:** avoid double-counting endpoint latency ([a8682b3](https://github.com/Floopydisk/soundmaster/commit/a8682b3d9d0709678305865057624a6d297e00fa))
* **ui:** show alignment telemetry for enabled buses ([a53bea1](https://github.com/Floopydisk/soundmaster/commit/a53bea12b437bf27ad3bc21d235c674439e10fe2))
* **windows:** reduce shared-mode startup prefill ([17e3910](https://github.com/Floopydisk/soundmaster/commit/17e39108196440408808a23d9e4178dbe8c1db78))
* **workflows:** update release triggers and improve concurrency handling ([c917125](https://github.com/Floopydisk/soundmaster/commit/c9171252712ad4f933105e00a5b0a1fd1a9cdc45))


### Code Refactoring

* **engine:** simplify timing snapshot ([151e495](https://github.com/Floopydisk/soundmaster/commit/151e495bc1d60a60d8cfcbda7bf515d59aac6686))


### Build & Packaging

* **daemon:** add Windows service dependencies ([f64a311](https://github.com/Floopydisk/soundmaster/commit/f64a311e2628c81622c7b7fdfb08b22bce180e55))
* **driver:** add release signing and attestation workflow ([fa9642a](https://github.com/Floopydisk/soundmaster/commit/fa9642ab0c559b8750373ee494c058a4652fea8b))
* **driver:** add signed MTT audio driver INF ([d156ca8](https://github.com/Floopydisk/soundmaster/commit/d156ca8c999acb2011d20d50ef4fdc2a793f7618))
* **driver:** bundle signed MTT audio driver binary ([bae9b4e](https://github.com/Floopydisk/soundmaster/commit/bae9b4e677cbff392e1d6bf9d42ded8d522f1a9d))
* **driver:** bundle signed MTT driver catalog ([edbef42](https://github.com/Floopydisk/soundmaster/commit/edbef42d9502735426dc8073626f8684a7a580b7))
* **driver:** package attestation submissions ([19c05ce](https://github.com/Floopydisk/soundmaster/commit/19c05ce2895f0ddcab3e0d38c965881b742abf51))
* enable Windows window APIs and raw window handles ([666f0b9](https://github.com/Floopydisk/soundmaster/commit/666f0b995257bf461936115ddb2fdc07ef10f1bb))
* **installer:** include signed virtual audio driver ([c65216f](https://github.com/Floopydisk/soundmaster/commit/c65216f777457e80076d6f5717371e974f256ff0))
* **release:** add version bump script ([07e6a83](https://github.com/Floopydisk/soundmaster/commit/07e6a8344cbdc2eef43c4bbf94dde6b70d469079))
* **release:** configure release-please ([ca6e63b](https://github.com/Floopydisk/soundmaster/commit/ca6e63bed9694ab4fccef96da32a5335e8847037))
* **release:** initialize release version manifest ([0836238](https://github.com/Floopydisk/soundmaster/commit/08362386f7d61c948e7335998d2e1bc94d2b4e6c))
* tune Windows debug profiles and Win32 features ([eb95bea](https://github.com/Floopydisk/soundmaster/commit/eb95bea43d535ac273adb9fd24f908121ac5a376))
* **ui:** add raw window handle dependencies ([acc0ce4](https://github.com/Floopydisk/soundmaster/commit/acc0ce49c89dacd0348d988819adda6516a965ec))
* **windows:** add Inno Setup installer ([4aee660](https://github.com/Floopydisk/soundmaster/commit/4aee660cfe2a4edf4e70aaa562f966a561afa9df))
* **windows:** add WiX MSI package ([9ac1661](https://github.com/Floopydisk/soundmaster/commit/9ac1661789b72fbc90e75bfceba329f6457e700c))


### CI/CD

* add cross-platform validation workflow ([3feb9f7](https://github.com/Floopydisk/soundmaster/commit/3feb9f7db51fb066471e3bf5190296ac8518057e))
* dispatch release build automatically ([272a92a](https://github.com/Floopydisk/soundmaster/commit/272a92a3ad4dd8637d9d7677ede30d9f0dc793d3))
* dispatch release build automatically ([29c1b75](https://github.com/Floopydisk/soundmaster/commit/29c1b75703970afd630b857ac83a548f9ef2fb2a))
* **release:** automate release PR management ([9aefdfa](https://github.com/Floopydisk/soundmaster/commit/9aefdfa4a0e1e9f3e189b8ce47291b6c0f359cc4))
* **release:** build and publish platform assets ([25d4846](https://github.com/Floopydisk/soundmaster/commit/25d484638a4e5dba31fedc73a4cb876086ee8922))


### Documentation

* add project changelog ([43455fb](https://github.com/Floopydisk/soundmaster/commit/43455fbda9e7394619b0e3b9df60a3607541cc00))
* **windows:** document bundled signed audio driver ([3c1631c](https://github.com/Floopydisk/soundmaster/commit/3c1631cfa56e3dcb1f6c4488db54ea9e329b6f8b))
* **windows:** document signing and installer workflows ([653ceb5](https://github.com/Floopydisk/soundmaster/commit/653ceb50abfd89eb3b1c51b7d3122847fac72434))
* **windows:** fix virtual endpoint documentation lint ([529bf5b](https://github.com/Floopydisk/soundmaster/commit/529bf5b1ff5b7e79246714a4ba05efbff1df9078))

## [Unreleased]

### Added
- Native Windows frameless window minimize support (`WS_MINIMIZEBOX` + `ShowWindow(SW_MINIMIZE)`) and tray left-click restore.
- Bundled signed kernel-level Virtual Audio Driver integration (`drivers/mit-signed-vad`, `Virtual Audio Driver by MTT`) across WASAPI device classification, priority endpoint selection, driver scripts, and Windows installers.
- Automated GitHub Actions CI/CD workflows for formatting, Clippy, unit/integration tests, driver verification, cross-platform builds, SemVer release-please automation, and GitHub Releases.

## [0.1.0] - 2026-12-05

### Added
- Initial SoundMaster Virtual Audio Router, multi-bus mixer, 5-band parametric EQ, Linkwitz-Riley crossovers, latency alignment, and clock-drift compensation engine.
