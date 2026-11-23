# SQLite data model
Use app-local data directory resolved through Tauri. Database is authoritative for user configuration, not OS state. SQLx migrations; enable foreign_keys on each connection; WAL where appropriate, busy timeout, transactional writes. Never store passwords, tokens or raw .env content.

## Phase 0 storage

Tauri resolves the app-local directory using the application identifier. On Fedora it is under `$XDG_DATA_HOME`, or `$HOME/.local/share` by default. The database path is `io.github.phucphucc.devos/storage/settings.sqlite3` under that data directory. The development identifier is `io.github.phucphucc.devos.dev`. Tests use isolated data directories.

The repository creates an owner-only `storage` directory and database with modes `0700` and `0600`. It checks ownership and rejects unsafe app-managed paths, including symlinked database files or sidecars. SQLx enables foreign keys per connection, uses a one-connection pool with a three-second acquire timeout and a two-second SQLite busy timeout, and leaves the journal mode at its SQLite default.

Migration `0001_create_settings.sql` creates the `settings` table. The only application key in Phase 0 is `motionPreference`. A missing row returns `system` and a null timestamp. Native saves write `"system"` or `"reduced"` as JSON in a transaction with a UTC update timestamp. Tests verified a fresh database with zero preference rows, reopen with a saved value, a versioned upgrade, rollback of a failed migration with the existing preference intact, and denial without database creation. The Fedora release smoke test verified the file modes, SQLite's `delete` journal mode, and persistence after restarting the application.
## Phase 1 registry

Migration `0002_create_projects.sql` adds the `projects` table to the existing owner-only database. Each project has a UUID, unique canonical path, device and inode identity, filesystem creation time when available, and a UTC registration timestamp. Rust derives the display name from the stored path and probes manifest filenames on request. Unregistering deletes only the registry row.

Migration `0003_create_editor_profiles.sql` created the legacy `editor_profiles` table. Its rows remain dormant after the switch to GIO. An executable path alone cannot identify the corresponding desktop entry.

Migration `0004_add_project_editor_app_id.sql` adds a nullable installed desktop ID to `projects`. Only **Always for this project** writes it after a successful desktop handoff. **Open once** leaves the saved value in place. New and upgraded projects start without a choice. Unregistering removes the preference with the project row.

## Planned entities
| Table | Fields (logical) | Constraints |
|---|---|---|
| workspace_roots | id, canonical_path, scan_depth, created_at | unique path; bounded depth |
| service_definitions | id, project_id, name, executable, args_json, relative_cwd, health_url nullable | FK project; unique project/name |
| service_runs | id, service_id, started_at, ended_at nullable, exit_code nullable, outcome | FK service; never trust persisted PID |
| settings | key, value_json, updated_at | key PK; typed validation |
| profiles | id, name, created_at | later phase |
| profile_steps | id, profile_id, position, action_kind, config_json | unique profile/position; validated action |
| config_backups | id, original_path, backup_path, checksum, created_at | later phase; verified restore |
All IDs stable; timestamps UTC ISO 8601; JSON arrays validated by Rust. Define deletion semantics explicitly; remove registry never deletes project files. Historical runs may be removed with definition after confirmation. Index service_runs(service_id, started_at), profile_steps(profile_id, position). Do not add future tables until needed.
## Migration and backup
Applied migrations are immutable. Put schema and data changes in a new versioned migration file.

Version migrations; test fresh and upgrade paths. Back up via SQLite backup mechanism or closed database, not raw live WAL copy. Retention for run metadata configurable; raw logs in bounded memory by default. Fail safely on migration error; never silently reset database.
