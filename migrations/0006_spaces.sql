-- Per-user spaces. Each user has an immutable Default space; all existing
-- memories and documents are backfilled into it.
CREATE TABLE IF NOT EXISTS spaces (
  id uuid PRIMARY KEY,
  tenant_id text NOT NULL,
  user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  name text NOT NULL,
  description text,
  is_default boolean NOT NULL DEFAULT false,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS spaces_user_name_unique
  ON spaces (tenant_id, user_id, lower(name));

CREATE UNIQUE INDEX IF NOT EXISTS spaces_user_default_unique
  ON spaces (tenant_id, user_id)
  WHERE is_default;

-- Seed a Default space for every existing user.
INSERT INTO spaces (id, tenant_id, user_id, name, description, is_default)
SELECT gen_random_uuid(), u.tenant_id, u.id, 'Default',
       'Default space for new memories and documents', true
FROM users u
WHERE NOT EXISTS (
  SELECT 1 FROM spaces s
  WHERE s.tenant_id = u.tenant_id AND s.user_id = u.id AND s.is_default
)
ON CONFLICT DO NOTHING;

ALTER TABLE memories ADD COLUMN IF NOT EXISTS space_id uuid;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS space_id uuid;

UPDATE memories m
SET space_id = s.id
FROM spaces s
WHERE m.space_id IS NULL
  AND s.tenant_id = m.tenant_id
  AND s.user_id::text = m.user_id
  AND s.is_default;

UPDATE documents d
SET space_id = s.id
FROM spaces s
WHERE d.space_id IS NULL
  AND s.tenant_id = d.tenant_id
  AND s.user_id::text = d.user_id
  AND s.is_default;

ALTER TABLE memories ALTER COLUMN space_id SET NOT NULL;
ALTER TABLE documents ALTER COLUMN space_id SET NOT NULL;

DO $$
BEGIN
  IF NOT EXISTS (
    SELECT 1 FROM pg_constraint WHERE conname = 'memories_space_id_fkey'
  ) THEN
    ALTER TABLE memories
      ADD CONSTRAINT memories_space_id_fkey
      FOREIGN KEY (space_id) REFERENCES spaces(id) ON DELETE CASCADE;
  END IF;
  IF NOT EXISTS (
    SELECT 1 FROM pg_constraint WHERE conname = 'documents_space_id_fkey'
  ) THEN
    ALTER TABLE documents
      ADD CONSTRAINT documents_space_id_fkey
      FOREIGN KEY (space_id) REFERENCES spaces(id) ON DELETE CASCADE;
  END IF;
END $$;

CREATE INDEX IF NOT EXISTS memories_space_scope
  ON memories (tenant_id, user_id, space_id, valid_from, valid_to);

CREATE INDEX IF NOT EXISTS documents_space_scope
  ON documents (tenant_id, user_id, space_id, created_at DESC, id DESC);
