# ADR-0022: Tamper-evident audit log

- **Status:** Accepted
- **Spec references:** §18.7

## Decision
`<data_dir>/audit/audit.log`, JSON lines `{"hash", "record"}`; `record.prev`
chains to the previous hash (SHA-256). Appends take an exclusive file lock,
re-read the tail, and fsync, so the server and the token CLI can both write.
Events: `server_start`, `server_stop`, `auth_failure` (permission + reason,
never the credential), `permission_denied` (token id), `token_create`,
`token_revoke`, `admin_compaction`, `backup_create`, `retention_set`,
`retention_clear`. Administrative actions **fail closed**: if their audit
record cannot be written they are refused (503). Security-event records on
the request path are best-effort (logged on failure) so an audit disk
problem cannot take ingestion down.

Verification: `strata-server audit-verify --data-dir D` recomputes the chain.
Limits: tamper-evident, not tamper-proof (a writer can rewrite the whole
file; tail truncation is only detectable against an externally recorded
latest seq/hash). Ship the log off-host for stronger guarantees. Rotation, and
the repair of an end torn by a crash: ADR-0069.

## Update 2026-12-25: bounded, non-blocking security events
Every failed login used to append and fsync its record on an async network
thread, before the failed-login limiter was applied, so an unauthenticated
client could grow the log without limit and stall the network threads.

- **Limiter first.** Failed logins within the limit (50 per second, all
  clients together) get an `auth_failure` record each. The rest, answered
  429, are counted: about once a second one `auth_failure_suppressed` record
  gives `count`, `from` and `to`.
- **Denials** (`permission_denied`) get the same limit for their records;
  the answer stays 403. Those over it are counted per token and permission
  in `permission_denied_suppressed` (up to 1024 pairs; then per event only).
- **No disk wait on network threads.** The server writes through one
  `Auditor`. Security events are queued in memory (at most 1024; further
  ones are counted) and appended in batches, one fsync per batch, by one job
  at a time on the `sx-blk` pool. A failed write is undone (the file gets
  its old length back, so the chain stays intact and nothing is written
  twice) and retried every second.
- **Administrative actions** still wait for their own record and are refused
  (503) if it is not durable, or if the pool has no room for the write. It
  is written after every security event accepted before it.
- **Shutdown** writes everything queued and counted before `server_stop`.

Cost: a 401 or 403 is sent before its record is durable. A crash can lose
up to about a second of events and counts; more if the log could not be
written. The record layout and the hash chain are unchanged. An attacker can
still add about 50 records per second; the log is rotated since ADR-0069.

## Update 2026-12-26: failed logins per client (ADR-0068)
The answer 429 now follows from a client's own failed logins (10 per second), and
the 50 per second are only the ceiling for records of their own. `auth_failure`
and `permission_denied` name the client's address, and `auth_failure_suppressed`
lists the clients with the most failures. New event: `tls_certificate_reloaded`.
