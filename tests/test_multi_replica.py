#!/usr/bin/env python3
"""Multi-replica check for cue-store (standard library only).

Requires at least two replicas sharing Postgres, Qdrant, Dgraph, JWT_KEYS, and
CURSOR_HMAC_SECRET, started with DISABLE_AUTH=true for this script:

    BASE_URLS=http://localhost:3000,http://localhost:3001 python3 tests/test_multi_replica.py

Or pass URLs as arguments. If TEST_DCR_RATE_LIMIT is set to a small number and
the replicas run with OAUTH_DCR_RATE_LIMIT_PER_HOUR equal to it, the shared DCR
limit is also verified across replicas.
"""
import base64
import hashlib
import http.cookiejar
import json
import os
import re
import secrets
import sys
import urllib.error
import urllib.parse
import urllib.request
import uuid

raw = sys.argv[1:] or os.environ.get(
    "BASE_URLS",
    os.environ.get("BASE_URL", "http://localhost:3000,http://localhost:3001"),
).split(",")
BASES = [u.strip().rstrip("/") for u in raw if u.strip()]
if len(BASES) < 2:
    print("FAIL need at least two replica base URLs")
    sys.exit(1)
A, B = BASES[0], BASES[1]
CALLBACK = "https://claude.ai/api/mcp/auth_callback"
FORM = {"Content-Type": "application/x-www-form-urlencoded"}
PASSED = 0


def check(cond, msg):
    global PASSED
    if cond:
        PASSED += 1
        print(f"ok   {msg}")
    else:
        print(f"FAIL {msg}")
        sys.exit(1)


def request(method, base, path, body=None, headers=None):
    url = path if path.startswith("http") else base + path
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


for i, base in enumerate(BASES):
    st, _, body = request("GET", base, "/healthz")
    check(st == 200 and body == "ok", f"replica {i} /healthz")
    st, _, body = request("GET", base, "/readyz")
    check(st == 200 and jbody(body).get("ready") is True, f"replica {i} /readyz")

st_a, _, body_a = request("GET", A, "/version")
st_b, _, body_b = request("GET", B, "/version")
check(st_a == 200 and st_b == 200 and jbody(body_a).get("name") == "cue-store", "replicas report version")
st, _, body = request("GET", A, "/v1/whoami")
who_a = jbody(body)
st, _, body = request("GET", B, "/v1/whoami")
who_b = jbody(body)
check(who_a.get("user_id") == who_b.get("user_id") and who_a.get("tenant_id") == who_b.get("tenant_id"), "shared dev identity across replicas")

# --- Memories: write on A, read/query/list on B ---

marker = f"replica memory {uuid.uuid4()}"
st, _, body = request("POST", A, "/v1/memories", {"kind": "fact", "text": marker, "source": "replicas"})
mem = jbody(body)
check(st == 201, f"create memory on A ({st})")
mem_id = mem["id"]
st, _, body = request("GET", B, f"/v1/memories/{mem_id}")
check(st == 200 and jbody(body).get("text") == marker, "memory visible on B")
st, _, body = request("POST", B, "/v1/query", {"q": marker, "include": ["memories"], "limit": 5})
check(st == 200 and mem_id in [m["id"] for m in jbody(body).get("memories", [])], "query on B finds memory written on A")

# Idempotency shared across replicas
key = "replica-" + uuid.uuid4().hex
payload = {"kind": "note", "text": f"shared idem {uuid.uuid4()}", "source": "replicas"}
st1, _, b1 = request("POST", A, "/v1/memories", payload, {"Idempotency-Key": key})
st2, h2, b2 = request("POST", B, "/v1/memories", payload, {"Idempotency-Key": key})
check(st1 == 201 and st2 == 201 and jbody(b1)["id"] == jbody(b2)["id"], "idempotency replay on B after write on A")
check((dict(h2).get("Idempotency-Replayed") or dict(h2).get("idempotency-replayed")) == "true", "replay header from B")
st3, _, b3 = request("POST", B, "/v1/memories", {**payload, "text": "other"}, {"Idempotency-Key": key})
check(st3 == 409 and jbody(b3).get("error") == "idempotency_mismatch", "idempotency mismatch across replicas")
request("DELETE", B, f"/v1/memories/{jbody(b1)['id']}")

# --- Documents across replicas + shared cursor ---

doc_title = f"replica doc {uuid.uuid4()}"
st, _, body = request("POST", A, "/v1/documents", {"title": doc_title, "content": "# One\n\nReplica content."})
doc = jbody(body)
check(st == 201, f"create document on A ({st})")
doc_id = doc["id"]
st, _, body = request("GET", B, f"/v1/documents/{doc_id}")
check(st == 200 and jbody(body).get("title") == doc_title, "document visible on B")
st, _, body = request("POST", B, f"/v1/documents/{doc_id}/versions", {"content": "# Two\n\nSecond replica content."})
check(st == 201 and jbody(body).get("version") == 2, "add version on B")
st, _, body = request("GET", A, f"/v1/documents/{doc_id}?version=1")
check(st == 200 and jbody(body).get("version") == 1, "historical version readable on A")

# Create two docs and paginate with cursor generated on one replica, consumed on another.
u = uuid.uuid4()
request("POST", A, "/v1/documents", {"title": f"cursor-a {u}", "content": "a"})
request("POST", B, "/v1/documents", {"title": f"cursor-b {u}", "content": "b"})
st, _, body = request("GET", A, "/v1/documents?limit=1")
page1 = jbody(body)
check(st == 200 and len(page1.get("documents", [])) == 1 and bool(page1.get("next_cursor")), "document page 1 cursor")
cur = urllib.parse.quote(page1["next_cursor"], safe="")
st, _, body = request("GET", B, f"/v1/documents?limit=1&cursor={cur}")
page2 = jbody(body)
check(st == 200 and len(page2.get("documents", [])) == 1, "document cursor accepted by replica B")
check(page1["documents"][0]["id"] != page2["documents"][0]["id"], "cursor advances across replicas")

