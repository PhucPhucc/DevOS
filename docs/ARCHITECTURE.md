# Architecture
## Boundaries
The React renderer uses typed Tauri invokes to call Rust handlers. Rust handlers serve Settings, Workspace, Editor, System, Listeners, Owned Services, opt-in Containers, Linux inventory, and Profiles. They use local OS adapters, `ServiceSupervisor`, the local Docker Unix-socket client, and SQLx repositories. Rust owns validation, authorization, process supervision, and persistence. The renderer owns presentation and the IPC client. The native app serves its bundled assets through Tauri's application protocol.

```
src/
  app/                 # workbench shell, router, contextual toolbar, status bar, command palette
  components/ui/       # shared renderToStaticMarkup-compatible UI primitives
  features/            # overview, workspace, services, system, containers, linux, profiles, and settings views
  ipc/                 # typed Tauri invoke clients and error normalization
  styles/              # bundled Tailwind CSS v4 tokens and workbench styles
src-tauri/
  src/
    lib.rs             # crate root
    main.rs            # app entrypoint, Git worker dispatch, and per-run service shim dispatch
    commands.rs        # IPC error codes, webview label check, and Settings/System/Listener/Editor handlers
    commands/          # Workspace, Owned Services, Containers, Linux, and Profiles command handlers
    containers/        # opt-in bounded HTTP/1.1 Docker Unix-socket (Linux) and named-pipe (Windows) client, lifecycle actions, and streaming logs
    editor.rs          # Linux GIO DesktopAppInfo discovery and folder launch (+ editor/windows.rs shell-free .exe adapter)
    git_status/        # Landlock-confined (Linux) and Job-Object-confined (Windows) Gitoxide status worker
    listeners.rs       # /proc/net socket tables and /proc/<pid>/fd attribution (+ listeners/windows.rs IP Helper & TokenUser SID adapter)
    linux/             # OS, packages, systemd, and dotfile preview, backup and restore (+ windows.rs + windows/{os,packages,units,registry}.rs read-only Windows OS/Registry/SCM & visibility adapters)
    metrics.rs         # /proc and /sys host telemetry, GPU, and processes (+ metrics/windows.rs + windows/{storage,disk_io,network,gpu,processes,process_signal}.rs Win32/DXGI/PDH adapters)
    repositories/      # SQLite settings (POSIX 0700/0600 & Windows Protected Owner-Only DACL), project registry (`root.rs` / `root_windows.rs`), services (`win_trust.rs`), profiles
    services/          # ServiceSupervisor, per-run subreaper shim, bounded logs, loopback health probes (+ windows.rs Job-Object/IOCP supervisor, shim_windows.rs, health_windows_tls.rs)
    webview.rs         # navigation policy, hidden-start reveal, DWMWA_CLOAKED/IsIconic Windows visibility sync, and close-confirmation flow
    windows_dialogs.rs # Windows IFileOpenDialog folder picker and plain-text TaskDialogIndirect confirmation
  capabilities/        # explicit 52-command allowlist for the local main webview
  migrations/          # embedded SQLx migration files (0001..0009)
  tauri.windows.conf.json # Windows-only production CSP (`http://ipc.localhost`), icon, and currentUser NSIS bundle config
  tests/               # IPC capability, cross-platform Git worker, and Linux service-shim integration tests
