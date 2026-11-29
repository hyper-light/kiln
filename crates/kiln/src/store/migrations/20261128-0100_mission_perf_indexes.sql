-- Mission Control attention, CI joins, overview stats, and deploy release indexes
-- complementing 20261121-1600_perf_10k_indexes.sql without overlapping its index names
-- so both migrations stay deferred off-boot index builds (`store::indexes`).
CREATE INDEX IF NOT EXISTS attention_visits_principal_at_key ON attention_visits (principal, at, key);
CREATE INDEX IF NOT EXISTS attention_archive_at ON attention_archive (at DESC, agent);
CREATE INDEX IF NOT EXISTS notice_marks_principal_how_key ON notice_marks (principal, how, key);
CREATE INDEX IF NOT EXISTS land_queue_repo_candidate ON land_queue (repo_id, candidate);
CREATE INDEX IF NOT EXISTS ci_releases_repo_target ON ci_releases (repo_id, target_commitish);
CREATE INDEX IF NOT EXISTS jobs_finished_at ON jobs (finished_at) WHERE finished_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS deploy_releases_env_lower ON deploy_releases (lower(environment), id);
