CREATE INDEX IF NOT EXISTS memories_active_scope
  ON memories (tenant_id, user_id, kind)
  INCLUDE (subject_id, object_id, predicate, valid_from)
  WHERE valid_to IS NULL;
