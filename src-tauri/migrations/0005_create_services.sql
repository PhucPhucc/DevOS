CREATE TABLE service_definitions (
    id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    executable TEXT NOT NULL,
    args_json TEXT NOT NULL CHECK (json_valid(args_json) AND json_type(args_json) = 'array'),
    relative_cwd TEXT NOT NULL DEFAULT '',
    health_url TEXT,
    manifest_source TEXT CHECK (manifest_source IS NULL OR manifest_source = 'package.json'),
    manifest_script_name TEXT,
    approved_script_sha256 TEXT,
    approved_script_preview TEXT,
    approval_digest TEXT NOT NULL,
    approved_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (project_id, name),
    CHECK (
        (manifest_source IS NULL AND manifest_script_name IS NULL AND approved_script_sha256 IS NULL AND approved_script_preview IS NULL)
        OR (manifest_source = 'package.json' AND manifest_script_name IS NOT NULL AND approved_script_sha256 IS NOT NULL AND approved_script_preview IS NOT NULL)
    )
) STRICT;

CREATE TABLE service_runs (
    id TEXT NOT NULL PRIMARY KEY,
    service_id TEXT NOT NULL REFERENCES service_definitions(id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (state IN ('starting', 'running', 'stopping', 'exited', 'failed', 'unknown')),
    started_at TEXT NOT NULL,
    ended_at TEXT,
    exit_code INTEGER,
    signal TEXT,
    outcome_reason TEXT
) STRICT;

CREATE INDEX idx_service_runs_service_started ON service_runs (service_id, started_at DESC);
