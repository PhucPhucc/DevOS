CREATE INDEX idx_service_runs_started
    ON service_runs (started_at DESC, id DESC);

CREATE INDEX idx_service_runs_active_started
    ON service_runs (started_at DESC, id DESC)
    WHERE state IN ('starting', 'running', 'stopping');
