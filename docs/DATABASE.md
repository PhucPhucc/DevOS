# SQLite data model
Use app-local data directory resolved through Tauri. Database is authoritative for user configuration, not OS state. SQLx migrations; enable foreign_keys on each connection; WAL where appropriate, busy timeout, transactional writes. Never store passwords, tokens or raw .env content.

## Phase 0 storage

Tauri resolves the app-local directory using the application identifier. On Fedora it is under `$XDG_DATA_HOME`, or `$HOME/.local/share` by default; on Windows it is under `%LOCALAPPDATA%`. The database path is `io.github.phucphucc.devos/storage/settings.sqlite3` under that data directory. The development identifier is `io.github.phucphucc.devos.dev`. Tests use isolated data directories.

On Linux, the repository creates an owner-only `storage` directory and database with modes `0700` and `0600`. On Windows, it validates fixed/removable local disk paths, rejects NTFS reparse points (`FILE_FLAG_OPEN_REPARSE_POINT`) and hardlinks (`nNumberOfLinks != 1`), and enforces a Protected Owner-Only NTFS DACL (`SE_DACL_PROTECTED` allowing only the current user SID, `NT AUTHORITY\SYSTEM`, and `BUILTIN\Administrators`, rejecting NULL DACLs, inherit-only spoofing, deny ACEs, broad principals such as `Users` or `Everyone`, and unknown ACE types). On both platforms, it checks ownership and rejects unsafe app-managed paths, including symlinked database files or sidecars. SQLx enables foreign keys per connection, uses a one-connection pool with a three-second acquire timeout and a two-second SQLite busy timeout, and leaves the journal mode at its SQLite default. On Windows, the profile-scoped `storage/supervisor.lock` uses a Win32 non-blocking exclusive byte lock (`LockFileEx` with `LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY`) on the owner-only lock file.

Migration `0001_create_settings.sql` creates the `settings` table. The only application key in Phase 0 is `motionPreference`. A missing row returns `system` and a null timestamp. Native saves write `"system"` or `"reduced"` as JSON in a transaction with a UTC update timestamp. Tests verified a fresh database with zero preference rows, reopen with a saved value, a versioned upgrade, rollback of a failed migration with the existing preference intact, and denial without database creation. The Fedora release smoke test verified the file modes, SQLite's `delete` journal mode, and persistence after restarting the application.
System Monitoring stores `monitoringMode` and `monitoringIntervalMs` as JSON in the existing `settings` table. Missing rows default to `"adaptive"` and `2000`. Rust validates the interval against 1000, 2000, 5000, and 10000 ms. A settings update commits its supplied preferences in one transaction.

## Phase 1 registry

Migration `0002_create_projects.sql` adds the `projects` table to the existing owner-only database. Each project has a UUID, unique canonical path, device and inode identity, filesystem creation time when available, and a UTC registration timestamp. Rust derives the display name from the stored path and probes manifest filenames on request. Unregistering deletes only the registry row.

Migration `0003_create_editor_profiles.sql` created the legacy `editor_profiles` table. Its rows remain dormant after the switch to GIO. An executable path alone cannot identify the corresponding desktop entry.

Migration `0004_add_project_editor_app_id.sql` adds a nullable installed desktop ID to `projects`. Only **Always for this project** writes it after a successful desktop handoff. **Open once** leaves the saved value in place. New and upgraded projects start without a choice. Unregistering removes the preference with the project row.

Migration `0006_add_project_root_identity.sql` adds a nullable `root_identity TEXT` column to `projects` without altering migrations `0001`–`0005`. Btrfs project roots store `btrfs:v1:fsid=<32hex>:subvol=<treeid>:ino=<ino>:btime=<btime_or_none>` (derived from the open directory descriptor via `fstatfs` and `BTRFS_IOC_FS_INFO`/`BTRFS_IOC_GET_SUBVOL_INFO`) so ephemeral `st_dev` changes across reboots remain verified; non-Btrfs POSIX roots store `posix:v1:dev=<dev>:ino=<ino>:btime=<btime_or_none>`; Windows NTFS/ReFS roots store `ntfs:v1:vol=<16hex>:id=<32hex>:btime=<ticks_or_none>` or `refs:v1:...` derived from `GetFileInformationByHandleEx(FileIdInfo)` and `GetVolumeInformationByHandleW` without introducing any new migration beyond `0009`. Legacy rows with `root_identity IS NULL` continue `(device, inode, birth_time)` checks until explicitly reverified via `reverify_project`, which updates `device` and `root_identity` in place while preserving `id`, `created_at`, `editor_app_id`, `service_definitions`, and `service_runs`.

## Phase 3 services schema

Migration `0005_create_services.sql` adds `STRICT` tables `service_definitions` and `service_runs` with foreign keys (`ON DELETE CASCADE` from `projects` to `service_definitions`, and from `service_definitions` to `service_runs`):

