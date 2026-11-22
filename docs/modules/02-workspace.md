# Workspace Manager

Phase 1 checkpoint 1 implements the Workspace registry. Git status and editor launch are the next checkpoints.

## Scope
Phase 1 covers manual registration, manifest detection, Git status, and editor launch. Bounded discovery and favorites are deferred.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
- `register_project({})` opens a native local folder chooser. It returns `registered` or `alreadyRegistered` with the project, or `cancelled`.
- `list_projects({})` returns `{ projects }` in registration order, with UUID as the tie-breaker. The project DTO includes `id`, `canonicalPath`, `name`, `createdAt`, `rootState` and `manifests`. A null `manifests` means inspection was unavailable.
- `remove_project({ projectId })` takes a UUID. It opens a native confirmation for the exact registered path and returns `removed` or `cancelled`.

The registry extends the shared error envelope with `PROJECT_NOT_FOUND`, `PROJECT_ROOT_MISSING`, `PROJECT_ROOT_CHANGED`, and `UNSUPPORTED_PATH`. Rust opens the local root with a no-symlink policy and checks persisted directory identity before probing direct regular-file entries named `Cargo.toml`, `package.json`, `pyproject.toml`, or `go.mod`. It rejects the filesystem root and non-UTF-8 project paths. The app uses GTK for both native dialogs through the existing desktop runtime.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
No execution during discovery; path deduplication; non-Git and missing editor handled; unregister preserves files. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Checkpoint 1 verification

- Rust formatting, Clippy, and 18 tests passed. The tests cover the Phase 0 database upgrade, migration rollback, registry persistence, concurrent deduplication, manifest symlinks, unsupported paths, missing and replaced roots, denied access, and the local IPC capability.
- Bun lint, type checking, 12 tests, and the frontend build passed. Four Workspace tests cover the empty state, registered list, failed list with retry, and retaining a row until native removal is confirmed. Tauri built the optimized Fedora x86_64 executable.
- On Fedora 44 in nested Niri 26.04 Wayland, the optimized build passed native selection and cancellation, manifest detection, duplicate selection, restart persistence, denied-folder feedback, and native removal confirmation. The fixture manifest remained on disk. The smoke test used isolated app data and `WEBKIT_DISABLE_DMABUF_RENDERER=1`.
- One follow-up launch on the same compositor used the default renderer with the override unset. The first capture, requested 7 ms after DOM readiness, showed a blank webview. The next two captures showed Foundation, and keyboard navigation opened the Workspace empty state.

## Out of scope
Git writes, secret editor. Do not implement later-phase behavior without approval.
