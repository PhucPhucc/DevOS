# Linux Control Center

Status: Phase 5 checkpoints 5a–5e implemented in `v0.4.0`; Phase 14 extends `/linux` (`Ctrl+6`) into a cross-platform Host OS Control Center preserving 100% of Linux behavior while adapting to **Windows** (`Ctrl+6`) on Windows 11.

## Scope
Checkpoint 5a provides read-only OS identity and installed package inventory. RPM packages and Flatpak apps and runtimes are read from the local host. Flatpak covers the current user's installation and the default system installation.

Checkpoint 5b adds read-only systemd inventory in User and System scope. It includes loaded units, installed unit files and templates.

Checkpoint 5c adds Start, Stop and Restart for eligible services under the current user's systemd manager. System inventory remains read-only.

Checkpoint 5d adds preview and backup for `niri/config.kdl` and `foot/foot.ini` under `XDG_CONFIG_HOME` or the default `~/.config`.

Checkpoint 5e restores a selected backup to the exact original path within the same allowlist.

## UX
Open `/linux` with `Ctrl+6`. **Overview** shows distribution, kernel and architecture. **Packages** loads on first selection and supports source filtering, `/` to focus search, and 100 rows per page. Refresh the active view with `Ctrl+R`. Each source reports its own missing, denied, timed-out or other unavailable state. Successful empty reads display an empty state. Profiles uses `Ctrl+7` and Settings uses `Ctrl+8`.

**Units** defaults to **User** and keeps a separate sample for **System**. Search matches names and descriptions. The table displays load, active, substate and unit file state in separate columns with 100 rows per page. A failed refresh keeps the scope's last available sample marked **Stale** with its original UTC timestamp. When one read succeeds, the view displays its rows alongside a warning for the unavailable data.

Select a row to open **Unit details**. In User scope, inactive or failed services offer **Start**, and active services offer **Stop** and **Restart**. Native GTK names the exact service and action, explains that other units may be affected, and defaults to **Cancel**. The view refreshes User inventory after each action and reports cancellation, completion, failure, or an unconfirmed result. `Esc` closes unit details and returns focus to its row.

In **Dotfiles**, select a file and click **Preview** to read it. The inspector shows its path, byte size, SHA-256 and plain-text preview with best-effort masking of detected secrets. **Create backup** opens a native confirmation with the source path and Cancel as the default. History shows the most recent 50 committed backups. `Esc` closes the preview and returns focus to its button.

Select **Preview restore** on a backup row to compare **Current** and **Backup**. The preview identifies the source path and indicates missing or identical content. **Restore** opens native confirmation naming the file and effect, with **Cancel** as the default. Verified restore, cancellation, failure and unverified publication have distinct feedback.

