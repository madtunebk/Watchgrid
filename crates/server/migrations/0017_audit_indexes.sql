-- Indexes for retention sweeps, event queries, session cleanup, and export target lookup.
CREATE INDEX IF NOT EXISTS recordings_end_time ON recordings (end_time);
CREATE INDEX IF NOT EXISTS events_camera_kind_end ON events (camera_id, kind, end_time DESC);
CREATE INDEX IF NOT EXISTS events_end_time ON events (end_time) WHERE end_time IS NOT NULL;
CREATE INDEX IF NOT EXISTS sessions_expires_at ON sessions (expires_at);
CREATE INDEX IF NOT EXISTS export_jobs_target_id ON export_jobs (target_id);