tests/                 # Bun scaffold policy, IPC normalization, and workbench UI tests
docs/
```
## Decisions
Use SQLx SQLite with transactions, foreign keys and versioned migrations. Use Tokio-compatible async operations and move blocking filesystem and command work off UI and async worker paths. Use bounded concurrency, deadlines and cancellation. Workspace Git status uses Gitoxide in a Landlock-confined worker. Host metrics and sockets use `/proc` and `/sys` via `rustix` and `libc`. Desktop handoff, native confirmations and loopback HTTPS TLS use GTK/GIO. Docker inventory uses a bounded HTTP/1.1 client over `tokio::net::UnixStream`. Phase 5 systemd inventory uses `zbus` with its Tokio feature over fixed local Unix sockets. Introduce portable-pty/xterm only after owned service lifecycle is reliable. Add adapter boundaries where concrete integrations and fixtures need them.

Dotfile confirmations hold the shared modal lock while GTK is open. An approved write keeps a separate operation slot through filesystem and SQLite work. Once DevOS commits to closing, it blocks pending renames and waits up to two seconds for the current write to finish. A rename already in progress is atomic. An interrupted backup can leave private staging or an unindexed archive, and an interrupted restore can leave the displaced file in private staging alongside its durable safety backup.
## IPC contract

The build manifest declares 52 application commands across Settings (3), Workspace (5), Editor (4), System (4), Listeners (3), Owned Services (11), Containers (4), Linux (9), Profiles (8), and desktop visibility (1). Tauri grants them to the local `main` webview (`core:event:*` and `core:window:*` stay disabled), and the Rust handlers validate its label and the entire request object. `watch_window_visibility({ onChange })` accepts a typed Tauri channel for a boolean desktop polling hint. The app rejects unknown request fields.

- `get_capabilities({})`, `get_settings({})`, and `update_settings({ motionPreference?, dockerEnabled?, monitoringMode?, monitoringIntervalMs? })` manage settings-storage readiness and the persisted `motionPreference` (`system` | `reduced`) and `dockerEnabled` (`false` by default) settings alongside the monitoring mode and interval.
- `register_project`, `list_projects`, `reverify_project`, `remove_project`, and `get_git_status` manage registered project roots and Landlock-confined Git status; `list_editor_apps`, `open_editor_once`, `open_editor_and_remember`, and `open_saved_editor` handle GIO folder launch. See [Workspace](modules/02-workspace.md#native-contract).
- `get_system_snapshot({})` returns independently typed CPU, RAM, swap, load average, local storage capacity, whole-disk I/O, non-loopback network throughput and validated interface details, and hardware thermal readings with a UTC sample timestamp. GPU and read-only process readings are optional and carry their own UTC timestamps. `set_system_monitoring({ gpuSelected })` and `set_system_monitoring({ processesSelected })` control GPU and process observation independently. `set_system_monitoring({ active })` controls the opted-in local continuous session and `read_system_monitor` reads its bounded history. `signal_system_process({ processId, action })` sends single-process `SIGTERM` (`terminate`) or `SIGKILL` (`kill`) to a verified same-UID non-protected user-space process via `PidFd` after native GTK confirmation, invoked from the **Processes** tab selection bar and context menu. See [System Monitor](modules/04-system.md#native-contract).
- `list_listeners({})`, `get_listener_counts({})`, and `get_listener_processes({})` cover socket-table inventory and process attribution; `list_service_definitions`, `suggest_project_scripts`, `create_service_definition`, `update_service_definition`, `approve_service_definition`, `delete_service_definition`, `start_service`, `stop_service`, `force_stop_service`, `list_service_runs`, and `get_service_run_logs` manage owned service definitions, lifecycle, health, and bounded logs. See [Localhost & Services](modules/03-services.md#native-contract).
- `list_containers({})`, `get_container_details({ containerId })`, `container_action({ containerId, action })`, and `get_container_logs({ containerId, sessionId?, afterSequence?, beforeSequence?, limit? })` manage opt-in local Docker socket inventory, label-only Compose grouping, secret-free inspection, natively confirmed container `start`/`stop`/`restart`, and bounded `1 MiB`/container cursor-polled logs. See [Container Manager](modules/05-containers.md#native-contract).
- `get_os_info({})` reads local OS identity (`platform: "linux" | "windows"`, distribution/edition, kernel/OS build, architecture, and optional Windows `windowsEnvironment` flags). `list_packages({})` samples the installed native/Flatpak inventories on Linux or three read-only Registry `Uninstall` hives (`windowsSources`) on Windows independently. `list_units({ scope })` reads runtime and unit file states from the selected systemd manager on Linux or read-only Windows SCM services and startup configuration on Windows. `user_unit_action({ unitName, action })` confirms user service actions in GTK on Linux and observes their systemd job results (returning truthful `UNAVAILABLE` on Windows because SCM services are read-only). See [Linux Control Center](modules/06-linux.md#native-contract).
- `preview_config_change({ target })`, `create_config_backup({ target, expectedSha256 })` and `list_config_backups({})` cover allowlisted dotfile preview, confirmed private backup and backup history. `preview_config_restore({ backupId })` and `restore_config_backup({ backupId, expectedRevision })` compare and restore a verified backup to its allowlisted original path. [Dotfile contract](modules/06-linux.md#native-contract)

- Profile CRUD, preview, run, cancellation and result polling use typed IPC. A Rust worker owns one sequential run independently of the renderer. [Automation & Profiles](modules/07-automation.md#native-contract)

```ts
type MotionPreference = 'system' | 'reduced';
type MonitoringMode = 'adaptive' | 'continuous';
type MonitoringInterval = 1_000 | 2_000 | 5_000 | 10_000;

type SettingsDto = {
  motionPreference: MotionPreference;
  dockerEnabled: boolean;
  monitoringMode: MonitoringMode;
  monitoringIntervalMs: MonitoringInterval;
  updatedAt: string | null;
};

type CapabilityDto = { id: 'settingsStorage' } & (
  | { status: 'available'; reason: null }
  | { status: 'denied'; reason: 'permissionDenied' }
  | { status: 'unavailable'; reason: 'initializing' | 'storageUnavailable' }
);

