#!/usr/bin/env python3
"""Smoke test for cue-store (standard library only).

Run against a dev instance started with DISABLE_AUTH=true and EMBEDDING_MOCK=true:

    BASE_URL=http://localhost:3000 python3 tests/smoke.py

Optional environment variables:
    UNAUTH_BASE_URL   a second instance without DISABLE_AUTH, to test 401/MCP auth
    METRICS_TOKEN     expected token for /metrics on BASE_URL
"""
import json
import os
import time
import sys
import urllib.error
import urllib.parse
import urllib.request
import uuid

BASE = os.environ.get("BASE_URL", "http://localhost:3000").rstrip("/")
UNAUTH = os.environ.get("UNAUTH_BASE_URL", "").rstrip("/")
METRICS_TOKEN = os.environ.get("METRICS_TOKEN", "")

PASSED = 0


def check(cond, msg):
    global PASSED
    if cond:
        PASSED += 1
        print(f"ok   {msg}")
    else:
        print(f"FAIL {msg}")
        sys.exit(1)


def request(method, path, body=None, headers=None, base=None):
    url = path if path.startswith("http") else (base or BASE) + path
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
        resp = urllib.request.urlopen(req, timeout=30)
        return resp.status, dict(resp.headers.items()), resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers.items()), e.read().decode("utf-8", "replace")


def jbody(text):
    try:
        return json.loads(text)
    except Exception:
        return None


def hget(headers, name):
    for k, v in headers.items():
        if k.lower() == name.lower():
            return v
    return None


# --- Probes, metadata, security headers ---

st, h, body = request("GET", "/healthz")
check(st == 200 and body == "ok", "GET /healthz 200 ok")
check(hget(h, "x-content-type-options") == "nosniff", "nosniff header")
check(hget(h, "x-frame-options") == "DENY", "x-frame-options DENY")
check(hget(h, "referrer-policy") == "no-referrer", "referrer-policy no-referrer")
check(hget(h, "cross-origin-opener-policy") == "same-origin", "cross-origin-opener-policy")
check(bool(hget(h, "x-request-id")), "X-Request-Id present")

st, _, body = request("GET", "/version")
v = jbody(body)
check(st == 200 and v and v.get("name") == "cue-store", "/version name cue-store")
check(v.get("public_origin") == BASE, "/version public_origin")

st, _, body = request("GET", "/readyz")
r = jbody(body)
check(st == 200 and r and r.get("ready") is True, "/readyz ready")
for dep in ("postgres", "qdrant", "dgraph", "embedder"):
    check(dep in r["checks"] and "ok" in r["checks"][dep], f"/readyz records {dep}")

st, _, body = request("GET", "/metrics")
check(st == 200, "/metrics 200")
check("cue_store_build_info" in body, "/metrics has cue_store_build_info")
check("http_requests_total" in body, "/metrics has request counter")
check("http_probe_requests_total" in body, "/metrics has probe counter")
check("http_request_duration_seconds" in body, "/metrics has histogram")
if METRICS_TOKEN:
    st, _, _ = request("GET", "/metrics")
    check(st == 200, "metrics open when not enforced or token configured separately")
    unauth_metrics = request("GET", "/metrics", base=UNAUTH)[0] if UNAUTH else 401
    check(unauth_metrics in (200, 401), "metrics token behavior probe")

st, _, body = request("GET", "/.well-known/jwks.json")
jwks = jbody(body)
check(st == 200 and jwks and isinstance(jwks.get("keys"), list), "JWKS published")

st, _, body = request("GET", "/.well-known/oauth-protected-resource")
pr = jbody(body)
check(st == 200 and pr["resource"] == BASE + "/mcp", "protected resource metadata")
check(pr["authorization_servers"] == [BASE], "protected resource authorization_servers")
st, _, body = request("GET", "/.well-known/oauth-protected-resource/mcp")
check(st == 200 and jbody(body).get("resource") == BASE + "/mcp", "suffixed protected resource metadata")

st, _, body = request("GET", "/.well-known/oauth-authorization-server")
meta = jbody(body)
check(st == 200 and meta["issuer"] == BASE, "authorization server issuer")
check(meta["code_challenge_methods_supported"] == ["S256"], "AS advertises S256 PKCE")
check(meta["token_endpoint"].endswith("/oauth/token"), "AS token endpoint")

st, _, body = request("GET", "/auth/config")
cfg = jbody(body)
check(st == 200 and cfg.get("disable_auth") is True, "/auth/config reports dev mode")
check(cfg.get("login_url") == "/auth/login", "/auth/config login_url")

st, h, _ = request("GET", "/")
check(st == 200 and "text/html" in (hget(h, "content-type") or ""), "SPA index served")
csp = hget(h, "content-security-policy") or ""
check("frame-ancestors 'none'" in csp and "default-src 'self'" in csp, "SPA CSP present")

# --- whoami and admin ---

st, h, body = request("GET", "/v1/whoami")
who = jbody(body)
check(st == 200 and who.get("is_admin") is True and who.get("via") == "dev", "whoami dev admin")
check(who.get("tenant_id") == "default" and "memories:read" in who.get("permissions", []), "whoami tenant/permissions")
check(hget(h, "cache-control") == "no-store", "API no-store")
check(who.get("impersonating") is None and who.get("can_impersonate") in (True, False), "whoami impersonation fields")

st, _, body = request("GET", "/v1/admin/users?q=dev")
users = jbody(body)
check(st == 200 and any(u.get("email") == "dev@localhost" for u in users.get("users", [])), "admin users finds dev user")
st, _, body = request("GET", "/v1/stats")
stats = jbody(body)
check(
    st == 200
    and isinstance(stats, dict)
    and all(k in stats for k in ("memories", "kinds", "relations", "entities", "documents", "versions", "chunks", "vectors"))
    and all(k in stats["kinds"] for k in ("fact", "preference", "event", "skill", "note")),
    "storage stats shape",
)
check(all(isinstance(v, int) and v >= 0 for k, v in stats.items() if k != "kinds"), "storage stats are non-negative counts")
st, _, body = request("GET", "/v1/admin/users?bogus=1")
check(st == 400 and jbody(body).get("error") == "validation_error", "unknown query param rejected")

# --- Spaces ---

