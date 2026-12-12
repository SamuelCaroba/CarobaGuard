CREATE INDEX IF NOT EXISTS alerts_active_idx ON alerts(active, severity, last_seen_at DESC);
CREATE INDEX IF NOT EXISTS backups_started_at_idx ON backups(started_at DESC);

CREATE TABLE IF NOT EXISTS automation_runs (
    id TEXT PRIMARY KEY,
    job_name TEXT NOT NULL,
    status TEXT NOT NULL,
    summary TEXT NOT NULL,
    details_json TEXT NOT NULL DEFAULT '{}',
    duration_ms INTEGER NOT NULL,
    ran_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS automation_runs_ran_at_idx ON automation_runs(ran_at DESC);

INSERT OR IGNORE INTO settings(key, value, updated_at) VALUES
    ('audit_retention_days', '90', unixepoch()),
    ('backup_retention_count', '14', unixepoch()),
    ('alert_cpu_warning', '80', unixepoch()),
    ('alert_memory_warning', '85', unixepoch()),
    ('alert_disk_warning', '85', unixepoch()),
    ('alert_temp_warning', '80', unixepoch());
