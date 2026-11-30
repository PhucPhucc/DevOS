CREATE TABLE config_backups (
    id TEXT PRIMARY KEY NOT NULL,
    target TEXT NOT NULL CHECK (target IN ('niri', 'foot')),
    original_path TEXT NOT NULL,
    backup_path TEXT NOT NULL UNIQUE CHECK (backup_path = 'config-backups/' || id || '.backup'),
    checksum TEXT NOT NULL CHECK (length(checksum) = 64 AND checksum NOT GLOB '*[^0-9a-f]*'),
    size_bytes INTEGER NOT NULL CHECK (size_bytes BETWEEN 0 AND 131072),
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX idx_config_backups_created ON config_backups (created_at DESC, id DESC);
