# ADR-0013: Authentication and authorization

- **Status:** Accepted
- **Spec references:** §18.2–§18.4

## Decision
- API tokens: random 256-bit secrets shown once; server stores only a SHA-256
  verifier keyed by token ID; constant-time comparison (`subtle`); expiry and
  revocation in the catalog.
- No default credentials. First start creates an admin token only via an
  explicit `strata init` bootstrap step that prints it once.
- RBAC permissions exactly as spec §18.3. Checks live in service methods
  (storage `write_batch` already re-validates tenant ownership).
- Tenant is derived from the principal; queries receive a tenant-scoped
  `Snapshot`, so the executor cannot address another tenant's data.

## As implemented (`apps/stratadb-server/src/auth.rs`, ADR-0018)
The decision holds. Three details differ from the text above:
- **Storage:** there is no catalog. Tokens are in
  `<data_dir>/auth/tokens.json` (mode 0600, replaced atomically): id, tenant,
  permissions, SHA-256 of the secret, creation and expiry time, revoked flag. A
  running server loads the file again when it changes.
- **Bootstrap:** `strata init` creates no token. The first one is made like any
  other, with `strata-server token create --data-dir D --tenant T --permissions
  P`, which prints it once. A server without an active token starts, but only
  the unauthenticated endpoints answer.
- **Checks:** every HTTP endpoint checks its permission before anything else,
  and denials are audited (ADR-0022). The storage engine and the local `strata` CLI
  know no permissions: access to the data directory is access to all of it.
