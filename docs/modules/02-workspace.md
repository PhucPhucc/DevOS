# Workspace Manager

Phase 1 implements the Workspace registry and Git status through checkpoint 2. Editor launch is the next checkpoint.

## Scope
Phase 1 covers manual registration, manifest detection, Git status, and editor launch. Bounded discovery and favorites are deferred.
Phase 1 deliberately rejects project roots whose paths are not valid UTF-8.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
- `register_project({})` opens a native local folder chooser. It returns `registered` or `alreadyRegistered` with the project, or `cancelled`.
- `list_projects({})` returns `{ projects }` in registration order, with UUID as the tie-breaker. The project DTO includes `id`, `canonicalPath`, `name`, `createdAt`, `rootState` and `manifests`. A null `manifests` means inspection was unavailable.
- `remove_project({ projectId })` takes a UUID. It opens a native confirmation for the exact registered path and returns `removed` or `cancelled`.
- `get_git_status({ projectId })` takes a registered UUID and samples only when the user selects **Check Git status** or **Refresh Git status**. The response includes UTC `sampledAt`. An available sample contains `branch`, `detached`, `unborn`, local `ahead` and `behind`, and the `staged`, `unstaged`, `untracked`, and `conflicted` counts. Conflicts count once per path. Unknown divergence is null. An unavailable sample has a reason and omits counters.

The registry extends the shared error envelope with `PROJECT_NOT_FOUND`, `PROJECT_ROOT_MISSING`, `PROJECT_ROOT_CHANGED`, and `UNSUPPORTED_PATH`. Rust opens the local root with a no-symlink policy and checks persisted directory identity before probing direct regular-file entries named `Cargo.toml`, `package.json`, `pyproject.toml`, or `go.mod`. It rejects the filesystem root. The app uses GTK for both native dialogs through the existing desktop runtime.

## Git status safety

DevOS launches a worker mode of its own executable with a fixed argument and an empty environment. The worker closes extra inherited descriptors, applies confinement, and changes into the verified project directory by handle before reading the repository through Gitoxide. The Linux Landlock policy requires ABI 3 or later and grants read access to the selected root while denying filesystem writes and execution. The parent accepts at most 4 KiB of JSON, discards stderr, and ends the worker on timeout or overflow. The worker has a five-second deadline and a 512 MiB address-space limit. If the worker or confinement cannot start, the sample reports `engineUnavailable`. Git status works without the Git CLI.

Gitoxide opens the selected folder directly with isolated config. It disables includes, system and user configuration, environment configuration, and Git binary lookup. Repository sections are excluded from the filter pipeline. The adapter does not call hooks, fsmonitor, credential, external diff, or transport APIs. It checks repository ownership without a `safe.directory` override. For divergence it reads only the branch's local tracking configuration and walks local refs, with a limit of 8,192 commits per side. Shallow history, unresolved tracking refs, and history exceeding that limit yield null divergence. The worker rejects detected Git metadata redirection and an index that tracks a `.env` or `.env.*` path before comparing file contents.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
No execution during discovery; path deduplication; non-Git and missing editor handled; unregister preserves files. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Checkpoint 1 verification

- Rust formatting, Clippy, and 18 tests passed. The tests cover the Phase 0 database upgrade, migration rollback, registry persistence, concurrent deduplication, manifest symlinks, unsupported paths, missing and replaced roots, denied access, and the local IPC capability.
- Bun lint, type checking, 12 tests, and the frontend build passed. Four Workspace tests cover the empty state, registered list, failed list with retry, and retaining a row until native removal is confirmed. Tauri built the optimized Fedora x86_64 executable.
- On Fedora 44 in nested Niri 26.04 Wayland, the optimized build passed native selection and cancellation, manifest detection, duplicate selection, restart persistence, denied-folder feedback, and native removal confirmation. The fixture manifest remained on disk. The smoke test used isolated app data and `WEBKIT_DISABLE_DMABUF_RENDERER=1`.
- One follow-up launch on the same compositor used the default renderer with the override unset. The first capture, requested 7 ms after DOM readiness, showed a blank webview. The next two captures showed Foundation, and keyboard navigation opened the Workspace empty state.

## Checkpoint 2 verification

- Rust formatting, Clippy with warnings denied, and 28 Rust tests passed. Fixtures covered clean, dirty, detached, unborn, conflicted and non-Git folders, local divergence, denied access, an empty `PATH`, the fsmonitor marker, filters and config includes, malicious filenames, tracked environment files, and high-volume status output. The supervisor tests cover timeout, a missing worker, output overflow, and Landlock denial of outside reads, in-root writes, and execution.
- Bun lint, type checking, 14 tests, and the frontend build passed. The optimized build passed an end-to-end smoke test on Fedora 44 in nested Niri 26.04 Wayland with the default renderer. The test registered a Git and non-Git folder, checked clean counts and UTC sample time, refreshed after a change, and confirmed the non-Git unavailable state.

## Out of scope
Git writes, secret editor. Do not implement later-phase behavior without approval.
