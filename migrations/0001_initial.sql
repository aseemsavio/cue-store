-- cue-store initial schema: forward-only, idempotent.
CREATE EXTENSION IF NOT EXISTS pgcrypto;
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE TABLE IF NOT EXISTS tenants (
  id text PRIMARY KEY,
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS users (
  id uuid PRIMARY KEY,
  oidc_sub text NOT NULL UNIQUE,
  email text NOT NULL,
  display_name text,
  is_admin boolean NOT NULL DEFAULT false,
  tenant_id text NOT NULL DEFAULT '',
  created_at timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE users ADD COLUMN IF NOT EXISTS tenant_id text NOT NULL DEFAULT '';

-- OAuth bridge tables with granted permission scopes.
CREATE TABLE IF NOT EXISTS oauth_clients (
  client_id text PRIMARY KEY,
  client_secret_hash text NOT NULL,
  client_name text,
  redirect_uris text[] NOT NULL,
  grant_types text[] NOT NULL DEFAULT '{authorization_code,refresh_token}',
  response_types text[] NOT NULL DEFAULT '{code}',
  scope text NOT NULL DEFAULT 'openid profile email',
  token_endpoint_auth_method text NOT NULL DEFAULT 'client_secret_basic',
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS oauth_codes (
  code text PRIMARY KEY,
  client_id text NOT NULL,
  redirect_uri text NOT NULL,
  scope text NOT NULL,
  code_challenge text,
  code_challenge_method text,
  user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  oidc_sub text NOT NULL,
  scopes text[] NOT NULL DEFAULT '{}',
  email text NOT NULL DEFAULT '',
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL DEFAULT (now() + interval '60 seconds'),
  consumed boolean NOT NULL DEFAULT false
);
ALTER TABLE oauth_codes ADD COLUMN IF NOT EXISTS scopes text[] NOT NULL DEFAULT '{}';
ALTER TABLE oauth_codes ADD COLUMN IF NOT EXISTS email text NOT NULL DEFAULT '';

CREATE TABLE IF NOT EXISTS oauth_consents (
  id uuid PRIMARY KEY,
  user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  client_id text NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
  scope text NOT NULL DEFAULT 'openid profile email',
  granted_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE(user_id, client_id)
);

CREATE TABLE IF NOT EXISTS refresh_tokens (
  id uuid PRIMARY KEY,
  family_id uuid NOT NULL,
  family_created_at timestamptz NOT NULL,
  kind text NOT NULL CHECK (kind IN ('web','mcp')),
  tenant_id text NOT NULL,
  user_id text NOT NULL,
  client_id text NOT NULL,
  scopes text[] NOT NULL DEFAULT '{}',
  token_hash bytea NOT NULL UNIQUE,
  parent_id uuid,
  created_at timestamptz NOT NULL DEFAULT now(),
  last_used_at timestamptz,
  expires_at timestamptz NOT NULL,
  rotated_at timestamptz,
  revoked_at timestamptz,
  revoked_reason text
);
CREATE INDEX IF NOT EXISTS refresh_family ON refresh_tokens (family_id);
CREATE INDEX IF NOT EXISTS refresh_expiry ON refresh_tokens (expires_at) WHERE revoked_at IS NULL;

CREATE TABLE IF NOT EXISTS predicates (name text PRIMARY KEY);
CREATE TABLE IF NOT EXISTS predicate_synonyms (
  synonym text PRIMARY KEY,
  predicate text NOT NULL REFERENCES predicates(name)
);

CREATE TABLE IF NOT EXISTS entities (
  id uuid PRIMARY KEY,
  tenant_id text NOT NULL,
  type text NOT NULL,
  canonical_name text NOT NULL,
  display_name text NOT NULL,
  aliases text[] NOT NULL DEFAULT '{}',
  created_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE (tenant_id, type, canonical_name)
);
CREATE INDEX IF NOT EXISTS entities_alias_gin ON entities USING gin (aliases);
CREATE INDEX IF NOT EXISTS entities_name_trgm ON entities USING gin (canonical_name gin_trgm_ops);

CREATE TABLE IF NOT EXISTS memories (
  id uuid PRIMARY KEY,
  tenant_id text NOT NULL,
  user_id text NOT NULL,
  agent_id text,
  kind text NOT NULL CHECK (kind IN ('fact','preference','event','skill','note')),
  text text NOT NULL,
  subject_id uuid,
  predicate text,
  object_id uuid,
  subject_label text,
  object_label text,
  valid_from timestamptz NOT NULL,
  valid_to timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  expired_at timestamptz,
  supersedes_id uuid,
  superseded_by uuid,
  source text,
  content_hash bytea NOT NULL,
  embedding_model text NOT NULL,
  CHECK (valid_to IS NULL OR valid_to > valid_from)
);
CREATE INDEX IF NOT EXISTS memories_scope ON memories (tenant_id, user_id, valid_from, valid_to);
CREATE INDEX IF NOT EXISTS memories_supersedes ON memories (supersedes_id);

CREATE TABLE IF NOT EXISTS documents (
  id uuid PRIMARY KEY,
  tenant_id text NOT NULL,
  user_id text NOT NULL,
  current_version int NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS documents_scope ON documents (tenant_id, user_id, created_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS document_versions (
  id uuid PRIMARY KEY,
  doc_id uuid NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
  tenant_id text NOT NULL,
  user_id text NOT NULL,
  version int NOT NULL,
  title text NOT NULL,
  mime text NOT NULL,
  content text NOT NULL,
  sha256 bytea NOT NULL,
  valid_from timestamptz NOT NULL,
  valid_to timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE (doc_id, version),
  CHECK (valid_to IS NULL OR valid_to > valid_from)
);

CREATE TABLE IF NOT EXISTS chunks (
  id uuid PRIMARY KEY,
  doc_version_id uuid NOT NULL REFERENCES document_versions(id) ON DELETE CASCADE,
  tenant_id text NOT NULL,
  chunk_no int NOT NULL,
  section text,
  text text NOT NULL,
  sha256 bytea NOT NULL,
  UNIQUE (doc_version_id, chunk_no)
);
CREATE INDEX IF NOT EXISTS chunks_hash ON chunks (doc_version_id, sha256);

CREATE TABLE IF NOT EXISTS audit_log (
  id bigserial PRIMARY KEY,
  tenant_id text NOT NULL,
  actor text NOT NULL,
  action text NOT NULL,
  resource_id text,
  ts timestamptz NOT NULL DEFAULT now(),
  meta jsonb NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS audit_tenant_ts ON audit_log (tenant_id, ts DESC);
CREATE INDEX IF NOT EXISTS audit_actor_action ON audit_log (tenant_id, actor, action, ts DESC);

CREATE TABLE IF NOT EXISTS oauth_dcr_events (
  id bigserial PRIMARY KEY,
  ip text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS oauth_dcr_events_ip_ts ON oauth_dcr_events (ip, created_at DESC);

CREATE TABLE IF NOT EXISTS cleanup_queue (
  id bigserial PRIMARY KEY,
  tenant_id text NOT NULL,
  store text NOT NULL,
  payload jsonb NOT NULL,
  attempts int NOT NULL DEFAULT 0,
  last_error text,
  available_at timestamptz NOT NULL DEFAULT now(),
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS cleanup_due ON cleanup_queue (available_at, id);

CREATE TABLE IF NOT EXISTS idempotency_keys (
  tenant_id text NOT NULL,
  key text NOT NULL,
  request_hash bytea NOT NULL,
  status_code int,
  response jsonb,
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL DEFAULT now() + interval '24 hours',
  PRIMARY KEY (tenant_id, key)
);

-- Seed predicates and synonyms.
INSERT INTO predicates (name) VALUES
  ('LIKES'), ('DISLIKES'), ('WORKS_AT'), ('LIVES_IN'), ('OWNS'),
  ('KNOWS'), ('PREFERS'), ('USES'), ('PART_OF')
ON CONFLICT (name) DO NOTHING;

INSERT INTO predicate_synonyms (synonym, predicate) VALUES
  ('likes', 'LIKES'), ('loves', 'LIKES'), ('enjoys', 'LIKES'), ('is a fan of', 'LIKES'),
  ('dislikes', 'DISLIKES'), ('hates', 'DISLIKES'), ('avoids', 'DISLIKES'),
  ('works at', 'WORKS_AT'), ('employed by', 'WORKS_AT'), ('works for', 'WORKS_AT'),
  ('lives in', 'LIVES_IN'), ('based in', 'LIVES_IN'), ('resides in', 'LIVES_IN'),
  ('owns', 'OWNS'), ('has', 'OWNS'),
  ('knows', 'KNOWS'), ('knows about', 'KNOWS'),
  ('prefers', 'PREFERS'), ('rather', 'PREFERS'),
  ('uses', 'USES'), ('utilizes', 'USES'),
  ('part of', 'PART_OF'), ('belongs to', 'PART_OF')
ON CONFLICT (synonym) DO NOTHING;
