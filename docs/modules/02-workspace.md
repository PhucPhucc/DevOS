# Workspace Manager

Phase 1 implements the Workspace registry, Git status, and editor launch.

## Scope
Phase 1 covers manual registration, manifest detection, Git status, and editor launch. Bounded discovery and favorites are deferred.
Phase 1 deliberately rejects project roots whose paths are not valid UTF-8.

## UX
Workspace shows the registered-project count and **Register project** in the toolbar. The master list filters by name, canonical path, and manifest filename. Selecting a row by click or `↑`/`↓` updates the project inspector. The first matching project is selected by default. The inspector shows the folder state (`Folder available`, `Folder missing`, `Folder changed`, `Access denied`, or `Verification unavailable`) and full copyable path, editor controls, on-demand Git status, and the **Remove project** action. When `rootState` is `changed` and `canReverify` is `true` (an eligible legacy Btrfs project whose `root_identity` is null and whose `inode` and `birth_time` still match despite a changed `st_dev`), the inspector offers **Reverify folder**, preserving the project ID, saved editor, and linked services when reverified. When `rootState` is `changed` and `canReverify` is `false`, the inspector explains that the folder was replaced, moved, or uses a symbolic link without offering reverification.

## Native contract
- `register_project({})` opens a native local folder chooser. It returns `registered` or `alreadyRegistered` with the project, or `cancelled`.
- `list_projects({})` returns `{ projects }` in registration order, with UUID as the tie-breaker. The project DTO includes `id`, `canonicalPath`, `name`, `createdAt`, `rootState` (`available`, `missing`, `changed`, `denied`, or `unavailable`), `canReverify` (true only when `rootState` is `changed` for a legacy `root_identity IS NULL` Btrfs row whose `inode` and `birth_time` still match and only `st_dev` changed), and `manifests`. A null `manifests` means inspection was unavailable.
- `reverify_project({ projectId })` takes a registered project UUID (capability `allow-reverify-project`). Before opening the native GTK folder chooser, Rust validates `prepare_reverify` eligibility (rejecting ineligible rows with `INVALID_INPUT` and replaced/symlinked folders with `PROJECT_ROOT_CHANGED`). The modal GTK chooser defaults to Cancel with **Reverify** as the accept action; on acceptance, `commit_reverify` verifies the chosen path matches the exact registered `canonicalPath` (returning retryable `PROJECT_ROOT_CHANGED` naming the registered path on mismatch), re-opens it with `openat2` (`RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS`), re-checks `inode`, `birth_time`, and Btrfs identity eligibility, and executes an atomic conditional `UPDATE` matching `id`, `canonical_path`, `device`, `inode`, `birth_time`, and `root_identity IS NULL`. Concurrent changes yield retryable `UNAVAILABLE` without overwriting newer data; success updates `device` and `root_identity` in place while preserving `id`, `created_at`, saved editor, and linked service definitions/runs, and returns `reverified` with the updated project (`rootState: 'available'`, `canReverify: false`), or `cancelled`.
- `remove_project({ projectId })` takes a UUID. It opens a native confirmation for the exact registered path and returns `removed` or `cancelled`.
- `get_git_status({ projectId })` takes a registered UUID and samples only when the user selects **Check Git status** or **Refresh Git status**. The response includes UTC `sampledAt`. An available sample contains `branch`, `detached`, `unborn`, local `ahead` and `behind`, and the `staged`, `unstaged`, `untracked`, and `conflicted` counts. Conflicts count once per path. `excludedPaths` counts unique paths in the current index excluded from those counters. Unknown divergence is null. An unavailable sample has a reason and omits counters.
- `list_editor_apps({ projectId })` returns `{ apps, savedAppId }`. Each app includes its GIO desktop ID, display name, and picker group. The saved ID is null if there is no eligible match.
- `open_editor_once({ projectId, appId })` hands off the folder and leaves the saved preference unchanged.
- `open_editor_and_remember({ projectId, appId })` hands off the folder and saves the desktop ID for that project.
- `open_saved_editor({ projectId })` opens the saved app or returns `chooseApp` when no eligible saved app is available. GIO acceptance returns `requested`. A failed preference write after acceptance returns `preferenceNotSaved`. Invalid app membership and GIO errors use `EDITOR_APP_UNAVAILABLE` and `EDITOR_LAUNCH_FAILED` in the shared error envelope.

The registry extends the shared error envelope with `PROJECT_NOT_FOUND`, `PROJECT_ROOT_MISSING`, `PROJECT_ROOT_CHANGED`, and `UNSUPPORTED_PATH`. Rust opens the local root with a no-symlink policy (`openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS`), inspects the open directory descriptor with `fstatfs`, and checks persisted directory identity before probing direct regular-file entries named `Cargo.toml`, `package.json`, `pyproject.toml`, or `go.mod`. On Btrfs (`BTRFS_SUPER_MAGIC`), it queries the open descriptor via unprivileged ioctls (`BTRFS_IOC_FS_INFO` and `BTRFS_IOC_GET_SUBVOL_INFO`) to build `btrfs:v1:fsid=<32hex>:subvol=<treeid>:ino=<ino>:btime=<btime_or_none>`, returning `RootState::Unavailable` (`UNAVAILABLE` in IPC) rather than falling back to `(inode, birth_time)` alone if Btrfs metadata is unavailable. Non-Btrfs filesystems record `posix:v1:dev=<dev>:ino=<ino>:btime=<btime_or_none>`, and legacy rows (`root_identity IS NULL`) continue `(device, inode, birth_time)` checks without silent identity updates on read, list, editor launch, Git status, or service validation. It rejects the filesystem root. The app uses GTK for native dialogs through the existing desktop runtime.

