# SQLite data model
Use app-local data directory resolved through Tauri. Database is authoritative for user configuration, not OS state. SQLx migrations; enable foreign_keys on each connection; WAL where appropriate, busy timeout, transactional writes. Never store passwords, tokens or raw .env content.
## Planned entities
| Table | Fields (logical) | Constraints |
|---|---|---|
| projects | id UUID text, canonical_path, name, kind, favorite, created_at, updated_at | unique canonical_path |
| workspace_roots | id, canonical_path, scan_depth, created_at | unique path; bounded depth |
| editor_profiles | id, name, executable, args_json | validated argv template |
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