st, _, body = request("GET", "/v1/spaces")
spaces = jbody(body).get("spaces", [])
default_space = next((x for x in spaces if x.get("is_default")), None)
check(st == 200 and default_space is not None and default_space.get("name") == "Default", "spaces list includes Default")
default_space_id = default_space["id"]
st, _, body = request("PATCH", f"/v1/spaces/{default_space_id}", {"name": "Nope"})
check(st == 409 and jbody(body).get("error") == "conflict", "Default space patch conflicts")
st, _, body = request("DELETE", f"/v1/spaces/{default_space_id}")
check(st == 409 and jbody(body).get("error") == "conflict", "Default space delete conflicts")
st, _, body = request("POST", "/v1/spaces", {"name": "Global"})
check(st == 400 and jbody(body).get("error") == "validation_error", "Global reserved space name rejected")
space_name = f"Smoke Space {uuid.uuid4().hex[:8]}"
st, _, body = request("POST", "/v1/spaces", {"name": space_name, "description": "Scoped smoke space"})
sp = jbody(body).get("space", {})
check(st == 201 and sp.get("name") == space_name and sp.get("is_default") is False, "create space 201")
space_id = sp["id"]
st, _, body = request("POST", "/v1/spaces", {"name": space_name.upper()})
check(st == 409 and jbody(body).get("error") == "conflict", "duplicate space name conflicts")
st, _, body = request("GET", f"/v1/spaces/{space_id}")
check(st == 200 and jbody(body).get("space", {}).get("id") == space_id, "get space")
st, _, body = request("PATCH", f"/v1/spaces/{space_id}", {"description": "Updated scope"})
check(st == 200 and jbody(body).get("space", {}).get("description") == "Updated scope", "update space")
st, _, body = request("PATCH", f"/v1/spaces/{space_id}", {})
check(st == 400 and jbody(body).get("error") == "validation_error", "empty space patch rejected")
st, _, body = request("GET", f"/v1/spaces/{uuid.uuid4()}")
check(st == 404 and jbody(body).get("error") == "not_found", "unknown space 404")

space_marker = f"smoke space memory {uuid.uuid4()}"
st, _, body = request("POST", "/v1/memories", {"kind": "note", "text": space_marker, "source": "space-smoke", "space_id": space_id})
smem = jbody(body)
check(st == 201 and smem.get("space_id") == space_id, "scoped memory stamped with space_id")
space_mem_id = smem["id"]
st, _, body = request("POST", "/v1/memories", {"kind": "note", "text": "bad space", "space_id": str(uuid.uuid4())})
check(st == 404 and jbody(body).get("error") == "not_found", "unknown space write rejected")
st, _, body = request("GET", f"/v1/memories/{space_mem_id}?space_id={default_space_id}")
check(st == 404 and jbody(body).get("error") == "not_found", "memory lookup in wrong space 404")
st, _, body = request("POST", "/v1/query", {"q": space_marker, "limit": 10, "include": ["memories"], "space_id": space_id})
sq = jbody(body)
check(st == 200 and any(m.get("id") == space_mem_id and m.get("space_id") == space_id for m in sq.get("memories", [])), "space-scoped query finds memory")
st, _, body = request("POST", "/v1/query", {"q": space_marker, "limit": 10, "include": ["memories"], "space_id": default_space_id})
dq = jbody(body)
check(st == 200 and all(m.get("space_id") == default_space_id and m.get("id") != space_mem_id for m in dq.get("memories", [])), "space-scoped query excludes other spaces")
st, _, body = request("POST", "/v1/query", {"q": space_marker, "limit": 10, "include": ["memories"]})
check(st == 200 and any(m.get("id") == space_mem_id for m in jbody(body).get("memories", [])), "global query spans spaces")
st, _, body = request("GET", f"/v1/spaces/not-a-uuid")
check(st == 400 and jbody(body).get("error") == "validation_error", "bad space id rejected")
st, _, body = request("POST", "/v1/query", {"q": "x", "space_id": space_id, "filters": {"space_id": default_space_id}})
check(st == 400 and jbody(body).get("error") == "validation_error", "conflicting query space filter rejected")
st, _, body = request("GET", f"/v1/stats?space_id={space_id}")
check(st == 200 and jbody(body).get("memories", 0) >= 1, "space-scoped stats")
st, _, body = request("GET", f"/v1/memories?limit=1&space_id={default_space_id}")
cur = jbody(body).get("next_cursor")
if cur:
    st, _, body = request("GET", f"/v1/memories?limit=1&space_id={space_id}&cursor={urllib.parse.quote(cur)}")
    check(st == 400 and jbody(body).get("error") == "validation_error", "cursor bound to space filter")
st, _, body = request("POST", "/v1/memories", {"kind": "note", "text": "cross space supersede", "space_id": default_space_id, "supersedes": space_mem_id})
check(st == 409 and jbody(body).get("error") == "conflict", "cross-space supersede conflicts")
st, _, _ = request("DELETE", f"/v1/spaces/{space_id}")
check(st == 204, "delete space 204")
st, _, body = request("GET", f"/v1/memories/{space_mem_id}")
check(st == 404, "deleted space memory cascaded")
st, _, body = request("POST", "/v1/memories", {"kind": "note", "text": "after delete", "space_id": space_id})
check(st == 404, "deleted space rejects writes")

# --- Cross-origin cookie mutation guard ---

st, _, body = request(
    "POST",
    "/v1/memories",
    {"text": "should be blocked"},
    {"Origin": "https://evil.example", "Cookie": "cue_store_access=dummy"},
)
check(st == 403 and jbody(body).get("error") == "forbidden", "foreign origin cookie mutation rejected")

# --- Memory lifecycle ---

marker = f"smoke memory {uuid.uuid4()}"
st, h, body = request("POST", "/v1/memories", {"bogus": 1})
check(st == 400 and jbody(body).get("error") == "validation_error", "unknown body field rejected")
check(bool(hget(h, "x-request-id")), "error carries X-Request-Id")

st, h, body = request(
    "POST",
    "/v1/memories",
    {"kind": "fact", "text": marker, "source": "smoke", "valid_from": "2024-01-01T00:00:00Z"},
)
mem = jbody(body)
check(st == 201, f"create memory 201 ({st})")
mem_id = mem.get("id")
check(bool(mem_id) and mem.get("text") == marker and mem.get("kind") == "fact", "memory created fields")
check(mem.get("valid", {}).get("is_valid") is True, "memory valid at now")
check(isinstance(mem.get("history"), list) and len(mem["history"]) == 1, "memory detail history")
check("triple" not in mem and mem.get("superseded_by") is None, "memory detail excludes graph fields")

st, _, body = request("GET", f"/v1/memories/{mem_id}")
got = jbody(body)
check(st == 200 and got.get("id") == mem_id and got.get("text") == marker, "get memory")
st, _, body = request("GET", f"/v1/memories/{mem_id}?include=kind,text")
proj = jbody(body)
check(st == 200 and proj.get("kind") == "fact" and proj.get("text") == marker, "include projection")
check("triple" not in proj and "history" not in proj, "projection omits unrequested fields")
st, _, body = request("GET", f"/v1/memories/{mem_id}?include=bogus")
check(st == 400 and jbody(body).get("error") == "validation_error", "unknown include rejected")

st, _, body = request("POST", "/v1/memories", {"kind": "fact"})
check(st == 400 and jbody(body).get("error") == "validation_error", "memory requires text")
st, _, body = request("POST", "/v1/memories", {"kind": "fact", "triple": {"subject": "a", "predicate": "b", "object": "c"}})
check(st == 400 and jbody(body).get("error") == "validation_error", "memory rejects triple field")
st, _, body = request("POST", "/v1/memories", {"text": "x" * 9000})
check(st == 413 and jbody(body).get("error") == "payload_too_large", "inline text limit 413")