- `service_definitions`: `id` (UUID PK), `project_id`, `name`, `executable`, `args_json` (validated JSON array), `relative_cwd`, `health_url` (nullable), `manifest_source` (`'package.json'` or null), `manifest_script_name`, `approved_script_sha256`, `approved_script_preview`, `approval_digest`, `approved_at`, `created_at`, `updated_at`, with `UNIQUE(project_id, name)` and a check constraint coupling manifest columns.
- `service_runs`: `id` (run UUID PK), `service_id`, `state` (`CHECK` in `'starting'`, `'running'`, `'stopping'`, `'exited'`, `'failed'`, `'unknown'`), `started_at`, `ended_at`, `exit_code`, `signal`, `outcome_reason`, indexed on `(service_id, started_at DESC)` in `0005` plus global `(started_at DESC, id DESC)` and active-state partial index `(started_at DESC, id DESC) WHERE state IN ('starting', 'running', 'stopping')` in `0007_index_service_runs_queries.sql`. Persisted PIDs are omitted intentionally; live process-group control uses in-memory `pidfd` + `/proc/<pid>/stat` `starttime`. The profile-scoped exclusive lock (`storage/supervisor.lock`, verified via `fstat` on the `O_NOFOLLOW` descriptor before `flock`) ensures only the owning instance reconciles unfinished runs to `unknown` (`outcome_reason = 'app_restarted'`) on startup (refusing lifecycle availability if reconciliation fails), commits `'unknown'` transactionally before releasing ownership on **Leave running & quit**, and serializes checked project removal (`remove_checked`) with service creation and run starts.

## Implemented and planned entities

### Implemented tables (`0001`–`0009`)
| Table | Fields | Constraints & indexes |
|---|---|---|
| settings | key, value_json, updated_at | `STRICT`; `key` PK; `CHECK (json_valid(value_json))`; typed validation in Rust |
| projects | id, canonical_path, device, inode, birth_time, created_at, editor_app_id, root_identity | `STRICT`; `UNIQUE(canonical_path)`; POSIX/Btrfs root identity |
| editor_profiles | name, executable, args_template, executable_identity | `STRICT`; `PRIMARY KEY (name, executable)`; absolute path and JSON array `CHECK`s; legacy `0003` table dormant after switch to GIO desktop IDs |
| service_definitions | id, project_id, name, executable, args_json, relative_cwd, health_url, manifest_source, manifest_script_name, approved_script_sha256, approved_script_preview, approval_digest, approved_at, created_at, updated_at | `STRICT`; FK `projects(id) ON DELETE CASCADE`; `UNIQUE(project_id, name)`; manifest coupling `CHECK` |
| service_runs | id, service_id, state, started_at, ended_at, exit_code, signal, outcome_reason | `STRICT`; FK `service_definitions(id) ON DELETE CASCADE`; `idx_service_runs_service_started (service_id, started_at DESC)`, `idx_service_runs_started (started_at DESC, id DESC)`, partial `idx_service_runs_active_started`; never persists PIDs |
| config_backups | id, target, original_path, backup_path, checksum, size_bytes, created_at | `STRICT`; target allowlist; unique relative backup path tied to ID; SHA-256 and byte bounds; newest-first index |
| profiles | id, name, revision, created_at, updated_at | `STRICT`; UUID v4; bounded name unique under ASCII case folding; optimistic revision |
| profile_steps | id, profile_id, position, action_kind, service_id, unit_name | `STRICT`; typed target checks; unique position and target within a profile; profile FK cascades; owned-service FK restricts deletion; partial service reference index |

### Deferred later-phase entities
| Table | Fields (logical) | Constraints |
|---|---|---|
| workspace_roots | id, canonical_path, scan_depth, created_at | unique path; bounded auto-discovery depth (deferred) |

All IDs stable; timestamps UTC ISO 8601; JSON arrays validated by Rust. Define deletion semantics explicitly; removing a project registry row never deletes project files on disk. Historical runs cascade-delete with their service definition or project after explicit confirmation. Do not add future tables until needed.

Phase 6 stores up to 100 profiles with at most 12 contiguous steps each. Create, update, and reorder commit as a single transaction. Profile deletion cascades only to its steps. Project unregister and service deletion are refused while a profile references an affected service. Profile run results remain in the app session. The existing owned-service run table continues to record supervised runs.

## Migration and backup
Applied migrations are immutable. Put schema and data changes in a new versioned migration file.

`0008_create_config_backups.sql` adds dotfile metadata. Backup bytes live in an owner-only directory under DevOS storage. File publication and `fsync` complete before opening and committing the SQLite metadata transaction (unlinking the file if the SQLite insert fails before commit), avoiding holding the single-connection pool lock across disk synchronization. An interruption after publication and before commit can leave an unindexed file. Backup history lists committed rows only.

Version migrations; test fresh and upgrade paths. Back up via SQLite backup mechanism or closed database, not raw live WAL copy. Retention for run metadata configurable; raw logs in bounded memory by default. Fail safely on migration error; never silently reset database.
