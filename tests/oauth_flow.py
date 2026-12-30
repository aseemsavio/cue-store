#!/usr/bin/env python3
"""End-to-end check of the OAuth 2.1 bridge used by MCP clients.

Run against an instance started with DISABLE_AUTH=true (see tests/smoke.py):

    python3 tests/oauth_flow.py [BASE_URL]

Standard library only.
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

BASE = (sys.argv[1] if len(sys.argv) > 1 else os.environ.get("BASE_URL", "http://localhost:3000")).rstrip("/")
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


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


jar = http.cookiejar.CookieJar()
opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))
no_redirect = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar), NoRedirect)


def req(path, data=None, headers=None, follow=True):
    url = path if path.startswith("http") else BASE + path
    body = None
    h = dict(headers or {})
    if data is not None:
        if isinstance(data, (dict, list)):
            body = json.dumps(data).encode()
            h.setdefault("Content-Type", "application/json")
        elif isinstance(data, str):
            body = data.encode()
        else:
            body = data
    r = urllib.request.Request(url, data=body, headers=h, method="POST" if body is not None else "GET")
    try:
        resp = (opener if follow else no_redirect).open(r, timeout=30)
        return resp.status, dict(resp.headers.items()), resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers.items()), e.read().decode("utf-8", "replace")


def hget(h, name):
    for k, v in h.items():
        if k.lower() == name.lower():
            return v
    return None


def jbody(text):
    try:
        return json.loads(text)
    except Exception:
        return None


def iat_from_b64url(seg):
    pad = "=" * ((4 - len(seg) % 4) % 4)
    return json.loads(base64.urlsafe_b64decode(seg + pad))


# 1. Discovery
st, _, body = req("/.well-known/oauth-protected-resource")
meta = jbody(body)
check(st == 200 and meta["resource"] == BASE + "/mcp", "protected resource metadata advertises /mcp")
check(meta["authorization_servers"] == [BASE], "authorization_servers lists PUBLIC_ORIGIN")

st, _, body = req("/.well-known/oauth-authorization-server")
as_meta = jbody(body)
check(st == 200 and as_meta.get("registration_endpoint", "").endswith("/oauth/register"), "AS metadata advertises dynamic registration")
check(as_meta.get("code_challenge_methods_supported") == ["S256"], "AS metadata requires S256 PKCE")
check(as_meta.get("authorization_endpoint", "").endswith("/oauth/authorize"), "AS authorize endpoint")
check(as_meta.get("token_endpoint", "").endswith("/oauth/token"), "AS token endpoint")
check(as_meta.get("revocation_endpoint", "").endswith("/oauth/revoke"), "AS revocation endpoint")

# 2. Unauthenticated /mcp gets 401 with protected resource metadata pointer.
# A DISABLE_AUTH=true dev instance accepts every request as the dev user, so in
# that mode verify 401 against UNAUTH_BASE_URL (an auth-enforcing instance) when
# provided; on a normal auth instance test BASE directly.
cfg_body = req("/auth/config")[2]
dev_bypass = bool((jbody(cfg_body) or {}).get("disable_auth"))
unauth_base = os.environ.get("UNAUTH_BASE_URL", "").rstrip("/")
if dev_bypass and not unauth_base:
    print("skip unauthenticated /mcp 401 check (DISABLE_AUTH=true; set UNAUTH_BASE_URL to verify)")
else:
    target = unauth_base if dev_bypass else BASE
    u = target + "/mcp"
    r = urllib.request.Request(
        u,
        data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        resp = urllib.request.urlopen(r, timeout=30)
        ust, uh, ubody = resp.status, dict(resp.headers.items()), resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        ust, uh, ubody = e.code, dict(e.headers.items()), e.read().decode("utf-8", "replace")
    check(ust == 401, f"unauthenticated /mcp -> 401 ({ust})")
    wa = hget(uh, "www-authenticate") or ""
    check("Bearer" in wa and ("resource_metadata=" in wa), "WWW-Authenticate carries resource_metadata")
    check(target + "/.well-known/oauth-protected-resource" in wa, "resource_metadata points at discovery document")
    check(jbody(ubody).get("error") == "unauthenticated", "401 error body")
    check(hget(uh, "cache-control") == "no-store", "401 is no-store")

# 3. Dynamic registration with Claude's fixed hosted callback
st, h, body = req("/oauth/register", {
    "client_name": "Claude",
    "redirect_uris": [CALLBACK],
    "grant_types": ["authorization_code", "refresh_token"],
    "response_types": ["code"],
    "token_endpoint_auth_method": "client_secret_basic",
})
check(st == 201, f"register Claude callback ({st})")
reg = jbody(body)
client_id, client_secret = reg.get("client_id", ""), reg.get("client_secret", "")
check(client_id.startswith("cue_") and client_secret != "", "DCR returns generated client credentials")
check(reg.get("token_endpoint_auth_method") == "client_secret_basic", "DCR echoes auth method")
check("client_secret_expires_at" in reg and hget(h, "cache-control") == "no-store", "DCR secret metadata/no-store")

# 4. Untrusted redirects rejected naming the URI; loopback + custom schemes allowed
st, _, body = req("/oauth/register", {"client_name": "evil", "redirect_uris": ["https://evil.example/cb"]})
check(st == 400, "untrusted https redirect rejected")
check("https://evil.example/cb" in body, "redirect rejection names offending URI")
st, _, body = req("/oauth/register", {"client_name": "evil2", "redirect_uris": ["javascript:alert(1)"]})
check(st == 400 and jbody(body).get("error") in ("invalid_redirect_uri", "invalid_client_metadata"), "dangerous redirect scheme rejected")
st, _, body = req("/oauth/register", {"client_name": "local", "redirect_uris": ["http://127.0.0.1:7777/cb"]})
check(st == 201, "loopback http redirect allowed")
st, _, body = req("/oauth/register", {"client_name": "native", "redirect_uris": ["cursor://anysphere.cursor-retrieval/oauth/callback"]})
check(st == 201, "custom native app scheme allowed")
st, _, body = req("/oauth/register", {"client_name": "nouris", "redirect_uris": []})
check(st == 400 and jbody(body).get("error") == "invalid_redirect_uri", "empty redirect_uris rejected")

# 5. Authorize renders consent for the signed-in dev user
verifier = secrets.token_urlsafe(48)
challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
state = secrets.token_urlsafe(16)
scope = "openid profile email memories:read memories:write documents:read documents:write"
auth_query = urllib.parse.urlencode({
    "response_type": "code",
    "client_id": client_id,
    "redirect_uri": CALLBACK,
    "scope": scope,
    "state": state,
    "code_challenge": challenge,
    "code_challenge_method": "S256",
})
st, consent_headers, html = req("/oauth/authorize?" + auth_query)
check(st == 200 and "Authorize" in html and "Claude" in html, "consent page renders client name")
check(
    "form-action" not in (hget(consent_headers, "content-security-policy") or ""),
    "consent CSP allows redirect to client callback",
)
check("name=\"csrf\"" in html and "name=\"decision\"" in html and "Approve" in html, "consent form has csrf and decision buttons")
m = re.search(r'name="csrf" value="([^"]+)"', html)
check(bool(m), "consent page carries CSRF token")
csrf = m.group(1)
check("<li>memories:read</li>" in html and "<li>documents:read</li>" in html, "consent lists requested scopes")

# CSRF mismatch rejected
form = urllib.parse.urlencode({
    "csrf": "wrong",
    "response_type": "code",
    "client_id": client_id,
    "redirect_uri": CALLBACK,
    "scope": scope,
    "state": state,
    "code_challenge": challenge,
    "code_challenge_method": "S256",
    "decision": "approve",
}).encode()
st, _, body = req("/oauth/authorize", form, FORM, follow=False)
check(st == 400 and jbody(body).get("error") == "invalid_request", "consent CSRF mismatch rejected")

# 6. Consent approve redirects back to Claude with code, state, iss
form = urllib.parse.urlencode({
    "csrf": csrf,
    "response_type": "code",
    "client_id": client_id,
    "redirect_uri": CALLBACK,
    "scope": scope,
    "state": state,
    "code_challenge": challenge,
    "code_challenge_method": "S256",
    "decision": "approve",
}).encode()
st, headers, _ = req("/oauth/authorize", form, FORM, follow=False)
loc = hget(headers, "location") or ""
check(st in (302, 303) and loc.startswith(CALLBACK + "?"), f"consent redirects to Claude callback ({st})")
params = urllib.parse.parse_qs(urllib.parse.urlparse(loc).query)
check(bool(params.get("code")), "authorization code issued")
check(params.get("state", [""])[0] == state, "state echoed back")
check(params.get("iss", [""])[0] == BASE, "iss echoed back")

# 7. Token exchange with client_secret_basic + PKCE
basic = base64.b64encode(f"{client_id}:{client_secret}".encode()).decode()
form = urllib.parse.urlencode({
    "grant_type": "authorization_code",
    "code": params["code"][0],
    "redirect_uri": CALLBACK,
    "code_verifier": verifier,
}).encode()
st, h, body = req("/oauth/token", form, {**FORM, "Authorization": "Basic " + basic})
check(st == 200, f"token exchange ({st})")
check(hget(h, "cache-control") == "no-store", "token response no-store")
tokens = jbody(body)
check(bool(tokens.get("access_token")) and tokens.get("token_type") == "Bearer", "access token issued")
check(isinstance(tokens.get("expires_in"), int) and tokens["expires_in"] > 0, "expires_in present")
check(bool(tokens.get("refresh_token")), "refresh token issued")
check("memories:read" in tokens.get("scope", ""), "scope returned")
header = iat_from_b64url(tokens["access_token"].split(".")[0])
claims = iat_from_b64url(tokens["access_token"].split(".")[1])
check(header.get("alg") == "EdDSA" and bool(header.get("kid")), "bridge access token is EdDSA with kid")
check(claims.get("iss") == BASE + "/oauth" and claims.get("aud") == BASE + "/mcp", "bridge token iss/aud bound to origin")
check(claims.get("client_id") == client_id and claims.get("email") == "dev@localhost", "bridge token claims identify client/user")

# Authorization code is single-use
st, _, body = req("/oauth/token", form, {**FORM, "Authorization": "Basic " + basic})
check(st == 400 and jbody(body).get("error") == "invalid_grant", "authorization code single-use")

# 8. Bridge token authenticates /mcp and the 20 tools work
st, _, body = req(
    "/mcp",
    {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
    {"Authorization": "Bearer " + tokens["access_token"]},
)
tools = jbody(body)
check(st == 200 and "list_items" not in body, "bridge token authenticates /mcp with cue-store catalog")
names = [t["name"] for t in tools.get("result", {}).get("tools", [])]
check(names == [
    "remember", "query", "get_memory", "list_memories", "forget_memory",
    "create_document", "add_document_version", "get_document", "delete_document",
    "remember_relations", "query_graph", "forget_relations",
    "remember_memories", "forget_memories", "create_documents", "add_document_versions",
    "create_space", "list_spaces", "update_space", "delete_space",
], "MCP tool names and order")

st, _, body = req(
    "/mcp",
    {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
     "params": {"name": "remember", "arguments": {"kind": "note", "text": "oauth bridge roundtrip", "source": "oauth_flow"}}},
    {"Authorization": "Bearer " + tokens["access_token"]},
)
res = jbody(body)
mem_id = res.get("result", {}).get("structuredContent", {}).get("id")
check(st == 200 and bool(mem_id), "MCP tool call succeeds with bridge token")
st, _, body = req(
    "/mcp",
    {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "forget_memory", "arguments": {"id": mem_id}}},
    {"Authorization": "Bearer " + tokens["access_token"]},
)
check(st == 200 and jbody(body)["result"]["structuredContent"]["deleted"] is True, "MCP cleanup tool call")

# 9. Refresh rotation; reuse detection revokes family
st, h, body = req("/oauth/token", urllib.parse.urlencode({
    "grant_type": "refresh_token",
    "refresh_token": tokens["refresh_token"],
}).encode(), {**FORM, "Authorization": "Basic " + basic})
check(st == 200, f"refresh token rotation ({st})")
rot = jbody(body)
check(bool(rot.get("refresh_token")) and rot["refresh_token"] != tokens["refresh_token"], "refresh token rotated")
check(bool(rot.get("access_token")) and rot["access_token"] != tokens["access_token"], "new access token issued")
st, _, body = req("/oauth/token", urllib.parse.urlencode({
    "grant_type": "refresh_token",
    "refresh_token": tokens["refresh_token"],
}).encode(), {**FORM, "Authorization": "Basic " + basic})
check(st == 400 and jbody(body).get("error") == "invalid_grant", "old refresh token reuse rejected")
st, _, body = req("/oauth/token", urllib.parse.urlencode({
    "grant_type": "refresh_token",
    "refresh_token": rot["refresh_token"],
}).encode(), {**FORM, "Authorization": "Basic " + basic})
check(st == 400 and jbody(body).get("error") == "invalid_grant", "reuse detection revoked the whole family")

# Revoke endpoint still returns 200 no-store
st, h, _ = req("/oauth/revoke", urllib.parse.urlencode({"token": rot["refresh_token"]}).encode(), {**FORM, "Authorization": "Basic " + basic})
check(st == 200 and hget(h, "cache-control") == "no-store", "revocation endpoint returns 200 no-store")

# 10. Deny redirects with error=access_denied and iss
jar2 = http.cookiejar.CookieJar()
opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar2))
no_redirect = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar2), NoRedirect)
verifier2 = secrets.token_urlsafe(48)
challenge2 = base64.urlsafe_b64encode(hashlib.sha256(verifier2.encode()).digest()).rstrip(b"=").decode()
state2 = secrets.token_urlsafe(16)
query = urllib.parse.urlencode({
    "response_type": "code", "client_id": client_id, "redirect_uri": CALLBACK,
    "scope": "openid profile email", "state": state2,
    "code_challenge": challenge2, "code_challenge_method": "S256",
})
st, _, html = req("/oauth/authorize?" + query)
m2 = re.search(r'name="csrf" value="([^"]+)"', html)
check(st == 200 and bool(m2), "second consent page renders (new scope)")
form = urllib.parse.urlencode({
    "csrf": m2.group(1), "response_type": "code", "client_id": client_id,
    "redirect_uri": CALLBACK, "scope": "openid profile email", "state": state2,
    "code_challenge": challenge2, "code_challenge_method": "S256", "decision": "deny",
}).encode()
st, headers, _ = req("/oauth/authorize", form, FORM, follow=False)
loc = hget(headers, "location") or ""
q = urllib.parse.parse_qs(urllib.parse.urlparse(loc).query)
check(st in (302, 303) and q.get("error", [""])[0] == "access_denied", "deny redirects access_denied")
check(q.get("state", [""])[0] == state2 and q.get("iss", [""])[0] == BASE, "deny echoes state and iss")

# 11. Authorization errors: unsupported PKCE method / response type / redirect URI
bad = urllib.parse.urlencode({
    "response_type": "code", "client_id": client_id, "redirect_uri": CALLBACK,
    "scope": "openid", "state": "s", "code_challenge": challenge2, "code_challenge_method": "plain",
})
st, headers, _ = req("/oauth/authorize?" + bad, follow=False)
loc = hget(headers, "location") or ""
check(st in (302, 303) and "error=invalid_request" in loc, "plain PKCE rejected via error redirect")
st, _, body = req("/oauth/authorize", urllib.parse.urlencode({
    "response_type": "code", "client_id": client_id, "redirect_uri": "https://wrong.example/cb",
    "scope": "openid", "state": "s", "code_challenge": challenge2, "code_challenge_method": "S256",
}), FORM, follow=False)
check(st == 400 and jbody(body).get("error") == "invalid_request", "unregistered redirect_uri rejected directly")
st, headers, body = req("/oauth/authorize?" + urllib.parse.urlencode({
    "response_type": "code", "client_id": client_id, "redirect_uri": CALLBACK,
    "scope": "openid bogus:scope", "state": "s", "code_challenge": challenge2, "code_challenge_method": "S256",
}), follow=False)
loc = hget(headers, "location") or ""
check(st in (302, 303) and "error=invalid_scope" in loc, "invalid scope rejected")

print(f"\nOAuth bridge: end to end OK ({PASSED} checks)")