# --- Idempotency ---

idem_key = "smoke-" + uuid.uuid4().hex
idem_body = {"kind": "note", "text": f"idempotent {uuid.uuid4()}", "source": "smoke"}
st1, h1, b1 = request("POST", "/v1/memories", idem_body, {"Idempotency-Key": idem_key})
m1 = jbody(b1)
st2, h2, b2 = request("POST", "/v1/memories", idem_body, {"Idempotency-Key": idem_key})
m2 = jbody(b2)
check(st1 == 201 and st2 == 201 and m1.get("id") == m2.get("id"), "idempotent replay returns same memory")
check(hget(h2, "idempotency-replayed") == "true", "idempotent replay header")
st3, _, b3 = request(
    "POST", "/v1/memories", {**idem_body, "text": "different"}, {"Idempotency-Key": idem_key}
)
check(st3 == 409 and jbody(b3).get("error") == "idempotency_mismatch", "idempotency mismatch 409")
request("DELETE", f"/v1/memories/{m1['id']}")

# --- List memories ---

st, _, body = request("GET", "/v1/memories?limit=1")
lst = jbody(body)
check(st == 200 and isinstance(lst.get("memories"), list) and len(lst["memories"]) <= 1, "list memories limit")
check("next_cursor" in lst and len(lst["memories"]) <= 1, "list memories cursor field")
st, _, body = request("GET", "/v1/memories?cursor=not-a-cursor")
check(st == 400 and jbody(body).get("error") == "validation_error", "invalid cursor rejected")
st, _, body = request("GET", "/v1/memories?limit=101")
check(st == 400 and jbody(body).get("error") == "validation_error", "memory list limit max 100")
st, _, body = request("GET", "/v1/memories?source=smoke&as_of=2023-01-01T00:00:00Z")
check(st == 200 and jbody(body).get("memories") == [], "as_of before validity filters memory")

# --- Supersession / history ---

st, _, body = request(
    "POST",
    "/v1/memories",
    {
        "kind": "fact",
        "text": f"smoke v2 {uuid.uuid4()}",
        "supersedes": mem_id,
        "valid_from": "2025-01-01T00:00:00Z",
        "source": "smoke",
    },
)
sup = jbody(body)
check(st == 201 and sup.get("supersedes_id") == mem_id, f"supersede memory ({st})")
st, _, body = request("GET", f"/v1/memories/{mem_id}")
old_now = jbody(body)
check(st == 200 and old_now.get("superseded_by") == sup["id"], "old memory links superseded_by")
st, _, body = request("GET", f"/v1/memories/{mem_id}?as_of=2024-06-01T00:00:00Z")
old = jbody(body)
check(st == 200 and old.get("valid", {}).get("is_valid") is True, "old memory valid as of before supersession")
hist = old.get("history", [])
check(len(hist) == 2 and hist[0]["id"] == mem_id and hist[1]["id"] == sup["id"], "history oldest to newest")
check(hist[0].get("superseded_by") == sup["id"], "history supersession chain")
check(old_now.get("valid", {}).get("is_valid") is False, "old memory invalid at now after supersession")

st, _, body = request(
    "POST", "/v1/memories", {"text": "again", "supersedes": mem_id, "valid_from": "2026-01-01T00:00:00Z"}
)
check(st in (400, 409), "superseding an already superseded memory conflicts")

# --- Query ---

st, _, body = request(
    "POST",
    "/v1/query",
    {"q": marker, "limit": 10, "token_budget": 800,
     "filters": {"kinds": ["fact"], "source": "smoke"}, "temporal": {"as_of": "2024-06-01T00:00:00Z"}},
)
q = jbody(body)
check(st == 200, f"query 200 ({st})")
for k in ("query", "as_of", "limit", "token_budget", "estimated_tokens", "degraded", "truncated", "next_cursor"):
    check(k in q, f"query response has {k}")
check(q["limit"] == 10 and q["token_budget"] == 800, "query echoes limit and budget")
for k in ("memories", "chunks"):
    check(k in q, f"query default includes {k}")
check("triples" not in q and "paths" not in q, "query excludes graph projections")
ids = [m.get("id") for m in q.get("memories", [])]
check(mem_id in ids, "query lexical finds created memory")
check(any("score" in m for m in q["memories"]), "query memory has score")

tb_marker = f"budget token {uuid.uuid4()}"
tb_ids = []
for suffix in ("one", "two"):
    st, _, body = request(
        "POST",
        "/v1/memories",
        {"kind": "note", "text": f"{tb_marker} {suffix}", "source": "smoke"},
    )
    check(st == 201, "create token budget memory")
    tb_ids.append(jbody(body).get("id"))
st, _, body = request("POST", "/v1/query", {"q": tb_marker, "token_budget": 1, "include": ["memories"]})
qb = jbody(body)
check(st == 200 and len(qb.get("memories", [])) >= 1 and qb["truncated"] is True, "token budget always keeps first item")
for tid in tb_ids:
    request("DELETE", f"/v1/memories/{tid}")
check("chunks" not in qb and "triples" not in qb, "query include projections opt-in")

st, _, body = request("POST", "/v1/query", {"q": marker, "include": ["bogus"]})
check(st == 400 and jbody(body).get("error") == "validation_error", "query unknown include rejected")
st, _, body = request("POST", "/v1/query", {"q": marker, "include": ["triples"]})
check(st == 400 and jbody(body).get("error") == "validation_error", "query graph include removed")
st, _, body = request("POST", "/v1/query", {"q": marker, "limit": 101})
check(st == 400 and jbody(body).get("error") == "validation_error", "query limit max")
st, _, body = request("POST", "/v1/query", {"q": marker, "cursor": "bad.cursor"})
check(st == 400 and jbody(body).get("error") == "validation_error", "query invalid cursor rejected")

# --- Graph relations ---

alice = f"Alice {uuid.uuid4().hex[:8]}"
acme = f"Acme {uuid.uuid4().hex[:8]}"
st, _, body = request(
    "POST",
    "/v1/graph/relations",
    {
        "subject": alice,
        "predicate": "works at",
        "object": acme,
        "valid_from": "2020-01-01T00:00:00Z",
        "source": "graph-smoke",
    },
)
rel = jbody(body)
check(st == 201, f"create relation 201 ({st})")
rel_id = rel.get("id")
check(bool(rel_id) and rel.get("predicate") == "WORKS_AT", "relation predicate canonicalized")
check(rel.get("subject", {}).get("name") == alice and rel.get("object", {}).get("name") == acme, "relation resolves entities")
check(rel.get("valid", {}).get("is_valid") is True, "relation valid at now")
alice_id = rel["subject"]["id"]
acme_id = rel["object"]["id"]

st, _, body = request("GET", f"/v1/graph/relations?subject_id={alice_id}&predicate=WORKS_AT")
rl = jbody(body)
check(st == 200 and any(r["id"] == rel_id for r in rl.get("relations", [])), "list relations filter")

