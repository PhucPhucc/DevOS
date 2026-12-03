CREATE TABLE profiles (
    id TEXT NOT NULL PRIMARY KEY CHECK (
        length(CAST(id AS BLOB)) = 36 AND length(id) = 36 AND substr(id, 9, 1) = '-' AND substr(id, 14, 1) = '-'
        AND substr(id, 19, 1) = '-' AND substr(id, 24, 1) = '-'
        AND length(replace(id, '-', '')) = 32 AND replace(id, '-', '') NOT GLOB '*[^0-9a-f]*'
        AND substr(id, 15, 1) = '4' AND substr(id, 20, 1) GLOB '[89ab]'
    ),
    name TEXT NOT NULL COLLATE NOCASE UNIQUE CHECK (
        name = trim(name) AND length(CAST(name AS BLOB)) BETWEEN 1 AND 120
    ),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision BETWEEN 1 AND 9007199254740991),
    created_at TEXT NOT NULL CHECK (created_at GLOB '????-??-??T??:??:??.???Z' AND julianday(created_at) IS NOT NULL),
    updated_at TEXT NOT NULL CHECK (updated_at GLOB '????-??-??T??:??:??.???Z' AND julianday(updated_at) IS NOT NULL)
) STRICT;

CREATE TABLE profile_steps (
    id TEXT NOT NULL PRIMARY KEY CHECK (
        length(CAST(id AS BLOB)) = 36 AND length(id) = 36 AND substr(id, 9, 1) = '-' AND substr(id, 14, 1) = '-'
        AND substr(id, 19, 1) = '-' AND substr(id, 24, 1) = '-'
        AND length(replace(id, '-', '')) = 32 AND replace(id, '-', '') NOT GLOB '*[^0-9a-f]*'
        AND substr(id, 15, 1) = '4' AND substr(id, 20, 1) GLOB '[89ab]'
    ),
    profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position BETWEEN 0 AND 11),
    action_kind TEXT NOT NULL CHECK (action_kind IN ('startOwnedService', 'startUserUnit', 'stopUserUnit', 'restartUserUnit')),
    service_id TEXT REFERENCES service_definitions(id) ON DELETE RESTRICT,
    unit_name TEXT,
    CHECK (
        (action_kind = 'startOwnedService' AND service_id IS NOT NULL AND unit_name IS NULL)
        OR (action_kind <> 'startOwnedService' AND service_id IS NULL AND unit_name IS NOT NULL
            AND length(CAST(unit_name AS BLOB)) BETWEEN 9 AND 255 AND unit_name GLOB '*.service')
    ),
    UNIQUE (profile_id, position),
    UNIQUE (profile_id, service_id),
    UNIQUE (profile_id, unit_name)
) STRICT;

CREATE INDEX idx_profile_steps_service ON profile_steps (service_id) WHERE service_id IS NOT NULL;
