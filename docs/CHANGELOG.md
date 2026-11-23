# Changelog
## Unreleased
### Added
- Initial product vision, requirements, architecture, design system, data model, roadmap, security and module specifications.
- Tauri desktop shell with Foundation and Settings, keyboard navigation, a `Ctrl+K` command palette, and a persisted motion preference.
- SQLx SQLite migration and owner-only settings storage. The default motion preference is returned on a fresh database without inserting a row.
- Three typed foundation IPC commands scoped to the local main webview, with separate development and production content security policies and native navigation checks.
- Workspace registry with native folder selection, restart persistence, manifest-name detection, and target-specific unregister confirmation.
- On-demand Workspace Git status through a read-only, Landlock-confined Gitoxide worker.
- Open a verified project folder with an installed GIO application in the desktop session. The picker groups editors, folder handlers, and other applications, with a per-project choice and launch error feedback. Strict execution policy remains for Phase 3 services and Phase 6 automation.
- Visible Git status exclusions for tracked environment paths, with explicit unavailable reasons for gitfiles, indexed submodules, and alternate object stores.
- A read-only System screen with CPU and RAM samples, bounded SVG history, and typed unavailable and stale states. The local `main` webview receives one new application command, `get_system_snapshot`.
- A read-only Services screen with TCP listeners, bound UDP sockets, network-namespace scope, and separately sampled process attribution. The Overview counts IPC reads socket tables without scanning process descriptors.
- Services leads with registered project dev servers and adds exact-port search, collapsed ownership groups, and expandable technical details.
### Fixed
- Opening a project in its saved editor keeps the project row in place while GIO handles the launch.
- Starting DevOS with the window hidden and both backgrounds set to the canvas color removes the white startup frame observed on the active Niri session. A 2.5-second fallback reveals the window if the page load never finishes.
### Status
- One focused System profiling pass kept the two-second cadence. Across three real Niri repeats, focused CPU was 1.05% of one core at median including WebKit, with a 1.00–1.45% range. See [the System profiling results](modules/04-system.md#focused-webkit-profiling-pass).
- Phase 2 checkpoint 2b-2 verified live project-port grouping, exact-port search, and project-root removal on the active Fedora Niri session. See [Services redesign verification](modules/03-services.md#checkpoint-2b-2-verification).
- Phase 2 checkpoint 2b-1 verified the two- and five-second System cadences and zero reads while WebKit was hidden. The focused idle run used 1.65% of one core including WebKit, so the checkpoint stopped at the performance gate. See [System cadence measurements](modules/04-system.md#checkpoint-2b-1-verification).
- Phase 2 checkpoint 2 matched 63 sockets against `ss -ltnup` on the Fedora reference machine. Descriptor scans measured 14.35 ms wall and 14.19 ms CPU at p95. See [Services verification](modules/03-services.md#checkpoint-2-verification).
- Phase 2 checkpoint 1 passed 43 Rust tests, 23 Bun tests, and an optimized smoke test on the active Fedora Niri session. Sampling paused off-screen and the System card slots stayed fixed through a simulated RAM denial. See [System verification](modules/04-system.md#checkpoint-1-verification).
- Verified the GIO picker on the active Fedora Niri session with the VS Code RPM, IntelliJ IDEA, and Android Studio. See [GIO editor verification](modules/02-workspace.md#gio-editor-verification).
- Phase 1 release gate passed automated checks and optimized smoke tests with the installed VS Code 1.146.0 RPM native binary under nested Niri Wayland. The verification records terminal and desktop PATH behavior, the installed wrapper's permission refusal, and separate DMA-BUF startup diagnostics. See the [Phase 1 release gate](modules/02-workspace.md#phase-1-release-gate).
- Phase 1 checkpoint 3 passed 37 Rust tests, 14 Bun tests, and a Fedora Niri Wayland smoke test for confirmed editor launch, restart persistence, cancellation, and project replacement. See [Checkpoint 3 verification](modules/02-workspace.md#checkpoint-3-verification).
- Phase 1 checkpoint 2 passed 28 Rust tests, 14 Bun tests, and an optimized Fedora Niri Wayland smoke test. See the [Git status verification](modules/02-workspace.md#checkpoint-2-verification).
- Phase 1 checkpoint 1 passed the automated checks and a Fedora Niri Wayland smoke test for registry persistence, denied access, and unregistering without deleting project files. See the [Workspace verification](modules/02-workspace.md#checkpoint-1-verification).
- Phase 0 quality checks passed with 13 Rust tests and eight frontend tests. `bun run tauri build --no-bundle` produced the optimized Fedora x86_64 binary. See the [Foundation release gate](modules/00-foundation.md) for desktop verification.
- Verified the optimized binary on Niri Wayland with external networking isolated. Keyboard navigation, resize, settings persistence after restart, and denied storage passed. The release CSP blocked HTTP and WebSocket requests to the Vite-port canary. GNOME Wayland was not tested.
- Seven measured warm launches reached an interactive shell in 0.397–0.433 seconds on the reference machine, with a median of 0.408 seconds.
- Nested Niri captured a transient blank startup frame in three default-renderer launches. Two diagnostic launches with `WEBKIT_DISABLE_DMABUF_RENDERER=1` showed content in every capture. The override was scoped to the diagnostic runs.
