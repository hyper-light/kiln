-- Per-project P2P-federated CI configuration (AD-4, SCHEMA_EPOCH = 1 preserved).
-- Stored in a non-LOCAL SQLite table so `store/capture.rs` replicates every project's
-- provider selection, workflow precedence, cache settings, and credential bindings
-- automatically across Cluster Raft PeerNode learners with zero per-node drift.
CREATE TABLE IF NOT EXISTS project_ci_config (
    repo_id TEXT PRIMARY KEY,
    providers TEXT NOT NULL DEFAULT '["kiln"]',
    workflow_precedence TEXT NOT NULL DEFAULT 'both',
    cache_config TEXT NOT NULL DEFAULT '{}',
    credential_binding TEXT NOT NULL DEFAULT '{}',
    updated_at INTEGER NOT NULL DEFAULT 0,
    updated_by TEXT NOT NULL DEFAULT ''
);

INSERT OR IGNORE INTO project_ci_config (repo_id, providers, updated_at)
SELECT repo_id, providers, updated_at FROM repo_ci
WHERE repo_id IN (SELECT id FROM repos);