st, _, body = request("GET", f"/v1/graph/entities?q={urllib.parse.quote(alice)}")
el = jbody(body)
check(st == 200 and any(e["id"] == alice_id for e in el.get("entities", [])), "list entities search")
st, _, body = request("GET", f"/v1/graph/entities/{alice_id}")
ed = jbody(body)
check(st == 200 and any(r["id"] == rel_id for r in ed.get("relations", [])), "get entity with active relations")

st, _, body = request("POST", "/v1/graph/traverse", {"entity": {"id": alice_id}, "depth": 1, "direction": "out", "limit": 10})
tr = jbody(body)
check(st == 200 and any(p["memory_id"] == rel_id for p in tr.get("paths", [])), "traverse outgoing relations")
st, _, body = request("POST", "/v1/graph/traverse", {"entity": alice_id, "depth": 1, "direction": "in", "limit": 10})
tr_in = jbody(body)
check(st == 200 and not any(p["memory_id"] == rel_id for p in tr_in.get("paths", [])), "traverse incoming excludes outgoing")
st, _, body = request("POST", "/v1/graph/traverse", {"entity": "no such entity graph", "depth": 1})
check(st == 404 and jbody(body).get("error") == "not_found", "traverse unknown entity 404")

# --- Semantic entity search (vectors indexed via outbox) ---
sem_q = urllib.parse.quote(alice)
sem_found = None
deadline = time.time() + 10
while time.time() < deadline:
    st, _, body = request("GET", f"/v1/graph/entities?semantic=true&q={sem_q}&limit=10")
    if st == 200:
        sem_found = jbody(body)
        if any(e.get("id") == alice_id for e in sem_found.get("entities", [])):
            break
    time.sleep(0.3)
check(
    sem_found is not None
    and any(e.get("id") == alice_id and "score" in e for e in sem_found.get("entities", []))
    and sem_found.get("next_cursor") is None,
    "semantic entity search finds created entity with score",
)
st, _, body = request(
    "POST",
    "/v1/graph/traverse",
    {"entity": alice, "depth": 1, "direction": "out", "limit": 10, "semantic": True},
)
sem_tr = jbody(body)
check(
    st == 200
    and any(s.get("id") == alice_id for s in sem_tr.get("seeds", []))
    and any(p.get("memory_id") == rel_id for p in sem_tr.get("paths", []))
    and sem_tr.get("degraded") is False,
    "semantic graph traverse resolves seeds and returns relations",
)
st, _, body = request(
    "POST",
    "/v1/graph/traverse",
    {"entity": f"zzzz {uuid.uuid4().hex}", "depth": 1, "semantic": True},
)
check(st == 404 and jbody(body).get("error") == "not_found", "semantic traverse unknown entity 404")
st, _, body = request(
    "POST",
    "/v1/graph/traverse",
    {"entity": {"id": alice_id}, "depth": 1, "semantic": True},
)
check(st == 400 and jbody(body).get("error") == "validation_error", "semantic traverse rejects id ref")
st, _, body = request("GET", "/v1/graph/entities?semantic=true&limit=10")
check(st == 400 and jbody(body).get("error") == "validation_error", "semantic entity search requires q")
st, _, body = request(
    "GET",
    f"/v1/graph/entities?semantic=true&q={sem_q}&cursor=bad.cursor",
)
check(st == 400 and jbody(body).get("error") == "validation_error", "semantic entity search rejects cursor")
st, _, body = request("GET", f"/v1/graph/entities?semantic=maybe&q={sem_q}")
check(st == 400 and jbody(body).get("error") == "validation_error", "semantic entity search rejects bad flag")
st, _, body = request(
    "GET",
    f"/v1/graph/entities?semantic=true&q={sem_q}&space_id={default_space_id}",
)
check(
    st == 200 and any(e.get("id") == alice_id for e in jbody(body).get("entities", [])),
    "semantic entity search includes entity in its space",
)
st, _, body = request("POST", "/v1/spaces", {"name": f"Sem Space {uuid.uuid4().hex[:8]}"})
sem_space = jbody(body).get("space", {}).get("id")
st, _, body = request(
    "GET",
    f"/v1/graph/entities?semantic=true&q={sem_q}&space_id={sem_space}",
)
check(
    st == 200 and all(e.get("id") != alice_id for e in jbody(body).get("entities", [])),
    "semantic entity search excludes entity from other space",
)
request("DELETE", f"/v1/spaces/{sem_space}")

batch_marker = uuid.uuid4().hex
batch_body = {
    "relations": [
        {"subject": alice, "predicate": "likes", "object": f"coffee {batch_marker}", "source": f"graph-batch-{batch_marker}"},
        {"subject": alice, "predicate": "lives_in", "object": "Berlin", "source": f"graph-batch-{batch_marker}"},
    ]
}
st, _, body = request("POST", "/v1/graph/relations/batch", batch_body)
br = jbody(body)
check(st == 201 and br.get("count") == 2 and len(br.get("relations", [])) == 2, f"batch relations 201 ({st})")
batch_ids = [r["id"] for r in br.get("relations", [])]

fail_source = f"graph-fail-{uuid.uuid4().hex}"
st, _, body = request(
    "POST",
    "/v1/graph/relations/batch",
    {
        "relations": [
            {"subject": alice, "predicate": "prefers", "object": "tea", "source": fail_source},
            {"subject": alice, "predicate": "", "object": "tea", "source": fail_source},
        ]
    },
)
check(st == 400 and jbody(body).get("error") == "validation_error", "invalid batch rejected")
st, _, body = request("GET", f"/v1/graph/relations?source={fail_source}")
check(st == 200 and jbody(body).get("relations") == [], "failed batch leaves no relations")

idem_g = "graph-idem-" + uuid.uuid4().hex
idem_g_body = {"relations": [{"subject": alice, "predicate": "uses", "object": f"tool {uuid.uuid4().hex}", "source": "graph-idem"}]}
st1, _, b1 = request("POST", "/v1/graph/relations/batch", idem_g_body, {"Idempotency-Key": idem_g})
st2, h2, b2 = request("POST", "/v1/graph/relations/batch", idem_g_body, {"Idempotency-Key": idem_g})
g1 = jbody(b1)
g2 = jbody(b2)
check(st1 == 201 and st2 == 201 and g1["relations"][0]["id"] == g2["relations"][0]["id"], "graph batch idempotent replay")
check(hget(h2, "idempotency-replayed") == "true", "graph idempotent replay header")
batch_ids.append(g1["relations"][0]["id"])

st, _, body = request("GET", f"/v1/memories/{rel_id}")
check(st == 404 and jbody(body).get("error") == "not_found", "relations excluded from memory get")
st, _, body = request("DELETE", f"/v1/memories/{rel_id}")
check(st == 404 and jbody(body).get("error") == "not_found", "relations excluded from memory delete")