# Cleanup docs
request("DELETE", B, f"/v1/documents/{doc_id}")

# --- OAuth bridge across replicas ---

st, _, body = request("POST", A, "/oauth/register", {
    "client_name": "Replica Claude",
    "redirect_uris": [CALLBACK],
    "grant_types": ["authorization_code", "refresh_token"],
    "response_types": ["code"],
    "token_endpoint_auth_method": "client_secret_basic",
})
check(st == 201, f"DCR on A ({st})")
reg = jbody(body)
client_id, client_secret = reg["client_id"], reg["client_secret"]

# Consent handled by B (dev session there), token exchange on A, MCP on B.
jar = http.cookiejar.CookieJar()
class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None
browser = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))
browser_no_redir = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar), NoRedirect)

def brew_req(base, method, path, body=None, headers=None, follow=True):
    url = path if path.startswith("http") else base + path
    h = dict(headers or {})
    data = None
    if body is not None:
        if isinstance(body, str):
            data = body.encode()
        else:
            data = body
    r = urllib.request.Request(url, data=data, headers=h, method=method)
    try:
        resp = (browser if follow else browser_no_redir).open(r, timeout=30)
        return resp.status, dict(resp.headers.items()), resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers.items()), e.read().decode("utf-8", "replace")

verifier = secrets.token_urlsafe(48)
challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
state = secrets.token_urlsafe(16)
query = urllib.parse.urlencode({
    "response_type": "code", "client_id": client_id, "redirect_uri": CALLBACK,
    "scope": "openid profile email memories:read", "state": state,
    "code_challenge": challenge, "code_challenge_method": "S256",
})
st, _, html = brew_req(B, "GET", "/oauth/authorize?" + query)
m = re.search(r'name="csrf" value="([^"]+)"', html)
check(st == 200 and bool(m), f"consent page on B ({st})")
form = urllib.parse.urlencode({
    "csrf": m.group(1), "response_type": "code", "client_id": client_id,
    "redirect_uri": CALLBACK, "scope": "openid profile email memories:read",
    "state": state, "code_challenge": challenge, "code_challenge_method": "S256",
    "decision": "approve",
}).encode()
st, headers, _ = brew_req(B, "POST", "/oauth/authorize", form, FORM, follow=False)
loc = headers.get("Location") or headers.get("location") or ""
code = urllib.parse.parse_qs(urllib.parse.urlparse(loc).query).get("code", [""])[0]
check(st in (302, 303) and bool(code), "authorization code issued on B")

basic = base64.b64encode(f"{client_id}:{client_secret}".encode()).decode()
st, _, body = request("POST", A, "/oauth/token", urllib.parse.urlencode({
    "grant_type": "authorization_code", "code": code,
    "redirect_uri": CALLBACK, "code_verifier": verifier,
}).encode(), {**FORM, "Authorization": "Basic " + basic})
tokens = jbody(body)
check(st == 200 and bool(tokens.get("access_token")), f"token exchange on A uses code from B ({st})")

st, _, body = request("POST", B, "/mcp", {
    "jsonrpc": "2.0", "id": 1, "method": "tools/list",
}, {"Authorization": "Bearer " + tokens["access_token"]})
names = [t["name"] for t in jbody(body).get("result", {}).get("tools", [])]
check(st == 200 and names[:2] == ["remember", "query"] and len(names) == 16, "bridge token from A works on MCP at B")

# Refresh rotation across replicas; reuse detection shared.
st, _, body = request("POST", B, "/oauth/token", urllib.parse.urlencode({
    "grant_type": "refresh_token", "refresh_token": tokens["refresh_token"],
}).encode(), {**FORM, "Authorization": "Basic " + basic})
rot = jbody(body)
check(st == 200 and rot.get("refresh_token") != tokens["refresh_token"], "refresh on B rotates token issued by A")
st, _, body = request("POST", A, "/oauth/token", urllib.parse.urlencode({
    "grant_type": "refresh_token", "refresh_token": tokens["refresh_token"],
}).encode(), {**FORM, "Authorization": "Basic " + basic})
check(st == 400 and jbody(body).get("error") == "invalid_grant", "reuse detected on A rejects old token")
st, _, body = request("POST", B, "/oauth/token", urllib.parse.urlencode({
    "grant_type": "refresh_token", "refresh_token": rot.get("refresh_token"),
}).encode(), {**FORM, "Authorization": "Basic " + basic})
check(st == 400 and jbody(body).get("error") == "invalid_grant", "family revocation visible on B")

# Shared DCR rate limit (optional strict test)
limit = os.environ.get("TEST_DCR_RATE_LIMIT", "").strip()
if limit.isdigit() and int(limit) > 0:
    n = int(limit)
    statuses = []
    for i in range(n + 1):
        base = A if i % 2 == 0 else B
        st, h, body = request("POST", base, "/oauth/register", {
            "client_name": f"rate {i}",
            "redirect_uris": ["http://127.0.0.1:9999/cb"],
        })
        statuses.append(st)
    check(statuses[-1] == 429, f"DCR rate limit persisted across replicas (statuses={statuses})")
    check(all(s == 201 for s in statuses[:-1]), "registrations under limit succeed")

# Cleanup memory written at start
request("DELETE", A, f"/v1/memories/{mem_id}")

print(f"\nMulti-replica check: {PASSED} checks OK across {len(BASES)} replicas")