type ErrorCode =
  | 'INVALID_INPUT'
  | 'PERMISSION_DENIED'
  | 'TIMEOUT'
  | 'UNAVAILABLE'
  | 'INTERNAL'
  | 'PROJECT_NOT_FOUND'
  | 'PROJECT_ROOT_MISSING'
  | 'PROJECT_ROOT_CHANGED'
  | 'UNSUPPORTED_PATH'
  | 'EDITOR_APP_UNAVAILABLE'
  | 'EDITOR_LAUNCH_FAILED'
  | 'SERVICE_NOT_FOUND'
  | 'SERVICE_NAME_CONFLICT'
  | 'EXECUTABLE_NOT_FOUND'
  | 'CWD_UNAVAILABLE'
  | 'INVALID_HEALTH_URL'
  | 'MANIFEST_UNAVAILABLE'
  | 'SERVICE_NOT_APPROVED'
  | 'SERVICE_ALREADY_RUNNING'
  | 'SERVICE_NOT_RUNNING'
  | 'SERVICE_RUN_NOT_FOUND'
  | 'SERVICE_RUNNING'
  | 'SERVICE_SPAWN_FAILED'
  | 'SERVICE_STOP_FAILED'
  | 'FORCE_STOP_NOT_READY'
  | 'DOCKER_DISABLED'
  | 'DOCKER_UNAVAILABLE'
  | 'CONTAINER_NOT_FOUND'
  | 'CONTAINER_ACTION_FAILED'
  | 'PROFILE_NOT_FOUND'
  | 'PROFILE_NAME_CONFLICT'
  | 'PROFILE_CHANGED'
  | 'PROFILE_NOT_RUNNABLE'
  | 'PROFILE_BUSY'
  | 'PROFILE_RUN_NOT_FOUND'
  | 'PROFILE_TARGET_IN_USE';

type IpcError = {
  code: ErrorCode;
  message: string;
  retryable: boolean;
};
```

`updatedAt` is a UTC ISO 8601 timestamp on saved values. The renderer normalizes unexpected transport rejections to a safe `INTERNAL` error. Production loads `tauri://localhost` on Linux (permitting only `connect-src ipc:`) and `http://tauri.localhost` on Windows (merging `tauri.windows.conf.json` to permit `connect-src ipc: http://ipc.localhost;`). Development uses the exact loopback Vite origin (`http://127.0.0.1:1420`) with its own CSP. The native navigation policy also rejects new windows. On Windows 11 x64 (Phases 8–14), all 52 declared commands and 36 `ErrorCode`s remain validated and typed with full native Win32 parity across Settings, Workspace, confined Git status, shell-free Editor launch, core host telemetry, IPv4/IPv6 listeners, demand-gated GPU and Processes + confirmed same-user signaling, opt-in Docker Desktop named-pipe Containers, shell-free Job-Object Owned Services + SChannel HTTPS health checks, Owned Services Automation & Profiles, and the adaptive **Windows** (`Ctrl+6`) Host Control Center (OS identity, Developer environment, Registry `Uninstall` packages, read-only SCM services, and read-only portable dotfile backup metadata), while remaining Linux-specific or unprivileged-unavailable domains (`loadAverage`, hardware `thermals`, Windows SCM service mutations, `systemd --user` execution, and Linux dotfile preview/backup/restore) return truthful `unavailable` DTOs or typed `UNAVAILABLE` errors rather than mock metrics. See [Native Windows Preview](modules/09-windows.md).

Owned-service logs use the typed `get_service_run_logs` request/response cursor contract (`serviceId`, `runId`, `sequence`, `timestamp`, `stream`, bounded plain-text entries, and `afterSequence` / `beforeSequence` reconciliation), keeping `core:event:*` disabled on the `main` webview.
## State
TanStack Query caches IPC reads and runs local IPC even when browser network status is offline. After a save, the committed value updates the cache and the settings query is invalidated. A failed save leaves the last confirmed value visible and in effect. React owns transient shell state. The Rust `ServiceSupervisor` owns live service runs and bounded in-memory log buffers.
## Testing
Rust integration suites exercise the generated capability and 52-command IPC contract over isolated SQLite files and Tauri's mock runtime (`settings_ipc.rs`), Landlock-confined Git status workers (`git_status.rs`), and real `--devos-service-shim` subprocess supervision (`service_shim.rs`), alongside crate unit tests and Bun scaffold, IPC, and UI suites (`tests/`). Desktop smoke tests use temporary XDG directories. See the [Foundation release gate](modules/00-foundation.md) for the verified runtime and compositor results.