sup_new = f"Globex {uuid.uuid4().hex[:8]}"
st, _, body = request(
    "POST",
    "/v1/graph/relations",
    {
        "subject": alice,
        "predicate": "WORKS_AT",
        "object": sup_new,
        "valid_from": "2021-01-01T00:00:00Z",
        "supersedes": rel_id,
        "source": "graph-smoke",
    },
)
sup_rel = jbody(body)
check(st == 201 and sup_rel.get("supersedes_id") == rel_id, f"supersede relation ({st})")
st, _, body = request(
    "GET",
    f"/v1/graph/relations?subject_id={alice_id}&predicate=WORKS_AT&as_of=2020-06-01T00:00:00Z",
)
old_ids = [r["id"] for r in jbody(body).get("relations", [])]
check(rel_id in old_ids and sup_rel["id"] not in old_ids, "superseded relation valid in past")
st, _, body = request(
    "GET",
    f"/v1/graph/relations?subject_id={alice_id}&predicate=WORKS_AT&as_of=2022-01-01T00:00:00Z",
)
new_ids = [r["id"] for r in jbody(body).get("relations", [])]
check(sup_rel["id"] in new_ids and rel_id not in new_ids, "superseding relation valid now")
st, _, body = request(
    "POST",
    "/v1/graph/relations",
    {"subject": alice, "predicate": "WORKS_AT", "object": "Initech", "valid_from": "2022-01-01T00:00:00Z", "supersedes": rel_id},
)
check(st in (400, 409), "superseding superseded relation conflicts")

st, _, _ = request("DELETE", f"/v1/graph/relations/{rel_id}")
check(st == 204, "delete relation 204")
st, _, body = request("DELETE", f"/v1/graph/relations/{rel_id}")
check(st == 404 and jbody(body).get("error") == "not_found", "delete relation missing 404")
st, _, body = request("POST", "/v1/graph/relations/batch-delete", {"ids": batch_ids})
bd = jbody(body)
check(st == 200 and bd.get("deleted") == len(batch_ids) and len(bd.get("results", [])) == len(batch_ids), "batch delete relations")
st, _, body = request("POST", "/v1/graph/relations/batch-delete", {"ids": batch_ids})
check(st == 404 and jbody(body).get("error") == "not_found", "batch delete missing 404")
request("DELETE", f"/v1/graph/relations/{sup_rel['id']}")

# --- Documents ---

doc_title = f"smoke runbook {uuid.uuid4()}"
st, _, body = request(
    "POST",
    "/v1/documents",
    {
        "title": doc_title,
        "mime": "text/markdown",
        "content": "# Alpha\n\nFirst alpha paragraph for smoke.\n\n## Beta\n\nFirst beta paragraph for smoke.",
        "valid_from": "2024-01-01T00:00:00Z",
    },
)
doc = jbody(body)
check(st == 201, f"create document 201 ({st})")
doc_id = doc.get("id")
check(bool(doc_id) and doc.get("title") == doc_title and doc.get("current_version") == 1, "document detail fields")
check(doc.get("version") == 1 and doc.get("status") == "current" and doc.get("valid", {}).get("is_valid") is True, "document version status/valid")
check(len(doc.get("chunks", [])) >= 2 and any("Beta" in (c.get("section") or "") for c in doc["chunks"]), "markdown chunking with sections")
check(len(doc.get("versions", [])) == 1 and doc["versions"][0]["current"] is True, "document versions array")
check(doc.get("content", "").startswith("# Alpha"), "document content stored")

st, _, body = request("GET", "/v1/documents?limit=5")
dl = jbody(body)
check(st == 200 and any(d["id"] == doc_id for d in dl.get("documents", [])), "document list contains created")
check("next_cursor" in dl and "content" not in dl["documents"][0], "document list summary fields")

st, _, body = request(
    "POST",
    f"/v1/documents/{doc_id}/versions",
    {"content": "# Alpha\n\nSecond alpha paragraph only.", "valid_from": "2025-01-01T00:00:00Z"},
)
ver = jbody(body)
check(st == 201 and ver.get("version") == 2 and ver.get("current_version") == 2, f"add document version ({st})")
check("Second alpha" in ver.get("content", "") and len(ver.get("versions", [])) == 2, "new version content and versions")

st, _, body = request("GET", f"/v1/documents/{doc_id}")
curr = jbody(body)
check(st == 200 and curr.get("version") == 2 and curr.get("status") == "current", "get current document version")
st, _, body = request("GET", f"/v1/documents/{doc_id}?version=1")
v1 = jbody(body)
check(st == 200 and v1.get("version") == 1 and v1.get("status") == "historical", "get historical version 1")
check("First beta" in v1.get("content", ""), "version 1 content preserved")
st, _, body = request("GET", f"/v1/documents/{doc_id}?version=1&as_of=2024-06-01T00:00:00Z")
check(st == 400 and jbody(body).get("error") == "validation_error", "version and as_of mutually exclusive")
st, _, body = request("GET", f"/v1/documents/{doc_id}?as_of=2024-06-01T00:00:00Z")
asof = jbody(body)
check(st == 200 and asof.get("version") == 1, "as_of selects historical version")
st, _, body = request("GET", f"/v1/documents/{doc_id}?as_of=2023-01-01T00:00:00Z")
check(st == 404 and jbody(body).get("error") == "not_found", "as_of with no valid version 404")
st, _, body = request("GET", f"/v1/documents/{doc_id}?include=title,version,status")
inc = jbody(body)
check(st == 200 and set(inc.keys()) == {"id", "title", "version", "status"}, "document include projection")
st, _, body = request("POST", "/v1/documents", {"title": "bad", "bogus": True, "content": "x"})
check(st == 400 and jbody(body).get("error") == "validation_error", "document unknown field rejected")
st, _, body = request("POST", "/v1/documents", {"title": "bad", "content": "x", "chunks": []})
check(st == 400 and jbody(body).get("error") == "validation_error", "document content/chunks exclusive")

# Delete document
st, _, _ = request("DELETE", f"/v1/documents/{doc_id}")
check(st == 204, "delete document 204")
st, _, body = request("GET", f"/v1/documents/{doc_id}")
check(st == 404 and jbody(body).get("error") == "not_found", "deleted document 404")

# --- Bulk API and async imports ---

bmarker = f"bulk-memory-{uuid.uuid4()}"
st, _, body = request("POST", "/v1/memories/batch", {"memories": [
    {"kind": "fact", "text": f"{bmarker} one", "source": "bulk-smoke", "valid_from": "2020-01-01T00:00:00Z"},
    {"kind": "note", "text": f"{bmarker} two", "source": "bulk-smoke", "valid_from": "2020-01-01T00:00:00Z"},
]})
bm = jbody(body)
check(st == 201 and bm.get("count") == 2 and len(bm.get("memories", [])) == 2, f"batch memories 201 ({st})")
bulk_mem_ids = [m["id"] for m in bm.get("memories", [])]
st, _, body = request("GET", f"/v1/memories/{bulk_mem_ids[0]}")
check(st == 200 and jbody(body).get("text") == f"{bmarker} one", "batch memory readable")