## Git status safety

DevOS launches a worker mode of its own executable with a fixed argument and an empty environment. The worker closes extra inherited descriptors, applies confinement, and changes into the verified project directory by handle before reading the repository through Gitoxide. The Linux Landlock policy requires ABI 3 or later and grants read access to the selected root while denying filesystem writes and execution. The parent accepts at most 4 KiB of JSON, discards stderr, and ends the worker on timeout or overflow. The worker has a five-second deadline and a 512 MiB address-space limit. If the worker or confinement cannot start, the sample reports `engineUnavailable`. Git status works without the Git CLI.

Gitoxide opens the selected folder directly with isolated config. It disables includes, system and user configuration, environment configuration, and Git binary lookup. Repository sections are excluded from the filter pipeline. The adapter does not call hooks, fsmonitor, credential, external diff, or transport APIs. It checks repository ownership without a `safe.directory` override. For divergence it reads only the branch's local tracking configuration and walks local refs, with a limit of 8,192 commits per side. Shallow history, unresolved tracking refs, and history exceeding that limit yield null divergence.

Git status supports an in-root `.git` directory. A linked worktree, submodule checkout, or other root with a `.git` file reports `gitFile` without following the file. A superproject with a submodule in its index reports `submodulesUnsupported`. A configured alternate object store reports `externalObjectStore`. Indexed paths with a `.env` or `.env.*` component are excluded by literal pathspec before worktree comparison, and the UI shows the exclusion count.

## Editor launch

The row's quick-open button and the inspector's **Open in editor** button open the saved app or show a picker. **Change editor…** always shows the picker. **Open once** leaves the saved choice in place. **Always for this project** saves the choice. The picker shows **Editors**, **Folder handlers**, and **All applications**, in that order. Groups use GIO DesktopAppInfo categories, `inode/directory` registration, and visible apps with file or URI support respectively. An app appears once, in its first applicable group. An app in the fallback can accept files while offering limited support for folders.

