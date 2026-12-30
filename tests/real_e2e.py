#!/usr/bin/env python3
"""Real-dependency end-to-end checks for cue-store (standard library only).

Requires a running instance backed by real Postgres, Qdrant, Dgraph, and the
BAAI/bge-small-en-v1.5 TEI embedder (EMBEDDING_MOCK=false), e.g. docker compose
with the embedder service healthy. Covers semantic retrieval, outbox indexing,
Qdrant payload validity updates, cleanup, async imports, and graph traversal.

    BASE_URL=http://localhost:3000 QDRANT_URL=http://localhost:6333 python3 tests/real_e2e.py
"""
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

BASE = os.environ.get("BASE_URL", "http://localhost:3000").rstrip("/")
QDRANT = os.environ.get("QDRANT_URL", "http://localhost:6333").rstrip("/")
COLLECTION = os.environ.get("QDRANT_COLLECTION", "memories_v1")
ENTITIES_COLLECTION = os.environ.get("QDRANT_ENTITIES_COLLECTION", "entities_v1")

PASSED = 0


def check(cond, msg):
    global PASSED
    if cond:
        PASSED += 1
        print(f"ok   {msg}")
    else:
        print(f"FAIL {msg}")
        sys.exit(1)


def request(method, path, body=None, headers=None, timeout=30):
    url = path if path.startswith("http") else BASE + path
    h = dict(headers or {})
    data = None
    if body is not None:
        if isinstance(body, (dict, list)):
            data = json.dumps(body).encode()
            h.setdefault("Content-Type", "application/json")
        elif isinstance(body, str):
            data = body.encode()
        else:
            data = body
    req = urllib.request.Request(url, data=data, headers=h, method=method)
    try:
        resp = urllib.request.urlopen(req, timeout=timeout)
        return resp.status, dict(resp.headers.items()), resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers.items()), e.read().decode("utf-8", "replace")


def jbody(text):
    try:
        return json.loads(text)
    except Exception:
        return None


def qdrant_point(point_id):
    st, _, body = request("GET", f"{QDRANT}/collections/{COLLECTION}/points/{point_id}")
    if st != 200:
        return None
    data = jbody(body)
    if not isinstance(data, dict):
        return None
    return (data.get("result") or {})


def poll_point(point_id, predicate, timeout=15):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        pt = qdrant_point(point_id)
        last = pt
        if pt is not None and predicate(pt):
            return pt
        time.sleep(0.3)
    return last


def wait_point_gone(point_id, timeout=50):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if qdrant_point(point_id) is None:
            return True
        time.sleep(0.5)
    return False


def wait_import(job_id, timeout=30):
    deadline = time.time() + timeout
    while time.time() < deadline:
        st, _, body = request("GET", f"/v1/imports/{job_id}")
        j = jbody(body)
        if st == 200 and j and j.get("status") not in ("queued", "running"):
            return j
        time.sleep(0.3)
    return None


def dense_nonzero(point):
    vec = (point.get("vector") or {}).get("dense")
    return isinstance(vec, list) and len(vec) == 384 and any(abs(v) > 1e-6 for v in vec)


# --- Bulk memories: semantic retrieval + Qdrant outbox indexing ---

sem_src = f"real-sem-{uuid.uuid4()}"
target_text = "Quarterly revenue grew twelve percent in the European region"
distractor_text = "The office kitchen is restocked every Friday afternoon with fresh fruit and snacks"
st, _, body = request("POST", "/v1/memories/batch", {"memories": [
    {"kind": "fact", "text": target_text, "source": sem_src},
    {"kind": "fact", "text": distractor_text, "source": sem_src},
]})
bm = jbody(body)
check(st == 201 and bm.get("count") == 2, f"real bulk memories create ({st})")
target_id = bm["memories"][0]["id"]
distractor_id = bm["memories"][1]["id"]

pt = poll_point(target_id, dense_nonzero)
check(pt is not None and dense_nonzero(pt), "bulk memory indexed to Qdrant with real dense vector")
check(
    pt.get("payload", {}).get("kind") == "memory"
    and pt.get("payload", {}).get("memory_id") == target_id
    and pt.get("payload", {}).get("tenant_id") == "default",
    "bulk memory Qdrant payload correct",
)

st, _, body = request("POST", "/v1/query", {
    "q": "how did sales perform in Europe",
    "filters": {"source": sem_src},
    "include": ["memories"],
    "limit": 5,
})
q = jbody(body)
memories = q.get("memories", []) if q else []
check(
    st == 200
    and q
    and q.get("degraded") is False
    and [m["id"] for m in memories] == [target_id],
    "semantic query returns only the relevant scoped memory without degradation",
)