## Native contract
- `get_os_info({}) -> OsInfo` returns the UTC sample timestamp, a typed distribution reading from `/etc/os-release` (falling back to `/usr/lib/os-release` on absence), and kernel release and architecture from `uname`. The adapter parses known fields as data and preserves kernel information if distribution data is unavailable.
- `list_packages({}) -> PackageInventory` returns a timestamp and independent native, Flatpak User, and Flatpak System readings. A ready source returns package name and optional architecture, version, and branch. Unavailable sources return a typed issue. See the [Phase 7 package contract](08-integrations.md#native-contract).
- OS and package reads require an empty JSON object and a visible local `main` webview. Each accepts one concurrent request. Package queries use fixed executable paths and argument arrays with a scrubbed environment. Each query has a 3-second deadline, a 4 MiB output cap, a 16 KiB diagnostics cap and a 30,000-row cap. Raw diagnostics stay in Rust.
- `list_units({ scope }) -> UnitInventory` accepts `user` or `system` and rejects additional fields. It is scoped to the visible local `main` webview with one concurrent read per scope. Rust connects to `/run/user/<effective-uid>/bus` or `/run/dbus/system_bus_socket`, resolves the existing systemd manager to a unique D-Bus name and calls `ListUnits` and `ListUnitFiles` on that owner. Connection and owner lookup share a 1-second deadline. Each manager call has a separate 1-second deadline and a 4 MiB body limit before decoding, with at most 8,192 decoded rows per call. Rust joins the lists by unit name and returns the timestamp, optional runtime data, optional unit file state and a typed issue for any failed read. When neither read succeeds, the command returns an IPC error.
- `user_unit_action({ unitName, action })` accepts an exact `.service` name and `start`, `stop`, or `restart` from the visible local `main` webview. Rust fixes scope to the current user's manager and serializes actions separately from inventory. Before confirmation it subscribes to the manager's `Reloading` signal, resolves the unit and reads selected runtime and definition metadata. After confirmation it verifies the same manager owner and target snapshot. A reload observed through the final check invalidates the confirmation. An eligible action uses `StartUnit`, `StopUnit` or `RestartUnit` with job mode `fail`. Uninstantiated templates, aliases, pending jobs and units requiring a daemon reload are ineligible.
- Rust subscribes to `JobRemoved` before dispatch and matches the returned job path and exact unit name. The dispatch deadline is two seconds and job observation is bounded to eight seconds. `completed` requires a matching `done` result. `unconfirmed` distinguishes a known queued job from one whose receipt could not be verified. The manager can continue a job after observation ends. A state change by an external systemd client can still race with dispatch after revalidation.
- `preview_config_change({ target })` accepts `niri` or `foot`. Rust opens a fixed path beneath the verified configuration root, checks ownership and mode, rejects symlinks, hardlinks, non-regular files and mount crossings beneath the root, and reads up to 128 KiB of UTF-8 text from a pinned file descriptor. The displayed text is sanitized and bounded. Niri previews, including restore comparisons, mask KDL values for recognized sensitive keys and withhold text when safe parsing fails. The checksum covers the original bytes.
- `create_config_backup({ target, expectedSha256 })` requires the owning DevOS profile, native confirmation and an unchanged source snapshot. Rust writes the original bytes into `storage/config-backups/` under the app data directory, with `0700` for the directory and `0600` for backup files. It syncs the staging file, publishes it without replacing an existing file, syncs the directory and commits metadata in SQLite.
- `list_config_backups({})` returns metadata only. Dotfile commands are scoped to the visible local `main` webview.
- `preview_config_restore({ backupId })` verifies the owner-only backup file against its saved size and SHA-256, checks the allowlisted original path and returns bounded previews along with a revision tied to the backup and current target. `restore_config_backup({ backupId, expectedRevision })` requires the owning profile and the matching revision, presents native confirmation, and rechecks the inputs after confirmation.
- An existing target gets a durable safety backup before replacement. DevOS stages the verified bytes in a private directory under the destination parent. It reproduces and verifies the current group owner, permission bits and POSIX access ACL before atomic exchange, or refuses replacement if it cannot do so. A missing target with a verified parent uses no-replace rename with mode `0600` and no inherited access ACL. DevOS compares the displaced file with the approved current snapshot and verifies the installed inode, access policy and SHA-256. If an external writer races with publication or verification fails after the rename, the result is unverified. Any displaced file stays in private staging. Linux rename and filesystem synchronization do not provide a compare-and-swap operation on the target inode.

## Data and dependencies
Checkpoint 5a adds no dependencies, settings keys or database migrations. The renderer reads live data on demand via typed IPC.

Checkpoint 5b adds `zbus` 5.19 with its Tokio feature for D-Bus authentication and typed decoding of the manager replies. Unit inventory stays in memory for the open Linux page. Checkpoint 5c uses the existing locked `futures-lite` dependency directly to consume the D-Bus signal stream.

Checkpoint 5d adds migration `0008` for `config_backups`. SQLite stores metadata and the relative backup filename. Private backup files preserve original bytes with their checksum. No new crate or frontend package is required.

Checkpoint 5e reuses the same schema and archive files. Safety backups appear in normal history. The review fixes add a local KDL v1 parser for Niri preview redaction.

### Rust implementation

- [`commands/linux.rs`](../../src-tauri/src/commands/linux.rs) exposes Linux IPC handlers and displays the native action dialog.
  It validates the payload and requires the visible local webview.
  Independent single-reader limits bound work for OS and package requests.
- [`linux/mod.rs`](../../src-tauri/src/linux/mod.rs) connects the OS and packages adapters to IPC.
  It defines the shared typed read failures and maps filesystem errors to those failures.
  It also centralizes UTC timestamps and escaping for labels displayed in the renderer.
- [`linux/os.rs`](../../src-tauri/src/linux/os.rs) reads the bounded `os-release` file and parses only the display fields.
  It uses `uname` for kernel release and architecture.
  Distribution failures leave those independent readings available.
- [`linux/packages.rs`](../../src-tauri/src/linux/packages.rs) runs the three fixed package queries independently.
  It caps process lifetime, output and rows and maps errors per source.
  It parses structured package fields and returns sorted, deduplicated results.
- [`linux/units.rs`](../../src-tauri/src/linux/units.rs) reads the existing systemd manager on the selected local bus.
  It joins loaded units with unit file states and preserves results when either read fails.
  Unit file paths and D-Bus job details stay in Rust.
- [`linux/unit_action.rs`](../../src-tauri/src/linux/unit_action.rs) prepares a snapshot of the exact user service and checks it again after confirmation.
  It sends only the approved lifecycle operation to the verified manager and correlates the completion signal with the returned job.
  It reports unconfirmed outcomes separately from observed success and failure.
- [`commands/dotfiles.rs`](../../src-tauri/src/commands/dotfiles.rs) exposes the scoped dotfile IPC commands.
  It checks profile ownership for backup and binds the GTK confirmation to the source snapshot.
  It serializes reads and backup operations and returns safe error messages.
- [`linux/dotfiles.rs`](../../src-tauri/src/linux/dotfiles.rs) resolves fixed source paths and validates the selected file by descriptor.
  It prepares the preview and SHA-256 from the same source bytes.
  It publishes private backup files and commits their metadata into SQLite.
- [`linux/dotfiles/niri_preview.rs`](../../src-tauri/src/linux/dotfiles/niri_preview.rs) locates sensitive KDL values using source offsets from the KDL v1 parser.
  It replaces those values in the display copy and withholds the preview if safe parsing fails.
  Backup and restore use the original file bytes.
- [`linux/dotfiles/restore.rs`](../../src-tauri/src/linux/dotfiles/restore.rs) validates the backup and binds the preview to the current target revision.
  It creates a safety backup, then publishes verified bytes with a descriptor-relative atomic operation.
  It verifies the result and keeps a displaced file available when publication cannot be verified.

## Acceptance criteria
Phase 5 requires read-only system scope, unprivileged operations, valid backup before a configuration change, restore checksum verification and safe symlink handling.

## Checkpoint 5a verification

- Rust fixtures and IPC tests covered bounded release-file parsing, RPM and Flatpak parsing, missing executables, denied queries, hung subprocesses, output limits, strict request shapes, and capability denial on remote origins and other webviews. Cargo format, Clippy with warnings denied, and 197 Rust tests passed with 5 ignored.
- Bun lint, typecheck, 90 tests, the frontend build and the standalone Tauri release build passed. UI tests covered independent source errors and empty states, escaped metadata, and the table page size.
- The standalone release ran as UID 1000 on Fedora 44 Niri Wayland with temporary XDG directories and a network namespace containing only loopback. The OS details matched the host. The package view matched the local CLI counts of 2,522 RPM packages, 19 system Flatpak items and zero user Flatpak items in the temporary profile. WebDriver key actions verified `Ctrl+6`, `/` and `Ctrl+R`. The GUI also passed source filtering and paging.
- Package results fit at 1280×800, 900×600, and 640×460 without horizontal overflow. The smallest check lowered the native minimum only in the test process.

## Checkpoint 5b verification

- Cargo formatting, Clippy, and 201 Rust tests passed with 5 ignored. Bun lint, typecheck, 92 tests, the frontend build and the standalone Tauri release build passed. Fixtures covered wire decoding, independent state fields, partial and unavailable reads, escaped display text, and the scoped IPC allowlist.
- Fedora 44, systemd 259 and Niri Wayland smoke ran with temporary XDG storage and a loopback-only network namespace. DevOS matched the union of `systemctl list-units --all` and `systemctl list-unit-files` at 418 User and 855 System units and matched the displayed runtime and installation fields of selected services in both scopes. Keyboard search and paging passed.
- A test-process User socket denial preserved the last User sample and timestamp while System continued refreshing. User recovered after the denial was removed. The table fit at 1280×800, 900×600 and 640×460. The smallest check lowered the native minimum only in the test process.

## Checkpoint 5c verification

- Cargo formatting, Clippy and 205 Rust tests passed with 5 ignored. Bun lint, typecheck, 94 tests, the frontend build and the standalone Tauri release build passed. Tests covered unsupported scopes and actions, invalid service names, runtime eligibility, matching job outcomes, and the controls and feedback shown in both scopes.
- The offline Fedora 44/Niri Wayland smoke used temporary XDG storage and three uniquely named transient user service fixtures. A test-process GTK driver verified plain text, exact target and Cancel as the default, then activated the native dialog buttons. Cancel preserved the original unit state, a state change during confirmation stopped dispatch, and Start, Restart and Stop completed. Restart changed the fixture's PID. The failing and slow services produced the distinct failed and queued-but-unconfirmed notices. The fixture units were removed after the run.
- The smoke also verified read-only System details, focus return on `Esc`, and visible action buttons with the inspector open at 1280×800, 900×600 and 640×460. The smallest check lowered the native minimum only in the test process.

## Checkpoint 5d verification

- Cargo formatting, Clippy and 211 Rust tests passed with 5 ignored. Bun lint, typecheck, 96 tests, the frontend build and the standalone release build passed. Tests covered unsafe sources, changed file identity and bytes, rollback on an unsafe destination, byte-for-byte copies, storage modes, and the scoped IPC contract. Upgrade coverage verified migration `0008` and preserved the checksums of migrations `0001`–`0007`.
- An offline Fedora 44/Niri Wayland release smoke used a temporary XDG profile. It verified explicit preview, masking the fixture credential, exact-source GTK confirmation with Cancel as the default, rejection of symlinked sources and destinations, and detection of source edits made while the dialog was open. A successful backup matched the fixture bytes and SHA-256, had mode `0600`, and was listed after app restart. `Esc` returned focus to Preview. The layout fit at 1280×800, 900×600 and 640×460, using a test-process minimum override for the smallest size.

## Checkpoint 5e verification

- The `v0.4.0` post-review hardening pass passed Cargo formatting, Clippy, 217 Rust tests with 5 ignored (verified under `umask` `0000`, `0002`, and `0022`), Bun lint, typecheck, 101 Bun tests (3,151 assertions), and the frontend build (the prior `v0.4.0` gate also passed 215 Rust tests with 5 ignored, 98 Bun tests, and the standalone Tauri release build). Tests covered byte-identical restore, a verified safety backup, preserving existing permissions, recreating a missing file without overwriting an intervening creation, checksum mismatch, origin binding, inode drift, unchanged-file handling, `0700` directory creation under permissive/restrictive `umask`s, `v7 -> v8` migration & `config_backups` `CHECK` constraints, and `exit 0` package warnings past `16 KiB` stderr. IPC and frontend tests verified strict backup IDs and revisions, the scoped 40-command allowlist, client visibility gates across Linux/dotfile wrappers, and `Ctrl+1…7` shortcut copy.
- The standalone `v0.4.0` binary passed the offline Fedora 44/Niri Wayland smoke with a fresh temporary XDG profile. The GTK test exercised the exact path, Cancel, and changes during confirmation. The restore rejected an altered archive, a symlink and a denied destination directory. It preserved the existing `0640` mode on overwrite and recreated a missing file with `0600`. Independent reads verified restored bytes and safety backup bytes. Restart preserved history and the unchanged-file preview. The comparison fit at 1280×800, 900×600 and 640×460 with the smallest window using a test-only minimum override.

## Cross-platform Windows host mode (Phase 14)
On Windows (`OsInfo.platform === 'windows'`), the `/linux` route keeps its URL and `Ctrl+6` shortcut while Sidebar, Command Palette (`Ctrl+K`), and Toolbar display **Windows** (`Windows (Ctrl+6)`):
- **Overview** renders `Edition` (normalizing Windows 10 product prefixes to Windows 11 when `dwBuildNumber >= 22000`), `Edition ID`, `Feature update`, `OS build` (`<major>.<minor>.<build>.<ubr>`), `Architecture`, and **Developer environment** (`Developer Mode`, `Win32 long paths`, and `WSL`).
- **Packages** switches to three independent read-only Registry `Uninstall` sources (`Current user`, `System (x64)`, `System (x86)` via `PackageInventory.windowsSources`, `RRF_NOEXPAND`, skipping `SystemComponent == 1` and blank names, capped at `30,000` rows), suppresses the Linux native-source banner, and labels the `Branch` column **Publisher**.
- **Services** replaces the `Units` tab label with read-only Windows SCM enumeration (`User` = `SERVICE_USER_SERVICE`, `System` = `SERVICE_WIN32` excluding per-user instances) paired with `HKLM\SYSTEM\CurrentControlSet\Services` startup configuration (falling back from `<base>_<hex_luid>` to `<base>`), displaying `Service`, `Hosting`, `State`, `Process`, and `Startup` columns without start/stop/restart buttons (`user_unit_action` returns `UNAVAILABLE`).
- **Dotfiles** is hidden by default when `config_backups` is empty; if a portable SQLite database carries saved Linux backup metadata, a read-only **Dotfile backups** tab displays `BackupHistory` without `Preview restore` or write actions.

## Out of scope
Package upgrades, system service writes. Do not implement later-phase behavior without approval.