Editor launches use the file-manager trust model. Rust verifies the registered directory's identity and app membership, and GIO receives one absolute local file with a GDK launch context. An option-like basename remains part of that absolute file argument. GIO handles desktop activation and uses the session's installed desktop entries. The UI reports a GIO error when returned. The strict execution policy applies to Phase 3 service launching and Phase 6 automation. See [Process management](../PROCESS_MANAGEMENT.md#opening-an-editor).

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
No execution during discovery; path deduplication; non-Git and missing editor handled; unregister preserves files. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Desktop workbench Slice 2 verification

The optimized Fedora 44 build passed a nested Niri Wayland smoke test at 1280×800, 900×600, and 640×460. The smallest viewport used an isolated test-process geometry override. The test used temporary folders, a real Git repository, a fixture GIO desktop entry, and an isolated Wayland clipboard. It verified exact canonical-path copying, cached Git results across selection changes, unavailable Git status, keyboard selection and focus return, the Command Palette handoff, and both saved-editor entry points.

The test supplied fixture choices to the native GTK dialogs. Cancelling the exact-target removal preserved the registry entry. Confirming it removed the entry and retained the project files. A moved folder showed **Folder missing** and disabled editor launch until restored. The remaining project was available after restart.

## Checkpoint 1 verification

- Rust formatting, Clippy, and 18 tests passed. The tests cover the Phase 0 database upgrade, migration rollback, registry persistence, concurrent deduplication, manifest symlinks, unsupported paths, missing and replaced roots, denied access, and the local IPC capability.
- Bun lint, type checking, 12 tests, and the frontend build passed. Four Workspace tests cover the empty state, registered list, failed list with retry, and retaining a row until native removal is confirmed. Tauri built the optimized Fedora x86_64 executable.
- On Fedora 44 in nested Niri 26.04 Wayland, the optimized build passed native selection and cancellation, manifest detection, duplicate selection, restart persistence, denied-folder feedback, and native removal confirmation. The fixture manifest remained on disk. The smoke test used isolated app data and `WEBKIT_DISABLE_DMABUF_RENDERER=1`.
- One follow-up launch on the same compositor used the default renderer with the override unset. The first capture, requested 7 ms after DOM readiness, showed a blank webview. The next two captures showed Foundation, and keyboard navigation opened the Workspace empty state.

## Checkpoint 2 verification

- Rust formatting, Clippy with warnings denied, and 28 Rust tests passed. Fixtures covered clean, dirty, detached, unborn, conflicted and non-Git folders, local divergence, denied access, an empty `PATH`, the fsmonitor marker, filters and config includes, malicious filenames, tracked environment files, and high-volume status output. The supervisor tests cover timeout, a missing worker, output overflow, and Landlock denial of outside reads, in-root writes, and execution.
- Bun lint, type checking, 14 tests, and the frontend build passed. The optimized build passed an end-to-end smoke test on Fedora 44 in nested Niri 26.04 Wayland with the default renderer. The test registered a Git and non-Git folder, checked clean counts and UTC sample time, refreshed after a change, and confirmed the non-Git unavailable state.

## Checkpoint 3 verification

- Rust formatting, Clippy with warnings denied, and 37 Rust tests passed. Fixtures covered linked worktrees, submodules, external gitfiles and alternates, tracked environment exclusions, project replacement, missing and non-executable editors, literal arguments, and rejected executable formats. Bun lint, type checking, 14 tests, and the frontend build passed.
- The optimized build passed a Fedora 44 smoke test in nested Niri 26.04 Wayland with the default renderer. A GTK fixture verified native profile creation and confirmation, its own process session, the exact working directory and arguments, and the scrubbed environment. The test also verified profile persistence after restart and that cancellation and project replacement during confirmation prevent a launch.
- One clean offline optimized build per revision on the same Fedora 44 host used `bun run tauri build --no-bundle` and separate Cargo target directories with cached dependencies. Phase 0 took 79.393 seconds and produced a 15,182,472-byte binary. Checkpoint 2 took 88.884 seconds and produced a 21,674,064-byte binary. Checkpoint 3 took 87.477 seconds and produced a 21,936,552-byte binary. These are single build measurements.

## Out of scope
Git writes, secret editor. Do not implement later-phase behavior without approval.

## Phase 1 release gate

- Rust formatting, Clippy with warnings denied, and 41 Rust tests passed. Bun lint, type checking, 15 tests, and the frontend build passed. `bun run tauri build --no-bundle` built the optimized Fedora x86_64 binary. The privilege probes observed `NoNewPrivs=0` in the editor child of an unrestricted parent and `NoNewPrivs=1` under the Git worker's confinement.
- On Fedora 44 in nested Niri 26.04, DevOS opened isolated local checkouts of DevOS and ZenRepetition in the installed VS Code 1.146.0 RPM's native binary at `/usr/share/code/code`. DevOS started from Alacritty for one run and from a temporary `.desktop` entry via `gtk-launch` for the other. A separate child probe verified the exact filtered PATH in both contexts. The test toolchain directory inserted by the terminal launch appeared only in that run. Both real editor windows had `NoNewPrivs=0`.
- On the test host, the RPM's `/usr/bin/code` symlink resolved to a group-writable wrapper with mode `0775`. DevOS rejected it before execution. It also rejected a mode-`0755` executable carrying a file capability. Selecting the RPM's native binary uses the existing descriptor-based launch and passed the smoke test. Cancelling profile creation left the profile database empty and launched no editor.
- Separate startup diagnostics on Fedora 44 and nested Niri 26.04 reproduced a blank first default-renderer capture. The capture was requested 8 ms after DOM readiness. The next capture at 461 ms showed content. A separate launch with `WEBKIT_DISABLE_DMABUF_RENDERER=1` showed content in all three sampled captures. The override was scoped to that diagnostic launch. GNOME Wayland was untested.

## Historical launch feedback verification

- On the active Fedora Niri session, selecting a mode-`0775` fixture in the native chooser produced `EDITOR_WRITABLE` on the project row. The fixture's execution marker was absent.
- The optimized DevOS build launched the VS Code 1.146.0 RPM binary with argv `["/usr/share/code/code", "--", "."]` from `/tmp/devos-test2`. With isolated editor settings, DevOS reported a running PID and Niri recorded the project window under that PID. With the session's regular editor configuration, the immediate child exited with code 0 and Niri recorded the project window under the already-running VS Code PID. These runs did not reproduce the earlier silent failure.
- A separate comparison using the same RPM binary and working directory with isolated editor profiles produced a project window for both descriptor-based `execveat` and pathname-based `execve`. The comparison did not trace Electron's internal re-execution.

## GIO editor verification

- Rust formatting, Clippy with warnings denied, 38 Rust tests, Bun lint and type checking, 16 frontend tests, and the optimized Tauri build passed.
- The picker put VS Code RPM, IntelliJ IDEA, and Android Studio under **Editors** on the reference Fedora host. The live webview rejected forged, hidden, and removed desktop IDs and caller-supplied path, argv, command, and executable fields.
- On the active Niri 26.04 Wayland session, Niri reported a focused window with the expected folder title for each of four launches. A fresh isolated VS Code profile started a new editor process, and the second open reused that running process. The IntelliJ IDEA and Android Studio runs each opened their own test folder. All four project windows opened on the workspace from which DevOS launched them. A cold VS Code run with the previous DevOS launcher also focused the new window on that same workspace. Flatpak, Snap, and GNOME were unverified.