# --- Real supersession updates old Qdrant validity via outbox ---

sup_src = f"real-sup-{uuid.uuid4()}"
st, _, body = request("POST", "/v1/memories/batch", {"memories": [
    {"text": "Old manager is Alice", "source": sup_src, "valid_from": "2020-01-01T00:00:00Z"}
]})
old_id = jbody(body)["memories"][0]["id"]
st, _, body = request("POST", "/v1/memories/batch", {"memories": [
    {"text": "New manager is Bob", "source": sup_src,
     "valid_from": "2021-01-01T00:00:00Z", "supersedes": old_id}
]})
new_id = jbody(body)["memories"][0]["id"]
check(st == 201, "real bulk supersede accepted")
old_pt = poll_point(old_id, lambda p: p.get("payload", {}).get("valid_to_ts") == 1609459200)
check(
    old_pt is not None and old_pt.get("payload", {}).get("valid_to_ts") == 1609459200,
    "superseded memory Qdrant payload closed at new valid_from",
)
new_pt = poll_point(new_id, dense_nonzero)
check(
    new_pt is not None
    and new_pt.get("payload", {}).get("valid_to_ts") == 4102444800,
    "superseding memory Qdrant payload open-ended",
)

# --- Bulk documents and version chain: real chunk vectors + validity ---

doc_title = f"real-doc-{uuid.uuid4()}"
st, _, body = request("POST", "/v1/documents/batch", {"documents": [
    {
        "title": doc_title,
        "mime": "text/markdown",
        "content": "# Market update\n\nQuarterly revenue grew twelve percent in the European region.",
        "valid_from": "2020-01-01T00:00:00Z",
    }
]})
bd = jbody(body)
check(st == 201 and bd.get("count") == 1, "real bulk document create")
doc_id = bd["documents"][0]["id"]
v1_chunk_id = bd["documents"][0]["chunks"][0]["id"]
pt = poll_point(v1_chunk_id, dense_nonzero)
check(
    pt is not None
    and dense_nonzero(pt)
    and pt.get("payload", {}).get("kind") == "chunk"
    and pt.get("payload", {}).get("doc_id") == doc_id,
    "bulk document chunk indexed with real dense vector",
)

st, _, body = request("POST", f"/v1/documents/{doc_id}/versions/batch", {"versions": [
    {"content": "Second version revenue grew fifteen percent.", "valid_from": "2025-01-01T00:00:00Z"},
    {"content": "Third version revenue grew twenty percent.", "valid_from": "2026-01-01T00:00:00Z"},
]})
bv = jbody(body)
check(st == 201 and bv.get("version") == 3, "real bulk document versions create")
st, _, body = request("GET", f"/v1/documents/{doc_id}?version=2&include=chunks")
v2_chunks = [c["id"] for c in (jbody(body) or {}).get("chunks", [])]
st, _, body = request("GET", f"/v1/documents/{doc_id}?version=3&include=chunks")
v3_chunks = [c["id"] for c in (jbody(body) or {}).get("chunks", [])]
check(len(v2_chunks) == 1 and len(v3_chunks) == 1, "document version chunks readable")
v1_pt = poll_point(v1_chunk_id, lambda p: p.get("payload", {}).get("valid_to_ts") == 1735689600)
check(
    v1_pt is not None and v1_pt.get("payload", {}).get("valid_to_ts") == 1735689600,
    "closed document version chunks updated in Qdrant",
)
v2_pt = poll_point(v2_chunks[0], lambda p: p.get("payload", {}).get("valid_to_ts") == 1767225600)
check(
    v2_pt is not None and v2_pt.get("payload", {}).get("valid_to_ts") == 1767225600,
    "intermediate document version chunk closed in Qdrant",
)
v3_pt = poll_point(v3_chunks[0], lambda p: p.get("payload", {}).get("valid_to_ts") == 4102444800)
check(
    v3_pt is not None and v3_pt.get("payload", {}).get("valid_to_ts") == 4102444800,
    "newest document version chunk open-ended in Qdrant",
)

st, _, body = request("POST", "/v1/query", {
    "q": "how did revenue grow",
    "include": ["chunks"],
    "limit": 10,
})
qchunks = jbody(body).get("chunks", []) if jbody(body) else []
check(
    st == 200 and any(c.get("doc_id") == doc_id for c in qchunks),
    "semantic chunk query finds bulk-created document",
)

# --- Real graph API + Dgraph traversal ---

