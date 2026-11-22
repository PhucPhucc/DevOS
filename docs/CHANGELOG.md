# Changelog
## Unreleased
### Added
- Initial product vision, requirements, architecture, design system, data model, roadmap, security and module specifications.
- Tauri desktop shell with Foundation and Settings, keyboard navigation, a `Ctrl+K` command palette, and a persisted motion preference.
- SQLx SQLite migration and owner-only settings storage. The default motion preference is returned on a fresh database without inserting a row.
- Three typed foundation IPC commands scoped to the local main webview, with separate development and production content security policies and native navigation checks.
### Status
- Phase 0 quality checks passed with 13 Rust tests and eight frontend tests. `bun run tauri build --no-bundle` produced the optimized Fedora x86_64 binary. See the [Foundation release gate](modules/00-foundation.md) for desktop verification.
- Verified the optimized binary on Niri Wayland with external networking isolated. Keyboard navigation, resize, settings persistence after restart, and denied storage passed. The release CSP blocked HTTP and WebSocket requests to the Vite-port canary. GNOME Wayland was not tested.
- Seven measured warm launches reached an interactive shell in 0.397–0.433 seconds on the reference machine, with a median of 0.408 seconds.
- Nested Niri captured a transient blank startup frame in three default-renderer launches. Two diagnostic launches with `WEBKIT_DISABLE_DMABUF_RENDERER=1` showed content in every capture. The override was scoped to the diagnostic runs.
