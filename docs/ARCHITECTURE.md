# Architecture
## Boundaries
React renderer -> typed Tauri invoke/events -> Rust command handlers -> domain services -> native adapters and repositories. No embedded HTTP server. Commands return serializable DTOs, never raw handles or database connections. Rust owns validation, persistence, process ownership and authorization. Frontend owns presentation only.

```
src/                 # React app, features, components, IPC client
src-tauri/
  src/
    commands/        # narrow IPC entry points
    domain/          # models, policies, errors
    services/        # orchestration
    adapters/        # git, procfs, docker, dbus, launcher
    repositories/    # SQLite access
    state.rs         # shared app state
  capabilities/     # window-scoped Tauri permissions
  migrations/
docs/
```
## Decisions
Use SQLx SQLite with transactions, foreign keys and versioned migrations. Use Tokio-compatible async operations; move blocking filesystem and commands off UI/async worker paths. Use bounded concurrency, deadlines and cancellation. Prefer Git CLI with argument arrays, sysinfo/procfs for metrics, Bollard for Docker, zbus for D-Bus. Introduce portable-pty/xterm only after owned service lifecycle is reliable. Avoid plugin or adapter abstraction beyond concrete needs; trait boundaries for OS-dependent tests.
## IPC contract
Suggested commands: `list_projects`, `register_project`, `remove_project`, `get_git_status`, `launch_editor`, `list_listeners`, `get_system_snapshot`, later `start_service`, `stop_service`, `get_service_state`. Use camelCase DTO fields, stable string IDs, explicit units and UTC timestamps. Error object: code, safe message, retryable; codes include INVALID_INPUT, NOT_FOUND, PERMISSION_DENIED, UNSUPPORTED, TIMEOUT, CONFLICT, INTERNAL. No secrets in errors. Native events carry service ID, run ID, sequence, timestamp and bounded payload. Reconcile state on reconnect; events are not authoritative storage.
## State
TanStack Query caches IPC reads; invalidate after successful writes. Zustand only for UI preferences and transient selection. Rust supervisor owns live processes. Persist settings and definitions, not stale live status as truth.
## Testing
Mock adapters in unit tests; temp directories and temporary SQLite for integration; fixture procfs and Git outputs; no actual package upgrades, kills or container deletion in automated tests.