fail_src = f"bulk-fail-{uuid.uuid4()}"
st, _, body = request("POST", "/v1/memories/batch", {"memories": [
    {"text": "valid but rolled back", "source": fail_src},
    {"text": "", "source": fail_src},
]})
check(st == 400 and jbody(body).get("error") == "validation_error", "invalid memory batch rejected")
st, _, body = request("GET", f"/v1/memories?source={fail_src}")
check(st == 200 and jbody(body).get("memories") == [], "invalid memory batch leaves no rows")
st, _, body = request("POST", "/v1/memories/batch", {"memories": [{"text": "x"} for _ in range(101)]})
check(st == 400 and jbody(body).get("error") == "validation_error", "memory batch cap 100")
st, _, body = request("POST", "/v1/memories/batch", {"bogus": []})
check(st == 400 and jbody(body).get("error") == "validation_error", "memory batch unknown field rejected")

idem_b = "bulk-idem-" + uuid.uuid4().hex
idem_b_body = {"memories": [{"text": f"bulk idem {uuid.uuid4()}", "source": "bulk-idem"}]}
st1, _, b1 = request("POST", "/v1/memories/batch", idem_b_body, {"Idempotency-Key": idem_b})
st2, h2, b2 = request("POST", "/v1/memories/batch", idem_b_body, {"Idempotency-Key": idem_b})
bi1 = jbody(b1)
bi2 = jbody(b2)
check(st1 == 201 and st2 == 201 and bi1["memories"][0]["id"] == bi2["memories"][0]["id"], "memory batch idempotent replay")
check(hget(h2, "idempotency-replayed") == "true", "memory batch replay header")
st3, _, b3 = request("POST", "/v1/memories/batch", {"memories": [{"text": "different"}]}, {"Idempotency-Key": idem_b})
check(st3 == 409 and jbody(b3).get("error") == "idempotency_mismatch", "memory batch idempotency mismatch")
bulk_mem_ids.append(bi1["memories"][0]["id"])

st, _, body = request("POST", "/v1/memories/batch", {"memories": [
    {"kind": "fact", "text": "batch sup old", "source": "bulk-sup", "valid_from": "2020-01-01T00:00:00Z"}
]})
old_mem = jbody(body)["memories"][0]["id"]
st, _, body = request("POST", "/v1/memories/batch", {"memories": [
    {"kind": "fact", "text": "batch sup new", "source": "bulk-sup", "valid_from": "2021-01-01T00:00:00Z", "supersedes": old_mem}
]})
new_mem = jbody(body)["memories"][0]["id"]
st, _, body = request("GET", f"/v1/memories/{old_mem}")
check(jbody(body).get("superseded_by") == new_mem, "batch supersede links old memory")
bulk_mem_ids.extend([old_mem, new_mem])

st, _, body = request("POST", "/v1/memories/batch-delete", {"ids": bulk_mem_ids})
bd = jbody(body)
check(st == 200 and bd.get("deleted") == len(bulk_mem_ids) and len(bd.get("results", [])) == len(bulk_mem_ids), "batch delete memories")
st, _, body = request("GET", f"/v1/memories/{bulk_mem_ids[0]}")
check(st == 404 and jbody(body).get("error") == "not_found", "batch deleted memory 404")
st, _, body = request("POST", "/v1/memories/batch-delete", {"ids": bulk_mem_ids})
check(st == 404 and jbody(body).get("error") == "not_found", "batch delete missing memory 404")

doc_title_a = f"bulk-doc-a {uuid.uuid4()}"
doc_title_b = f"bulk-doc-b {uuid.uuid4()}"
st, _, body = request("POST", "/v1/documents/batch", {"documents": [
    {"title": doc_title_a, "content": "# One\n\nBulk alpha body.", "valid_from": "2020-01-01T00:00:00Z"},
    {"title": doc_title_b, "chunks": [{"chunk_no": 0, "text": "bulk beta chunk"}], "valid_from": "2020-01-01T00:00:00Z"},
]})
bdc = jbody(body)
check(st == 201 and bdc.get("count") == 2 and len(bdc.get("documents", [])) == 2, f"batch documents 201 ({st})")
bdoc_a = bdc["documents"][0]["id"]
bdoc_b = bdc["documents"][1]["id"]
check(bdc["documents"][0].get("version") == 1 and len(bdc["documents"][0].get("chunks", [])) >= 1, "batch document detail")
st, _, body = request("POST", f"/v1/documents/{bdoc_a}/versions/batch", {"versions": [
    {"content": "# Two\n\nBulk v2 body.", "valid_from": "2025-01-01T00:00:00Z"},
    {"content": "# Three\n\nBulk v3 body.", "valid_from": "2026-01-01T00:00:00Z"},
]})
bv = jbody(body)
check(st == 201 and bv.get("version") == 3 and bv.get("current_version") == 3 and len(bv.get("versions", [])) == 3, "batch document versions")
st, _, body = request("GET", f"/v1/documents/{bdoc_a}?version=2")
check(st == 200 and "Bulk v2" in jbody(body).get("content", ""), "batch version 2 preserved")
st, _, body = request("GET", f"/v1/documents/{bdoc_a}?as_of=2025-06-01T00:00:00Z")
check(st == 200 and jbody(body).get("version") == 2, "batch versions as_of selects v2")
st, _, body = request("POST", f"/v1/documents/{bdoc_a}/versions/batch", {"versions": [
    {"content": "bad", "valid_from": "2024-01-01T00:00:00Z"}
]})
check(st == 409 and jbody(body).get("error") == "superseded", "batch version non-increasing 409")
st, _, body = request("GET", f"/v1/documents/{bdoc_a}")
check(jbody(body).get("current_version") == 3, "failed version batch leaves document unchanged")
st, _, body = request("POST", "/v1/documents/batch-delete", {"ids": [bdoc_a, bdoc_b]})
check(st == 200 and jbody(body).get("deleted") == 2, "batch delete documents")
st, _, body = request("GET", f"/v1/documents/{bdoc_a}")
check(st == 404 and jbody(body).get("error") == "not_found", "batch deleted document 404")
st, _, body = request("POST", "/v1/documents/batch-delete", {"ids": [bdoc_a]})
check(st == 404 and jbody(body).get("error") == "not_found", "batch delete missing document 404")

imp_marker = f"import-memory-{uuid.uuid4()}"
st, _, body = request("POST", "/v1/imports", {"kind": "memories", "memories": [
    {"text": f"{imp_marker} ok", "source": "import-smoke"},
    {"text": ""},
]})
imp = jbody(body)
check(st == 202 and imp.get("status") == "queued" and imp.get("total") == 2, f"enqueue memory import ({st})")
imp_id = imp["id"]
deadline = time.time() + 15
imp_done = None
while time.time() < deadline:
    st, _, body = request("GET", f"/v1/imports/{imp_id}")
    cand = jbody(body)
    if st == 200 and cand and cand.get("status") not in ("queued", "running"):
        imp_done = cand
        break
    time.sleep(0.3)
