# Security policy

## Reporting a vulnerability

Please report suspected vulnerabilities privately. Do not open a public issue.

- Preferred: GitHub private vulnerability reporting on this repository
  (Security tab, "Report a vulnerability").
- Or contact the maintainer at the address listed on the GitHub profile of
  `aseemsavio` (placeholder: `security@example.com`, replace before publishing
  your fork if you self-host a modified copy).

Include: affected endpoint/component, reproduction steps, impact, and any
suggested fix. We aim to acknowledge within a few days.

## Supported deployment posture

- Auth is OIDC-only (see [docs/AUTH.md](docs/AUTH.md)). cue-store stores no
  passwords and issues no password reset flows.
- Run behind HTTPS. Production startup refuses placeholder secrets and
  insecure cookies on HTTPS origins.
- Set `METRICS_TOKEN` if `/metrics` is reachable by untrusted networks, and
  keep Postgres on a private network (no public port).
- `DISABLE_AUTH=true` is a local development bypass only. Never use it in
  production.