alice = f"Real Alice {uuid.uuid4().hex[:8]}"
acme = f"Real Acme {uuid.uuid4().hex[:8]}"
paris = f"Real Paris {uuid.uuid4().hex[:8]}"
st, _, body = request("POST", "/v1/graph/relations/batch", {"relations": [
    {"subject": alice, "predicate": "works at", "object": acme, "source": "real-graph"},
    {"subject": acme, "predicate": "lives_in", "object": paris, "source": "real-graph"},
]})
gr = jbody(body)
check(st == 201 and gr.get("count") == 2, "real graph relations batch create")
g_ids = [r["id"] for r in gr["relations"]]
alice_id = gr["relations"][0]["subject"]["id"]
st, _, body = request("POST", "/v1/graph/traverse", {
    "entity": {"id": alice_id}, "depth": 2, "direction": "out", "limit": 10
})
paths = jbody(body).get("paths", [])
check(
    st == 200 and len(paths) == 2 and {p.get("hops") for p in paths} == {1, 2},
    "real Dgraph 2-hop traversal returns both relations",
)

# Entity card vectors are written by the outbox, then drive semantic graph entry.
deadline = time.time() + 15
ent_pt = None
while time.time() < deadline:
    st, _, body = request("GET", f"{QDRANT}/collections/{ENTITIES_COLLECTION}/points/{alice_id}")
    if st == 200:
        ent_pt = jbody(body)
        if ent_pt is not None and ent_pt.get("result"):
            break
    time.sleep(0.3)
check(ent_pt is not None and ent_pt.get("result") is not None, "entity card indexed in entities_v1")
st, _, body = request("POST", "/v1/graph/traverse", {
    "entity": alice, "depth": 1, "direction": "out", "limit": 10, "semantic": True
})
sem_tr = jbody(body)
check(
    st == 200
    and any(s.get("id") == alice_id for s in sem_tr.get("seeds", []))
    and any(p.get("memory_id") == g_ids[0] for p in sem_tr.get("paths", [])),
    "real semantic entity resolution seeds Dgraph traversal",
)
st, _, body = request("GET", f"/v1/graph/entities?semantic=true&q={urllib.parse.quote(alice)}")
sem_list = jbody(body)
check(
    st == 200 and any(e.get("id") == alice_id for e in sem_list.get("entities", [])),
    "real semantic entity list search",
)

st, _, body = request("POST", "/v1/graph/relations/batch-delete", {"ids": g_ids})
check(st == 200 and jbody(body).get("deleted") == 2, "real graph batch delete")
st, _, body = request("POST", "/v1/graph/traverse", {
    "entity": {"id": alice_id}, "depth": 2, "direction": "out", "limit": 10
})
check(st == 200 and jbody(body).get("paths") == [], "deleted relations removed from Dgraph traversal")

# --- Real async import with embedding + outbox ---

imp_src = f"real-import-{uuid.uuid4()}"
imp_text = f"Imported fact about quarterly planning {uuid.uuid4()}"
st, _, body = request("POST", "/v1/imports", {"kind": "memories", "memories": [
    {"text": imp_text, "source": imp_src},
    {"text": ""},
]})
imp = jbody(body)
check(st == 202 and imp.get("total") == 2, "real import enqueue")
done = wait_import(imp["id"])
check(
    done is not None and done.get("processed") == 1 and done.get("failed") == 1,
    "real import completes with per-item error",
)
st, _, body = request("GET", f"/v1/memories?source={imp_src}")
imported = jbody(body).get("memories", [])
check(len(imported) == 1 and imported[0]["text"] == imp_text, "imported memory persisted")
imp_pt = poll_point(imported[0]["id"], dense_nonzero)
check(imp_pt is not None and dense_nonzero(imp_pt), "imported memory indexed with real vector")

# --- Real batch deletes and cleanup worker ---

st, _, body = request("POST", "/v1/memories/batch-delete", {
    "ids": [target_id, distractor_id, old_id, new_id, imported[0]["id"]]
})
check(st == 200 and jbody(body).get("deleted") == 5, "real bulk memory delete")
st, _, body = request("POST", "/v1/documents/batch-delete", {"ids": [doc_id]})
check(st == 200 and jbody(body).get("deleted") == 1, "real bulk document delete")
check(wait_point_gone(target_id), "cleanup worker removes deleted memory point from Qdrant")
check(wait_point_gone(v3_chunks[0]), "cleanup worker removes deleted document chunk from Qdrant")

print(f"\nReal E2E test: {PASSED} checks OK")
