-- Entity vector index tracking. Entities without vector_indexed_at are picked
-- up by the periodic backfill worker and the async outbox job.
ALTER TABLE entities ADD COLUMN IF NOT EXISTS vector_indexed_at timestamptz;

CREATE INDEX IF NOT EXISTS entities_unindexed
  ON entities (created_at, id)
  WHERE vector_indexed_at IS NULL;
