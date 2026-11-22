CREATE TABLE projects (
    id TEXT NOT NULL PRIMARY KEY,
    canonical_path TEXT NOT NULL UNIQUE,
    device TEXT NOT NULL,
    inode TEXT NOT NULL,
    birth_time TEXT,
    created_at TEXT NOT NULL
) STRICT;