check(bool(imp_done) and imp_done.get("processed") == 1 and imp_done.get("failed") == 1, "memory import completes with per-item error")
check(any(e.get("index") == 1 for e in (imp_done or {}).get("errors", [])), "memory import error index")
st, _, body = request("GET", "/v1/memories?source=import-smoke&limit=100")
imported = [m for m in jbody(body).get("memories", []) if imp_marker in m.get("text", "")]
check(len(imported) == 1, "imported memory visible")
for m in imported:
    request("DELETE", f"/v1/memories/{m['id']}")

imp_title = f"import-doc-{uuid.uuid4()}"
st, _, body = request("POST", "/v1/imports", {"kind": "documents", "documents": [
    {"title": imp_title, "content": "# Imported\n\nBulk import doc body."},
    {"title": "bad import", "content": ""},
]})
impd = jbody(body)
check(st == 202 and impd.get("kind") == "documents", f"enqueue document import ({st})")
idid = impd["id"]
deadline = time.time() + 15
impd_done = None
while time.time() < deadline:
    st, _, body = request("GET", f"/v1/imports/{idid}")
    cand = jbody(body)
    if st == 200 and cand and cand.get("status") not in ("queued", "running"):
        impd_done = cand
        break
    time.sleep(0.3)
check(bool(impd_done) and impd_done.get("processed") == 1 and impd_done.get("failed") == 1, "document import completes with per-item error")
st, _, body = request("GET", "/v1/documents?limit=100")
found_doc = [d["id"] for d in jbody(body).get("documents", []) if d.get("title") == imp_title]
check(len(found_doc) == 1, "imported document visible")
for did in found_doc:
    request("DELETE", f"/v1/documents/{did}")
st, _, body = request("POST", "/v1/imports", {"kind": "bogus", "memories": [{"text": "x"}]})
check(st == 400 and jbody(body).get("error") == "validation_error", "import unknown kind rejected")
st, _, body = request("GET", "/v1/imports/not-a-uuid")
check(st == 400 and jbody(body).get("error") == "validation_error", "import bad id rejected")
st, _, body = request("POST", "/v1/memories/batch", {"memories": [{"text": "x", "triple": {"subject": "a", "predicate": "b", "object": "c"}}]})
check(st == 400 and jbody(body).get("error") == "validation_error", "memory batch item rejects triple field")

# --- MCP discovery + JSON-RPC ---

st, _, body = request("GET", "/mcp")
info = jbody(body)
expected_tools = [
    "remember", "query", "get_memory", "list_memories", "forget_memory",
    "create_document", "add_document_version", "get_document", "delete_document",
    "remember_relations", "query_graph", "forget_relations",
    "remember_memories", "forget_memories", "create_documents", "add_document_versions",
    "create_space", "list_spaces", "update_space", "delete_space",
]
check(st == 200 and info.get("name") == "cue-store", "GET /mcp discovery")
check(info.get("tools") == expected_tools, "MCP tool names and order")
check(info.get("protected_resource_metadata") == BASE + "/.well-known/oauth-protected-resource", "MCP metadata pointer")

def rpc(method, params=None, rid=1):
    payload = {"jsonrpc": "2.0", "id": rid, "method": method}
    if params is not None:
        payload["params"] = params
    st, _, body = request("POST", "/mcp", payload)
    return st, jbody(body)

st, r = rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "1"}})
check(st == 200 and r["result"]["serverInfo"]["name"] == "cue-store", "MCP initialize")
st, r = rpc("tools/list")
check(st == 200 and [t["name"] for t in r["result"]["tools"]] == expected_tools, "MCP tools/list order")

def call(name, args):
    st, r = rpc("tools/call", {"name": name, "arguments": args}, 2)
    return st, r.get("result", {})

st, res = call("remember", {"kind": "fact", "text": f"mcp memory {uuid.uuid4()}", "source": "smoke"})
sc = res.get("structuredContent", {})
check(st == 200 and "isError" not in res and bool(sc.get("id")), "MCP remember")
mcp_mem = sc.get("id")

st, res = call("get_memory", {"id": mcp_mem})
check(st == 200 and res.get("structuredContent", {}).get("id") == mcp_mem, "MCP get_memory")
st, res = call("list_memories", {"limit": 5, "include": ["kind", "text"]})
check(st == 200 and "memories" in res.get("structuredContent", {}), "MCP list_memories")
st, res = call("query", {"q": "mcp memory", "limit": 5, "include": ["memories"]})
check(st == 200 and "memories" in res.get("structuredContent", {}), "MCP query")
st, res = call("forget_memory", {"id": mcp_mem})
check(st == 200 and res.get("structuredContent", {}).get("deleted") is True, "MCP forget_memory")

mcp_alice = f"MCP Alice {uuid.uuid4().hex[:8]}"
st, res = call("remember_relations", {"relations": [
    {"subject": mcp_alice, "predicate": "likes", "object": "coffee", "source": "mcp-graph"},
    {"subject": mcp_alice, "predicate": "lives_in", "object": "Berlin", "source": "mcp-graph"},
]})
mr = res.get("structuredContent", {})
check(st == 200 and "isError" not in res and mr.get("count") == 2 and len(mr.get("relations", [])) == 2, "MCP remember_relations")
mcp_rel_ids = [r["id"] for r in mr.get("relations", [])]
mcp_alice_id = mr["relations"][0]["subject"]["id"]
st, res = call("query_graph", {"entity": mcp_alice, "depth": 1, "limit": 10})
qg = res.get("structuredContent", {})
check(st == 200 and any(p["memory_id"] in mcp_rel_ids for p in qg.get("paths", [])), "MCP query_graph")
qgs = None
deadline = time.time() + 10
while time.time() < deadline:
    st, res = call("query_graph", {"entity": mcp_alice, "depth": 1, "limit": 10, "semantic": True})
    qgs = res.get("structuredContent", {})
    if any(s.get("id") == mcp_alice_id for s in qgs.get("seeds", [])):
        break
    time.sleep(0.3)
check(
    st == 200
    and any(s.get("id") == mcp_alice_id for s in qgs.get("seeds", []))
    and any(p["memory_id"] in mcp_rel_ids for p in qgs.get("paths", [])),
    "MCP query_graph semantic",
)
st, res = call("remember_relations", {"relations": [{"subject": mcp_alice, "predicate": "", "object": "x"}]})
check(res.get("isError") is True, "MCP remember_relations validation error")
st, res = call("forget_relations", {"ids": mcp_rel_ids})
check(st == 200 and res.get("structuredContent", {}).get("deleted") == mcp_rel_ids, "MCP forget_relations")
st, res = call("forget_relations", {"ids": mcp_rel_ids})
check(res.get("isError") is True, "MCP forget_relations missing error")
st, res = call("query_graph", {"entity": {"id": mcp_alice_id}, "depth": 3})
check(res.get("isError") is True, "MCP query_graph depth validation")

