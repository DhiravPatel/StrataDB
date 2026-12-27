# Security policy

StrataDB is pre-alpha and has had **no external security review**. Do not expose
it to untrusted networks or users yet. Security is release-blocking (spec §18);
see [docs/security/THREAT_MODEL.md](security/THREAT_MODEL.md).

## What exists
- **Listener:** HTTP API on `127.0.0.1:7070` by default. A non-loopback address
  needs TLS, or an explicit insecure flag. TLS 1.2 and 1.3 (rustls), without
  client certificates (ADR-0021).
- **Authentication:** bearer API tokens, stored as SHA-256 verifiers, with
  permissions, an optional expiry and revocation without a restart. There are no
  default credentials. `health`, `ready` and `version` need no token.
- **Limits per client address:** open connections and failed logins, besides limits
  for all clients together and on the time a slow client may take (ADR-0068).
- **Tenant isolation:** a token belongs to one tenant. The tenant never comes
  from the request, and storage checks it again.
- **Audit log:** hash-chained through all its files and tamper-evident, not
  tamper-proof: removing records from the end is not detected (ADR-0022,
  ADR-0069).
- **Encryption at rest:** optional, AES-256-GCM, key from a file (ADR-0024).

## What to know before you deploy
- `cluster.read`, `cluster.admin` and `backup.create` act on the whole server,
  although every token belongs to a tenant. A backup contains the data of all
  tenants. Give these permissions to operators only.
- Anyone who can read the data directory as the service user has full access.
- Anyone who can log in to StrataStudio can use every connection saved in it
  ([docs/studio/README.md](studio/README.md)).

[Known limitations](project/KNOWN_LIMITATIONS.md) has the complete list.

## Reporting a vulnerability
A private reporting channel has **not been configured yet** (maintainer
action required before any public release: e.g. GitHub private vulnerability
reporting). Until then, do not file public issues for vulnerabilities.

Targets once the channel exists: acknowledge within 3 business days, triage
within 10, coordinated disclosure after a fix or 90 days.

## Supported versions
None yet (pre-release).
