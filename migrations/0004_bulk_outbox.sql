-- Bulk write outbox and async import jobs.
CREATE TABLE IF NOT EXISTS index_outbox (
  id bigserial PRIMARY KEY,
  tenant_id text NOT NULL,
  store text NOT NULL,
  op text NOT NULL,
  payload jsonb NOT NULL,
  attempts int NOT NULL DEFAULT 0,
  last_error text,
  available_at timestamptz NOT NULL DEFAULT now(),
  locked_until timestamptz,
  dead_letter boolean NOT NULL DEFAULT false,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS index_outbox_due
  ON index_outbox (available_at, id)
  WHERE NOT dead_letter;

CREATE TABLE IF NOT EXISTS import_jobs (
  id uuid PRIMARY KEY,
  tenant_id text NOT NULL,
  user_id uuid NOT NULL,
  kind text NOT NULL CHECK (kind IN ('memories', 'documents')),
  status text NOT NULL DEFAULT 'queued',
  total int NOT NULL,
  processed int NOT NULL DEFAULT 0,
  failed int NOT NULL DEFAULT 0,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS import_jobs_active
  ON import_jobs (created_at, id)
  WHERE status IN ('queued', 'running');

CREATE TABLE IF NOT EXISTS import_items (
  id bigserial PRIMARY KEY,
  job_id uuid NOT NULL REFERENCES import_jobs(id) ON DELETE CASCADE,
  idx int NOT NULL,
  status text NOT NULL DEFAULT 'pending',
  payload jsonb NOT NULL,
  result jsonb,
  error text,
  locked_until timestamptz,
  UNIQUE (job_id, idx)
);
CREATE INDEX IF NOT EXISTS import_items_pending
  ON import_items (id)
  WHERE status IN ('pending', 'running');