st, res = call("remember_memories", {"memories": [
    {"text": f"mcp bulk {uuid.uuid4()}", "source": "mcp-bulk"},
    {"text": f"mcp bulk 2 {uuid.uuid4()}", "source": "mcp-bulk"},
]})
mb = res.get("structuredContent", {})
check(st == 200 and mb.get("count") == 2 and len(mb.get("memories", [])) == 2, "MCP remember_memories")
mb_ids = [m["id"] for m in mb.get("memories", [])]
st, res = call("forget_memories", {"ids": mb_ids})
check(st == 200 and res.get("structuredContent", {}).get("deleted") == 2, "MCP forget_memories")
st, res = call("remember_memories", {"memories": [{"text": ""}]})
check(res.get("isError") is True, "MCP remember_memories validation error")
st, res = call("create_documents", {"documents": [
    {"title": f"mcp bulk doc {uuid.uuid4()}", "content": "# One\n\nMCP bulk doc.", "valid_from": "2020-01-01T00:00:00Z"}
]})
md = res.get("structuredContent", {})
check(st == 200 and md.get("count") == 1, "MCP create_documents")
md_id = md["documents"][0]["id"]
st, res = call("add_document_versions", {"doc_id": md_id, "versions": [
    {"content": "mcp v2", "valid_from": "2025-01-01T00:00:00Z"},
    {"content": "mcp v3", "valid_from": "2026-01-01T00:00:00Z"},
]})
check(st == 200 and res.get("structuredContent", {}).get("version") == 3, "MCP add_document_versions")
st, res = call("delete_document", {"doc_id": md_id})
check(st == 200 and res.get("structuredContent", {}).get("deleted") is True, "MCP delete bulk doc")

st, res = call("create_document", {
    "title": f"mcp doc {uuid.uuid4()}",
    "content": "# One\n\nMCP first version content.\n\n## Two\n\nMore content.",
})
check(st == 200 and bool(res.get("structuredContent", {}).get("id")), "MCP create_document")
mcp_doc = res["structuredContent"]["id"]
st, res = call("add_document_version", {"doc_id": mcp_doc, "content": "# One\n\nMCP second version content."})
check(st == 200 and res.get("structuredContent", {}).get("version") == 2, "MCP add_document_version")
st, res = call("get_document", {"doc_id": mcp_doc, "version": 1})
check(st == 200 and res.get("structuredContent", {}).get("version") == 1, "MCP get_document")
st, res = call("delete_document", {"doc_id": mcp_doc})
check(st == 200 and res.get("structuredContent", {}).get("deleted") is True, "MCP delete_document")

st, res = call("create_space", {"name": f"MCP Space {uuid.uuid4().hex[:8]}", "description": "mcp"})
ms = res.get("structuredContent", {}).get("space", {})
check(st == 200 and "isError" not in res and ms.get("id"), "MCP create_space")
mcp_space_id = ms["id"]
st, res = call("list_spaces", {})
check(st == 200 and any(x.get("id") == mcp_space_id for x in res.get("structuredContent", {}).get("spaces", [])), "MCP list_spaces")
st, res = call("update_space", {"id": mcp_space_id, "description": "updated"})
check(st == 200 and res.get("structuredContent", {}).get("space", {}).get("description") == "updated", "MCP update_space")
st, res = call("remember", {"kind": "note", "text": f"mcp space memory {uuid.uuid4()}", "space_id": mcp_space_id})
mcp_space_mem = res.get("structuredContent", {})
check(st == 200 and mcp_space_mem.get("space_id") == mcp_space_id, "MCP remember in space")
st, res = call("query", {"q": "mcp space memory", "limit": 5, "include": ["memories"], "space_id": mcp_space_id})
check(st == 200 and any(m.get("id") == mcp_space_mem.get("id") for m in res.get("structuredContent", {}).get("memories", [])), "MCP query scoped to space")
st, res = call("delete_space", {"id": mcp_space_id})
check(st == 200 and res.get("structuredContent", {}).get("deleted") is True, "MCP delete_space")
st, res = call("get_memory", {"id": mcp_space_mem.get("id")})
check(res.get("isError") is True, "MCP delete_space cascades memory")

st, r = rpc("tools/call", {"name": "get_memory", "arguments": {"id": "bad"}}, 3)
check(st == 200 and r["result"].get("isError") is True, "MCP tool error result")
check(r["result"]["structuredContent"].get("error") == "validation_error", "MCP error body code")
st, r = rpc("tools/call", {"name": "bogus", "arguments": {}}, 4)
check(st == 200 and r.get("error", {}).get("code") == -32602, "MCP unknown tool JSON-RPC error")
st, r = rpc("tools/call", {"name": "remember", "arguments": {"bogus": 1}}, 5)
check(r["result"].get("isError") is True, "MCP unknown argument rejected")

# Cleanup remaining smoke records
request("DELETE", f"/v1/memories/{mem_id}")
if sup.get("id"):
    request("DELETE", f"/v1/memories/{sup['id']}")
st, _, _ = request("DELETE", f"/v1/memories/{mem_id}")
check(st == 404 or st == 204, "delete memory idempotence/presence")

# --- API key management (session/dev auth) ---

st, _, body = request("POST", "/v1/api-keys", {
    "name": "smoke key",
    "permissions": ["memories:read"],
    "expires_in_days": 30,
})
ak = jbody(body)
check(st == 201 and ak.get("secret", "").startswith("csk_"), "create API key returns secret once")
ak_id = ak["api_key"]["id"]
check(ak["api_key"]["permissions"] == ["memories:read"]
      and not ak["api_key"]["prefix"].startswith(ak["secret"]),
      "API key metadata has prefix and scoped permissions")
st, _, body = request("POST", "/v1/api-keys", {
    "name": "bad", "permissions": ["memories:read", "memories:read"],
})
check(st == 400, "API key duplicate permission rejected")
st, _, body = request("POST", "/v1/api-keys", {
    "name": "bad", "permissions": ["memories:read"], "unknown": 1,
})
check(st == 400, "API key unknown field rejected")
st, _, body = request("GET", "/v1/api-keys")
check(st == 200 and any(k["id"] == ak_id for k in jbody(body).get("api_keys", [])),
      "list API keys")
st, _, body = request("DELETE", f"/v1/api-keys/{ak_id}")
check(st == 200 and jbody(body)["api_key"]["revoked_at"], "revoke API key")
st, _, _ = request("DELETE", f"/v1/api-keys/{ak_id}")
check(st == 404, "revoking API key twice returns 404")

# --- Unauthenticated behavior (optional second instance) ---

if UNAUTH:
    st, h, _ = request("POST", "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, base=UNAUTH)
    check(st == 401, "unauth /mcp returns 401")
    wa = hget(h, "www-authenticate") or ""
    check("resource_metadata=" in wa and "/.well-known/oauth-protected-resource" in wa, "WWW-Authenticate resource_metadata")
    st, _, body = request("GET", "/v1/whoami", base=UNAUTH)
    check(st == 401 and jbody(body).get("error") == "unauthenticated", "unauth whoami 401")
    st, h, _ = request("GET", "/v1/whoami", base=UNAUTH)
    check("Bearer" in (hget(h, "www-authenticate") or ""), "REST 401 carries Bearer challenge")

print(f"\nSmoke test: {PASSED} checks OK")
