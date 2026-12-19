-- Look up "is this observation cited?" by observation id.
--
-- Retention keeps every observation that a diagnosis or an incident cites,
-- and checks that for each row it is about to delete. Both evidence tables
-- are keyed by (owner, observation_id), so without these the check is a scan
-- of the whole evidence table, or an automatic index rebuilt by every batch.
-- The evidence tables are small, so these are cheap to build on upgrade.
--
-- There is deliberately no index on observations(finished_at) alone. Pruning
-- works one entity at a time through idx_observations_target_time, which is
-- already ordered by time within each entity, so a time-only index would not
-- be used. It would also have to be built by reading the whole observations
-- table on first start, which on a database that has grown to tens of
-- gigabytes is minutes of exclusive lock inside the migration, and then be
-- maintained on every insert.
CREATE INDEX IF NOT EXISTS idx_diagnosis_evidence_observation
    ON diagnosis_evidence(observation_id);
CREATE INDEX IF NOT EXISTS idx_incident_evidence_observation
    ON incident_evidence(observation_id);
