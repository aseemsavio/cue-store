-- Graph relation lookup indexes (relations are stored as triple memories).
CREATE INDEX IF NOT EXISTS memories_graph_subject
  ON memories (tenant_id, user_id, subject_id)
  WHERE predicate IS NOT NULL;

CREATE INDEX IF NOT EXISTS memories_graph_object
  ON memories (tenant_id, user_id, object_id)
  WHERE predicate IS NOT NULL;

CREATE INDEX IF NOT EXISTS memories_graph_predicate
  ON memories (tenant_id, user_id, predicate)
  WHERE predicate IS NOT NULL;
