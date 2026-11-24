# Architecture
## Boundaries
The React renderer uses typed Tauri invokes to call Rust handlers. Phase 0 handlers read capability state and use the SQLx settings repository. Rust owns validation, authorization, and persistence. The renderer owns presentation and the IPC client. The native app serves its bundled assets through Tauri's application protocol.

```
src/                 # React app, Foundation and Settings, components, IPC client
src-tauri/
  src/
    main.rs          # starts the app and initializes native storage state
    commands.rs      # command handlers, DTOs and input validation
    webview.rs       # navigation policy and main webview setup
    repositories/    # SQLite settings and storage path checks
  capabilities/      # explicit grants for the local main webview
  migrations/         # embedded SQLx migration files
  tests/              # IPC and permission tests
docs/
```
## Decisions
Use SQLx SQLite with transactions, foreign keys and versioned migrations. Use Tokio-compatible async operations; move blocking filesystem and commands off UI/async worker paths. Use bounded concurrency, deadlines and cancellation. Workspace Git status uses Gitoxide in a Landlock-confined worker. Prefer sysinfo/procfs for metrics, Bollard for Docker, and zbus for D-Bus. Introduce portable-pty/xterm only after owned service lifecycle is reliable. Avoid plugin or adapter abstraction beyond concrete needs; trait boundaries for OS-dependent tests.
## IPC contract

The build manifest declares the Settings, Workspace, System, and Services commands. Tauri grants them to the local `main` webview, and the Rust handlers validate its label and the entire request object. The app uses request/response IPC and rejects unknown request fields. See [Workspace](modules/02-workspace.md#native-contract) for the registry and Git status contracts.

- `get_capabilities({})` returns a one-element tuple containing the readiness of settings storage. Distribution and desktop session hints are outside this contract.
- `get_settings({})` returns the effective motion preference. A fresh store returns `system` and a null `updatedAt`.
- `update_settings({ motionPreference })` accepts `system` or `reduced`. It returns the committed `SettingsDto` after the transaction completes.
- `get_system_snapshot({})` returns independently typed CPU and RAM readings with a UTC sample timestamp. See [System Monitor](modules/04-system.md#native-contract).
- `list_listeners({})` and `get_listener_counts({})` share bounded socket-table reads. `get_listener_processes({})` resolves process and registered-project attribution separately while Services is visible and focused. See [Localhost & Services](modules/03-services.md#native-contract).

```ts
type MotionPreference = 'system' | 'reduced';

type SettingsDto = {
  motionPreference: MotionPreference;
  updatedAt: string | null;
};

type CapabilityDto = { id: 'settingsStorage' } & (
  | { status: 'available'; reason: null }
  | { status: 'denied'; reason: 'permissionDenied' }
  | { status: 'unavailable'; reason: 'initializing' | 'storageUnavailable' }
);

type IpcError = {
  code: 'INVALID_INPUT' | 'PERMISSION_DENIED' | 'TIMEOUT' | 'UNAVAILABLE' | 'INTERNAL';
  message: string;
  retryable: boolean;
};
```

`updatedAt` is a UTC ISO 8601 timestamp on saved values. The renderer normalizes unexpected transport rejections to a safe `INTERNAL` error. Production loads `tauri://localhost` and permits only the `ipc:` scheme in `connect-src`. Development uses the exact loopback Vite origin with its own CSP. The native navigation policy also rejects new windows.

Owned-service logs use the typed `get_service_run_logs` request/response cursor contract (`serviceId`, `runId`, `sequence`, `timestamp`, `stream`, bounded plain-text entries, and `afterSequence` / `beforeSequence` reconciliation), keeping `core:event:*` disabled on the `main` webview.
## State
TanStack Query caches IPC reads and runs local IPC even when browser network status is offline. After a save, the committed value updates the cache and the settings query is invalidated. A failed save leaves the last confirmed value visible and in effect. React owns transient shell state. The Rust `ServiceSupervisor` owns live service runs and bounded in-memory log buffers.
## Testing
Phase 0 tests use isolated SQLite files and Tauri's mock runtime to exercise the generated capability and IPC contract. Desktop smoke tests use temporary XDG directories. See the [Foundation release gate](modules/00-foundation.md) for the verified runtime and compositor results.
